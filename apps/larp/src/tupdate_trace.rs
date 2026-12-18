//! Opt-in timing at guest payload boundaries. Tick durations are elapsed TSC time,
//! including preemption inside a callback. Known nested payloads and waits are
//! charged to their own rows. Phase rows are inclusive wall spans.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::*};
use std::time::Instant;

use windows_sys::Win32::System::Threading::GetCurrentThreadId;

const HASH: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const THREADS: usize = 64;
const SLOTS: usize = 4096;
const RING_LEN: usize = 8192;
const WAIT: u32 = 1 << 31;
const PHASE: u32 = 1 << 30;
const SIGNAL: u32 = 1 << 29;
const DISPATCH: u32 = 1 << 28;
const EVENT_KIND: u32 = WAIT | PHASE | SIGNAL | DISPATCH;
const PERIOD: u64 = 300;
static BASE: AtomicUsize = AtomicUsize::new(0);
static SIZE: AtomicUsize = AtomicUsize::new(0);
static MAIN_TID: AtomicU32 = AtomicU32::new(0);
static NEXT: AtomicUsize = AtomicUsize::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static REPORT_AT: AtomicU64 = AtomicU64::new(0);
static REPORT_THREAD: OnceLock<std::thread::Thread> = OnceLock::new();
static EXITED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Default)]
struct Totals {
    ticks: u64,
    calls: u64,
    max: u64,
}

impl Totals {
    fn merge(&mut self, other: Self) {
        self.ticks += other.ticks;
        self.calls += other.calls;
        self.max = self.max.max(other.max);
    }
}

struct Entry {
    key: AtomicU32,
    version: AtomicU32,
    ticks: AtomicU64,
    calls: AtomicU64,
    max: AtomicU64,
}

impl Entry {
    const fn new() -> Self {
        Self {
            key: AtomicU32::new(0),
            version: AtomicU32::new(0),
            ticks: AtomicU64::new(0),
            calls: AtomicU64::new(0),
            max: AtomicU64::new(0),
        }
    }

    fn add(&self, key: u32, ticks: u64) {
        // Only the shard's owning thread writes. x86 preserves store order.
        let v = self.version.load(Relaxed);
        self.version.store(v.wrapping_add(1), Relaxed);
        std::sync::atomic::fence(Release);
        self.key.store(key, Relaxed);
        self.ticks.store(self.ticks.load(Relaxed) + ticks, Relaxed);
        self.calls.store(self.calls.load(Relaxed) + 1, Relaxed);
        self.max.store(self.max.load(Relaxed).max(ticks), Relaxed);
        self.version.store(v.wrapping_add(2), Release);
    }

    fn read(&self) -> Result<Option<(u32, Totals)>, ()> {
        for _ in 0..4 {
            let v = self.version.load(Acquire);
            if v & 1 != 0 {
                continue;
            }
            let key = self.key.load(Relaxed);
            if key == 0 {
                return Ok(None);
            }
            let totals = Totals {
                ticks: self.ticks.load(Relaxed),
                calls: self.calls.load(Relaxed),
                max: self.max.load(Relaxed),
            };
            std::sync::atomic::fence(Acquire);
            if v == self.version.load(Relaxed) {
                return Ok(Some((key, totals)));
            }
        }
        Err(())
    }
}

// The writer clears the commit timestamp before changing a slot, then
// publishes its new timestamp. The reader validates the timestamp again
// after its loads. All accesses are atomic even if the snapshot races a wrap.
struct Event {
    end: AtomicU64,
    start: AtomicU64,
    subject: AtomicU64,
    tag: AtomicU64,
}

impl Event {
    const fn new() -> Self {
        Self {
            end: AtomicU64::new(0),
            start: AtomicU64::new(0),
            subject: AtomicU64::new(0),
            tag: AtomicU64::new(0),
        }
    }

    fn write(&self, start: u64, end: u64, subject: usize, key: u32, detail: u32) {
        self.end.store(0, Relaxed);
        std::sync::atomic::fence(Release);
        self.start.store(start, Relaxed);
        self.subject.store(subject as u64, Relaxed);
        self.tag
            .store((u64::from(key) << 32) | u64::from(detail), Relaxed);
        self.end.store(end, Release);
    }

    fn read(&self) -> Option<(u64, u64, u64, u64)> {
        for _ in 0..4 {
            let end = self.end.load(Acquire);
            if end == 0 {
                // May be empty or in the process of wrapping.
                continue;
            }
            let start = self.start.load(Relaxed);
            let subject = self.subject.load(Relaxed);
            let tag = self.tag.load(Relaxed);
            std::sync::atomic::fence(Acquire);
            if end == self.end.load(Relaxed) {
                return Some((start, end, subject, tag));
            }
        }
        None
    }
}

#[repr(align(64))]
struct Shard {
    tid: AtomicU32,
    entries: [Entry; SLOTS],
    ring: [Event; RING_LEN],
    written: AtomicUsize,
}

impl Shard {
    const fn new() -> Self {
        Self {
            tid: AtomicU32::new(0),
            entries: [const { Entry::new() }; SLOTS],
            ring: [const { Event::new() }; RING_LEN],
            written: AtomicUsize::new(0),
        }
    }

    fn event(&self, start: u64, end: u64, subject: usize, key: u32, detail: u32) {
        let n = self.written.load(Relaxed);
        self.ring[n & (RING_LEN - 1)].write(start, end, subject, key, detail);
        self.written.store(n.wrapping_add(1), Relaxed);
    }

    fn record(&self, key: u32, ticks: u64) {
        let start = (key.wrapping_mul(0x9e37_79b9) >> 20) as usize;
        for probe in 0..SLOTS {
            let entry = &self.entries[(start + probe) & (SLOTS - 1)];
            let current = entry.key.load(Relaxed);
            if current == 0 || current == key {
                entry.add(key, ticks);
                return;
            }
        }
        DROPPED.fetch_add(1, Relaxed);
    }
}

static TABLES: [Shard; THREADS] = [const { Shard::new() }; THREADS];

thread_local! {
    static SHARD: Cell<Option<usize>> = const { Cell::new(None) };
    static CHILD_TICKS: Cell<u64> = const { Cell::new(0) };
    static ACTIVE_PAYLOAD: Cell<u32> = const { Cell::new(0) };
}

fn shard() -> Option<&'static Shard> {
    SHARD.with(|slot| {
        let index = slot.get().unwrap_or_else(|| {
            let index = NEXT.fetch_add(1, Relaxed);
            if let Some(shard) = TABLES.get(index) {
                shard.tid.store(unsafe { GetCurrentThreadId() }, Release);
            }
            slot.set(Some(index));
            index
        });
        TABLES.get(index)
    })
}

pub(crate) fn start_main() {
    MAIN_TID.store(unsafe { GetCurrentThreadId() }, Relaxed);
    larp_hle::modules::placement::title_thread();
}

#[inline]
fn tsc() -> u64 {
    // Fence both sides so the read brackets the callback's instructions.
    unsafe {
        core::arch::x86_64::_mm_lfence();
        let tick = core::arch::x86_64::_rdtsc();
        core::arch::x86_64::_mm_lfence();
        tick
    }
}

fn timed<T>(key: u32, subject: usize, detail: u32, f: impl FnOnce() -> T) -> T {
    let parent = CHILD_TICKS.with(|ticks| ticks.replace(0));
    let payload =
        (key & EVENT_KIND == 0).then(|| ACTIVE_PAYLOAD.with(|active| active.replace(key)));
    let begin = tsc();
    let result = f();
    let end = tsc();
    let elapsed = end.saturating_sub(begin);
    let children = CHILD_TICKS.with(|ticks| ticks.replace(parent.saturating_add(elapsed)));
    if let Some(previous) = payload {
        ACTIVE_PAYLOAD.with(|active| active.set(previous));
    }
    if let Some(shard) = shard() {
        let key = if key == 0 { DISPATCH } else { key };
        shard.event(begin, end, subject, key, detail);
        let ticks = if key & PHASE != 0 {
            elapsed
        } else {
            elapsed.saturating_sub(children)
        };
        shard.record(key, ticks);
    } else {
        DROPPED.fetch_add(1, Relaxed);
    }
    result
}

fn payload_rva(target: usize) -> u32 {
    let rva = target.wrapping_sub(BASE.load(Relaxed));
    if rva < SIZE.load(Relaxed) && rva < DISPATCH as usize {
        rva as u32
    } else {
        0
    }
}

extern "win64" fn dispatch(job: usize, b: usize, c: usize, d: usize) -> u64 {
    // SysDependency passes exactly one pointer. In particular the low byte
    // of the result controls whether the job yielded and should be queued again.
    let target = unsafe { (job as *const usize).read() };
    let run: extern "win64" fn(usize, usize, usize, usize) -> u64 =
        unsafe { std::mem::transmute(target) };
    let pool = unsafe { ((job + 0xb) as *const u8).read() };
    let priority = unsafe { ((job + 0xc) as *const u8).read() };
    let detail = (u32::from(pool) << 8) | u32::from(priority);
    let rva = payload_rva(target);
    let key = match rva {
        0 | 0x0257_0310 | 0x0256_fa70 | 0x04ea_a040 | 0x0257_05c0 => DISPATCH | rva,
        _ => rva,
    };
    timed(key, job, detail, || run(job, b, c, d))
}

// The verified payload sites set at most two integer arguments. Preserve
// the first three argument registers and all of RAX on return.
extern "win64" fn node(context: usize, node: usize, guest_r8: usize, target: usize) -> u64 {
    let run: extern "win64" fn(usize, usize, usize) -> u64 = unsafe { std::mem::transmute(target) };
    timed(payload_rva(target), node, 0, || {
        run(context, node, guest_r8)
    })
}

extern "win64" fn closure(context: usize, guest_rdx: usize, guest_r8: usize, target: usize) -> u64 {
    let run: extern "win64" fn(usize, usize, usize) -> u64 = unsafe { std::mem::transmute(target) };
    timed(payload_rva(target), context, 0, || {
        run(context, guest_rdx, guest_r8)
    })
}

pub(crate) fn park<T>(slot: usize, f: impl FnOnce() -> T) -> T {
    timed(WAIT | 0x0221_c3bd, slot, 0, f)
}

pub(crate) fn tick<T>(f: impl FnOnce() -> T) -> T {
    timed(PHASE | 0x0081_2620, 0, 0, f)
}

fn main_wait<T>(rva: u32, event: usize, f: impl FnOnce() -> T) -> T {
    if unsafe { GetCurrentThreadId() } == MAIN_TID.load(Relaxed) {
        timed(WAIT | rva, event, 0, f)
    } else {
        f()
    }
}

pub(crate) unsafe extern "system" fn descriptor_wait(event: usize) -> u32 {
    main_wait(0x5df640, event, || unsafe {
        larp_hle::joinwake::desc_wait(event)
    })
}

pub(crate) fn install_descriptor_wait(base: usize) {
    const OLD: [u8; 5] = [0xe8, 0x8b, 0x8e, 0xb9, 0xff];
    let code = stub(&[], wait::<0x5df640> as *const () as usize);
    if let Err(error) = unsafe { larp_loader::call_stub(base + 0x5df640, &OLD, &code) } {
        tracing::warn!(%error, "T_update trace: descriptor wait unavailable");
    }
}

extern "win64" fn wait<const RVA: u32>(event: usize) -> u32 {
    // Original one-argument thunk sets timeout=INFINITE and forwards to
    // the same title IAT. Keep its return value and Win32 last error.
    let address = BASE.load(Relaxed) + 0x17_84d0;
    let original: extern "win64" fn(usize) -> u32 = unsafe { std::mem::transmute(address) };
    main_wait(RVA, event, || original(event))
}

extern "win64" fn signal<const RVA: u32>(event: usize) -> i32 {
    let address = BASE.load(Relaxed) + 0x5930;
    let set_event: extern "win64" fn(usize) -> i32 = unsafe { std::mem::transmute(address) };
    let payload = ACTIVE_PAYLOAD.with(Cell::get);
    timed(SIGNAL | RVA, event, payload, || set_event(event))
}

extern "win64" fn flip(a: usize, b: usize, c: usize, d: usize) -> u64 {
    let address = BASE.load(Relaxed) + 0x26786c0;
    let original: extern "win64" fn(usize, usize, usize, usize) -> u64 =
        unsafe { std::mem::transmute(address) };
    timed(PHASE | 0x26786c0, 0, 0, || original(a, b, c, d))
}

extern "win64" fn phase1<const RVA: u32>(a: usize, b: usize, c: usize, d: usize) -> u64 {
    let address = BASE.load(Relaxed) + RVA as usize;
    let original: extern "win64" fn(usize, usize, usize, usize) -> u64 =
        unsafe { std::mem::transmute(address) };
    timed(PHASE | RVA, a, 0, || original(a, b, c, d))
}

/// The prefix restores displaced argument setup and optionally loads the
/// indirect target into an otherwise unused argument register. The JMP adds
/// no frame: the Rust wrapper sees the original call's alignment and shadow
/// space. The payload wrappers preserve all of RAX. The verified sites
/// use integer arguments, and Win64 preserves the guest nonvolatiles.
fn stub(prefix: &[u8], target: usize) -> Vec<u8> {
    let mut bytes = prefix.to_vec();
    bytes.extend([0xff, 0x25, 0, 0, 0, 0]);
    bytes.extend(target.to_le_bytes());
    bytes
}

struct Place {
    rva: usize,
    old: &'static [u8],
    prefix: &'static [u8],
    target: usize,
}

pub(crate) fn install(hash: &str, base: usize, size: usize, trace_path: PathBuf) -> bool {
    if std::env::var_os("LARP_TUPDATE_JOB_TRACE").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return false;
    }
    if hash != HASH {
        tracing::warn!("T_update trace: title build has no verified sites");
        return false;
    }

    let sites = [
        // 0x221c29a: call [rbx]. Include mov rcx,rbx for a five-byte replacement.
        Place {
            rva: 0x221c297,
            old: &[0x48, 0x89, 0xd9, 0xff, 0x13],
            prefix: &[0x48, 0x89, 0xd9],
            target: dispatch as *const () as usize,
        },
        // 0x63cd0's loop can run several nodes and skip some entirely. Time
        // the payload call itself, after the gate and begin hook.
        Place {
            rva: 0x63e71,
            old: &[0x48, 0x83, 0xe1, 0xf0, 0xff, 0x53, 0x50],
            prefix: &[0x48, 0x83, 0xe1, 0xf0, 0x4c, 0x8b, 0x4b, 0x50],
            target: node as *const () as usize,
        },
        Place {
            rva: 0x2570357,
            old: &[0x48, 0x83, 0xe1, 0xf0, 0xff, 0x56, 0x30],
            prefix: &[0x48, 0x83, 0xe1, 0xf0, 0x4c, 0x8b, 0x4e, 0x30],
            target: node as *const () as usize,
        },
        Place {
            rva: 0x256fb79,
            old: &[0x48, 0x83, 0xe1, 0xf0, 0xff, 0x96, 0xb0, 0, 0, 0],
            prefix: &[0x48, 0x83, 0xe1, 0xf0, 0x4c, 0x8b, 0x8e, 0xb0, 0, 0, 0],
            target: closure as *const () as usize,
        },
        Place {
            rva: 0x256fbd5,
            old: &[0x48, 0x83, 0xe1, 0xf0, 0xff, 0x96, 0xb0, 0, 0, 0],
            prefix: &[0x48, 0x83, 0xe1, 0xf0, 0x4c, 0x8b, 0x8e, 0xb0, 0, 0, 0],
            target: closure as *const () as usize,
        },
        // 0x25705c0 delegates to 0x2570630. Preserve its TLS tag store.
        Place {
            rva: 0x2570651,
            old: &[0x48, 0x89, 0x87, 0, 0x14, 0, 0, 0xff, 0x52, 0x50],
            prefix: &[0x48, 0x89, 0x87, 0, 0x14, 0, 0, 0x4c, 0x8b, 0x4a, 0x50],
            target: closure as *const () as usize,
        },
        // Inline main-thread render graph nodes have a one-argument callback.
        Place {
            rva: 0x258dc16,
            old: &[0x48, 0x83, 0xe1, 0xf0, 0xff, 0x53, 0x50],
            prefix: &[0x48, 0x83, 0xe1, 0xf0, 0x4c, 0x8b, 0x4b, 0x50],
            target: closure as *const () as usize,
        },
        Place {
            rva: 0x5098988,
            old: &[0xe8, 0x43, 0xfb, 0x0d, 0xfb],
            prefix: &[],
            target: wait::<0x5098988> as *const () as usize,
        },
        Place {
            rva: 0x2064e5a,
            old: &[0xe8, 0x71, 0x36, 0x11, 0xfe],
            prefix: &[],
            target: wait::<0x2064e5a> as *const () as usize,
        },
        Place {
            rva: 0x5180d5e,
            old: &[0xe8, 0x6d, 0x77, 0xff, 0xfa],
            prefix: &[],
            target: wait::<0x5180d5e> as *const () as usize,
        },
        Place {
            rva: 0x258dba1,
            old: &[0xe8, 0x2a, 0xa9, 0xbe, 0xfd],
            prefix: &[],
            target: wait::<0x258dba1> as *const () as usize,
        },
        Place {
            rva: 0x3d9739a,
            old: &[0xe8, 0x31, 0x11, 0x3e, 0xfc],
            prefix: &[],
            target: wait::<0x3d9739a> as *const () as usize,
        },
        Place {
            rva: 0x4e53aac,
            old: &[0xe8, 0x7f, 0x1e, 0x1b, 0xfb],
            prefix: &[],
            target: signal::<0x4e53aac> as *const () as usize,
        },
        Place {
            rva: 0x1f6587d,
            old: &[0xe8, 0xae, 0x0, 0xa, 0xfe],
            prefix: &[],
            target: signal::<0x1f6587d> as *const () as usize,
        },
        Place {
            rva: 0x3921c1c,
            old: &[0xe8, 0xf, 0x3d, 0x6e, 0xfc],
            prefix: &[],
            target: signal::<0x3921c1c> as *const () as usize,
        },
        Place {
            rva: 0x21c3b7d,
            old: &[0xe8, 0xae, 0x1d, 0xe4, 0xfd],
            prefix: &[],
            target: signal::<0x21c3b7d> as *const () as usize,
        },
        Place {
            rva: 0x3d97304,
            old: &[0xe8, 0xb7, 0x13, 0x8e, 0xfe],
            prefix: &[],
            target: flip as *const () as usize,
        },
        Place {
            rva: 0x3d97310,
            old: &[0xe8, 0xab, 0x7, 0x30, 0xfe],
            prefix: &[],
            target: phase1::<0x2097ac0> as *const () as usize,
        },
        Place {
            rva: 0x3d9731c,
            old: &[0xe8, 0x2f, 0x0, 0x0, 0x0],
            prefix: &[],
            target: phase1::<0x3d97350> as *const () as usize,
        },
        Place {
            rva: 0x511a91,
            old: &[0xe8, 0x7a, 0x0, 0x0, 0x0],
            prefix: &[],
            target: phase1::<0x511b10> as *const () as usize,
        },
    ];
    for site in &sites {
        if site.rva + site.old.len() > size
            || unsafe { std::slice::from_raw_parts((base + site.rva) as *const u8, site.old.len()) }
                != site.old
        {
            tracing::warn!(
                rva = format_args!("{:#x}", site.rva),
                "T_update trace: site differs"
            );
            return false;
        }
    }

    // Cumulative timing and counts have the same origin.
    let _ = REPORT.set(Report {
        start: Instant::now(),
        tsc: tsc(),
        trace_path,
    });
    BASE.store(base, Relaxed);
    SIZE.store(size, Relaxed);
    // Place the worker dispatch last so its known wrappers are suppressed
    // only when all their concrete payload sites were placed.
    let mut installed = 0;
    for site in sites[1..].iter().chain(&sites[..1]) {
        let Ok(()) = (unsafe {
            larp_loader::call_stub(base + site.rva, site.old, &stub(site.prefix, site.target))
        }) else {
            tracing::warn!(
                rva = format_args!("{:#x}", site.rva),
                installed,
                "T_update trace: incomplete instrumentation"
            );
            break;
        };
        installed += 1;
    }
    if installed == 0 {
        return false;
    }
    match std::thread::Builder::new()
        .name("larp-tupdate-report".into())
        .spawn(report_worker)
    {
        Ok(worker) => {
            let _ = REPORT_THREAD.set(worker.thread().clone());
        }
        Err(error) => tracing::warn!(%error, "T_update periodic reporter could not start"),
    }
    larp_hle::modules::lifecycle::before_exit(exit);
    unsafe extern "C" {
        fn atexit(callback: extern "C" fn()) -> i32;
    }
    if unsafe { atexit(exit) } != 0 {
        tracing::warn!("T_update trace: could not register CRT exit callback");
    }
    tracing::info!(installed, expected = sites.len(), "T_update trace enabled");
    true
}

struct Report {
    start: Instant,
    tsc: u64,
    trace_path: PathBuf,
}

static REPORT: OnceLock<Report> = OnceLock::new();

fn report_worker() {
    let Some(report) = REPORT.get() else { return };
    let mut last = 0;
    while !EXITED.load(Acquire) {
        let frames = REPORT_AT.load(Acquire);
        if frames != last {
            report.dump(frames, false);
            last = frames;
        }
        std::thread::park();
    }
}

pub(crate) fn frame(interval_us: u32, total_draws: u64) {
    larp_loader::rea_profiler_frame(interval_us, total_draws);
    let frames = FRAMES.fetch_add(1, Relaxed) + 1;
    if frames.is_multiple_of(PERIOD)
        && let Some(worker) = REPORT_THREAD.get()
    {
        REPORT_AT.fetch_max(frames, Release);
        worker.unpark();
    }
}

pub(crate) extern "C" fn exit() {
    if let Some(report) = REPORT.get()
        && !EXITED.swap(true, AcqRel)
    {
        if let Some(worker) = REPORT_THREAD.get() {
            worker.unpark();
        }
        report.dump(FRAMES.load(Relaxed), true);
        match dump_ring(&report.trace_path) {
            Ok(()) => {
                tracing::info!(path = %report.trace_path.display(), "T_update rolling trace saved")
            }
            Err(error) => tracing::warn!(%error, "T_update rolling trace could not be saved"),
        }
    }
}

fn dump_ring(path: &Path) -> std::io::Result<()> {
    let mut events = Vec::new();
    let mut overwritten = 0usize;
    for shard in &TABLES {
        let tid = shard.tid.load(Acquire);
        if tid != 0 {
            overwritten += shard.written.load(Relaxed).saturating_sub(RING_LEN);
            events.extend(
                shard
                    .ring
                    .iter()
                    .filter_map(Event::read)
                    .map(|(start, end, subject, tag)| (start, end, tid, subject, tag)),
            );
        }
    }
    events.sort_unstable();
    let mut out = BufWriter::new(std::fs::File::create(path)?);
    writeln!(
        out,
        "# main_tid={} overwritten={overwritten} dropped={}",
        MAIN_TID.load(Relaxed),
        DROPPED.load(Relaxed)
    )?;
    writeln!(out, "start_tsc\tend_tsc\ttid\tkind\trva\tsubject\tdetail")?;
    for (start, end, tid, subject, tag) in events {
        let key = (tag >> 32) as u32;
        let kind = match key & EVENT_KIND {
            WAIT => "wait",
            PHASE => "phase",
            SIGNAL => "signal",
            DISPATCH => "dispatch",
            _ => "payload",
        };
        writeln!(
            out,
            "{start}\t{end}\t{tid}\t{kind}\t{:#x}\t{subject:#x}\t{:#x}",
            key & !EVENT_KIND,
            tag as u32
        )?;
    }
    out.flush()
}

impl Report {
    fn dump(&self, frame_count: u64, exit: bool) {
        let elapsed_s = self.start.elapsed().as_secs_f64();
        let elapsed_ticks = tsc().saturating_sub(self.tsc);
        let us_per_tick = elapsed_s * 1_000_000.0 / elapsed_ticks.max(1) as f64;
        let frames = frame_count.max(1) as f64;
        let main_tid = MAIN_TID.load(Relaxed);
        let mut rows: HashMap<u32, (Totals, Totals)> = HashMap::new();
        let mut busy_rows = 0usize;
        for shard in &TABLES {
            let tid = shard.tid.load(Acquire);
            if tid == 0 {
                continue;
            }
            for entry in &shard.entries {
                match entry.read() {
                    Ok(Some((key, totals))) => {
                        let (all, main) = rows.entry(key).or_default();
                        all.merge(totals);
                        if tid == main_tid {
                            main.merge(totals);
                        }
                    }
                    Ok(None) => {}
                    Err(()) => busy_rows += 1,
                }
            }
        }
        tracing::info!(
            frames = frame_count,
            exit,
            dropped = DROPPED.load(Relaxed),
            busy_rows,
            "T_update cumulative elapsed TSC profile"
        );
        let mut jobs = Vec::new();
        for (key, (all, main)) in rows {
            if key & EVENT_KIND == 0 {
                jobs.push((key, all, main));
            } else {
                let rva = key & !EVENT_KIND;
                tracing::info!(
                    rva = format_args!("{rva:#x}"),
                    calls_per_frame = all.calls as f64 / frames,
                    worker_ms_per_frame = all.ticks.saturating_sub(main.ticks) as f64 * us_per_tick
                        / (1_000.0 * frames),
                    main_thread_ms_per_frame = main.ticks as f64 * us_per_tick / (1_000.0 * frames),
                    max_us = all.max as f64 * us_per_tick,
                    kind = key & EVENT_KIND,
                    "T_update scheduler or phase"
                );
            }
        }
        jobs.sort_unstable_by_key(|(key, all, _)| (std::cmp::Reverse(all.ticks), *key));
        for (rva, all, main) in jobs.into_iter().take(50) {
            tracing::info!(
                rva = format_args!("{rva:#x}"),
                core_ms_per_frame = all.ticks as f64 * us_per_tick / (1_000.0 * frames),
                main_thread_ms_per_frame = main.ticks as f64 * us_per_tick / (1_000.0 * frames),
                calls_per_frame = all.calls as f64 / frames,
                max_us = all.max as f64 * us_per_tick,
                "T_update payload"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recording_handles_hash_collisions_and_keeps_maximum() {
        let shard = Box::new(Shard::new());
        // Consecutive low buckets collide when only these high bits differ.
        let first = 0x1234;
        let second = (1..u32::MAX)
            .find(|&key| {
                key != first
                    && (key.wrapping_mul(0x9e37_79b9) >> 20)
                        == (first.wrapping_mul(0x9e37_79b9) >> 20)
            })
            .unwrap();
        shard.record(first, 10);
        shard.record(second, 24);
        shard.record(first, 11);
        let rows: HashMap<_, _> = shard
            .entries
            .iter()
            .filter_map(|entry| entry.read().unwrap())
            .collect();
        assert_eq!(
            (rows[&first].ticks, rows[&first].calls, rows[&first].max),
            (21, 2, 11)
        );
        assert_eq!(
            (rows[&second].ticks, rows[&second].calls, rows[&second].max),
            (24, 1, 24)
        );
    }

    #[test]
    fn ring_wrap_retains_complete_records() {
        let shard = Box::new(Shard::new());
        for n in 1..=RING_LEN + 3 {
            shard.event(n as u64, n as u64 + 1, n, WAIT | 0x5098988, n as u32);
        }
        let mut events: Vec<_> = shard.ring.iter().filter_map(Event::read).collect();
        events.sort_unstable();
        assert_eq!(events.len(), RING_LEN);
        for (index, (start, end, subject, tag)) in events.into_iter().enumerate() {
            assert_eq!(start, index as u64 + 4);
            assert_eq!(end, start + 1);
            assert_eq!(subject, start);
            assert_eq!(tag, (u64::from(WAIT | 0x5098988) << 32) | start);
        }
    }
}
