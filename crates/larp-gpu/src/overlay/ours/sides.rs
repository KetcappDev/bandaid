//! How much of the frame's two processor sides is work and how much is standing for a free processor, for the
//! performance panel.
//!
//! (Port: used only with `LARP_OVERLAY_OURS=1`: the panel's `super` asks [`shares`] while it shows, and the
//! threads tell their side through `super::told`, which asks the switch first.)
//!
//! While the panel shows, a thread of ours (`larp-sides`) looks about 30 times a second, at uneven intervals, at
//! the scheduling state of every thread of the process (the system's process list, as `LARP_PAR_SPAN` reads it)
//! and counts by side: threads running, threads ready to run that have no processor (ready, standby, deferred
//! ready), threads waiting for something else. Nothing is hooked and nothing is asked of the title's threads: a
//! look is one system call on this thread (some 0.2 to 0.5 ms of one logical processor, so about 10 ms of one
//! processor a second while the panel shows, nothing while it is hidden).
//!
//! The sides: **render** is the title's render thread, its recording threads (they reset lists), the threads
//! that execute or present, and our translating threads, each told here by itself the first time it does so
//! ([`told`]); **update** is every other thread of the title (its update thread and job pools; threads of ours
//! carry a name and count for neither). The figures are averages over the last looks (about three seconds).
//!
//! What it cannot see: two threads running on the two halves of one core each run slower than alone; both count
//! as running here.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

pub(crate) const UPDATE: usize = 0;
pub(crate) const RENDER: usize = 1;

/// The looks an average is over.
const WINDOW: usize = 90;

/// Threads told as the render side's: their ids.
static TOLD: Mutex<Vec<u32>> = Mutex::new(Vec::new());
/// By side, the last looks' counts of threads running, ready with no processor, waiting.
static LOOKS: Mutex<VecDeque<[[u16; 3]; 2]>> = Mutex::new(VecDeque::new());
/// When the panel last asked, in milliseconds since the first ask (+1; 0: never).
static ASKED: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static SAID: Cell<bool> = const { Cell::new(false) };
}

// (Port: other modules of this crate declare some of these with other types.)
#[allow(clashing_extern_declarations)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcessId() -> u32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
    fn CloseHandle(handle: isize) -> i32;
    fn GetThreadDescription(thread: isize, text: *mut *mut u16) -> i32;
    fn LocalFree(memory: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
}

#[allow(clashing_extern_declarations)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, info: *mut u8, len: u32, returned: *mut u32) -> i32;
}

/// This thread is of the render side (it runs the title's render phases, resets lists, executes or presents, or
/// translates lists). A flag of the thread after the first call.
#[inline]
pub(crate) fn told() {
    if !SAID.get() {
        SAID.set(true);
        // SAFETY: no arguments.
        let id = unsafe { GetCurrentThreadId() };
        TOLD.lock().unwrap_or_else(|e| e.into_inner()).push(id);
    }
}

fn clock() -> u64 {
    static FIRST: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    FIRST.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// The panel asks: by side (`UPDATE`, `RENDER`) the threads running, ready with no processor, and waiting, on
/// average over the last looks; `None` until there are some. Keeps the looking thread going (started at the
/// first ask; it rests when nothing has asked for a second).
pub(crate) fn shares() -> Option<[[f32; 3]; 2]> {
    if ASKED.swap(clock(), Relaxed) == 0 {
        let _ = std::thread::Builder::new().name("larp-sides".into()).spawn(look);
    }
    let looks = LOOKS.lock().unwrap_or_else(|e| e.into_inner());
    if looks.len() < 10 {
        return None;
    }
    let mut sums = [[0f32; 3]; 2];
    for look in looks.iter() {
        for side in 0..2 {
            for state in 0..3 {
                sums[side][state] += f32::from(look[side][state]);
            }
        }
    }
    let n = looks.len() as f32;
    Some(sums.map(|side| side.map(|v| v / n)))
}

fn look() {
    // SAFETY: no arguments.
    let process = u64::from(unsafe { GetCurrentProcessId() });
    let mut buf: Vec<u64> = vec![0; 1 << 19];
    // Whether a thread carries a name (ours do; the title's do not).
    let mut named: HashMap<u32, bool> = HashMap::new();
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    // (Port: the cores window's owners, `OwnerSampler`.)
    let mut owner_sampler = OwnerSampler::default();
    let mut times: Vec<(u32, u64)> = Vec::new();
    loop {
        if clock().saturating_sub(ASKED.load(Relaxed)) > 1000 {
            LOOKS.lock().unwrap_or_else(|e| e.into_inner()).clear();
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        // Uneven, so that the looks do not fall in step with the frames: 20 to 44 ms.
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        std::thread::sleep(Duration::from_micros(20_000 + seed % 24_000));
        let mut len = 0u32;
        // SAFETY: a buffer of its size; the call fills it with entries that point inside it.
        let status = unsafe { NtQuerySystemInformation(5, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len) };
        if status != 0 {
            if (len as usize) > buf.len() * 8 {
                buf.resize((len as usize).div_ceil(8) + 8192, 0);
            }
            continue;
        }
        // SAFETY: the bytes the call wrote, inside the buffer.
        let bytes: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), (len as usize).min(buf.len() * 8)) };
        let word = |at: usize, n: usize| -> u64 { bytes[at..at + n].iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b)) };
        let told: Vec<u32> = TOLD.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut counts = [[0u16; 3]; 2];
        times.clear();
        let mut at = 0usize;
        let mut found = false;
        loop {
            if at + 0x100 > bytes.len() {
                break;
            }
            let next = word(at, 4) as usize;
            if word(at + 0x50, 8) == process {
                let threads = word(at + 4, 4) as usize;
                for t in 0..threads {
                    let e = at + 0x100 + t * 0x50;
                    if e + 0x50 > bytes.len() {
                        break;
                    }
                    let tid = word(e + 0x30, 8) as u32;
                    times.push((tid, word(e, 8) + word(e + 8, 8)));
                    let side = if told.contains(&tid) {
                        RENDER
                    } else if *named.entry(tid).or_insert_with(|| has_name(tid)) {
                        continue;
                    } else {
                        UPDATE
                    };
                    // States: 2 running; 1 ready, 3 standby, 7 deferred ready; the rest wait.
                    let state = match word(e + 0x44, 4) {
                        2 => 0,
                        1 | 3 | 7 => 1,
                        _ => 2,
                    };
                    counts[side][state] += 1;
                }
                found = true;
                break;
            }
            if next == 0 {
                break;
            }
            at += next;
        }
        if found {
            owner_sampler.sample(&times, &told);
            let mut looks = LOOKS.lock().unwrap_or_else(|e| e.into_inner());
            looks.push_back(counts);
            if looks.len() > WINDOW {
                looks.pop_front();
            }
        }
        if named.len() > 4096 {
            named.clear();
        }
    }
}

/// Whether thread `tid` carries a description (a thread that cannot be asked counts as named: not the title's).
fn has_name(tid: u32) -> bool {
    // SAFETY: plain calls; the description is the system's string, freed with LocalFree.
    unsafe {
        let handle = OpenThread(0x0800, 0, tid);
        if handle == 0 {
            return true;
        }
        let mut text: *mut u16 = std::ptr::null_mut();
        let mut named = false;
        if GetThreadDescription(handle, &mut text) >= 0 && !text.is_null() {
            named = *text != 0;
            LocalFree(text.cast());
        }
        CloseHandle(handle);
        named
    }
}

// ---- the cores window ------------------------------------------------------------
//
// Whose processor time each core carries. Every half second the looking thread also takes each thread's processor
// time (the same process list) and the PC's processors' busy time (class 8), and sorts the threads by owner: the
// title's update and render threads, the builders (`larp-xlate`), our submitting threads, audio, the layer's
// other threads, the driver's and the system's threads in the process, and other programs. Which processor a
// thread ran on cannot be asked without a kernel trace, so a thread's time is laid over the cores it is allowed
// (its CPU sets and affinity) by how busy each of them was; each core's whole busy time and each owner's total
// are measured.

/// The owners, in the window's order.
pub(crate) const OWNERS: usize = 8;
pub(crate) const OWNER_NAMES: [&str; OWNERS] =
    ["game update", "game render", "builders", "submit (ours)", "audio", "layer other", "driver + system", "other programs"];
const GAME_UPDATE: usize = 0;
const GAME_RENDER: usize = 1;
pub(crate) const BUILDERS: usize = 2;
pub(crate) const SUBMIT: usize = 3;
const AUDIO: usize = 4;
const LAYER: usize = 5;
const DRIVER: usize = 6;
const OTHER: usize = 7;

/// The last half second's figures, in ms a second.
#[derive(Clone, Default)]
pub(crate) struct Owners {
    /// Each logical processor's time by owner.
    pub(crate) per_core: Vec<[f32; OWNERS]>,
    /// Each logical processor's whole busy time (whatever ran).
    pub(crate) core_busy: Vec<f32>,
    /// Each owner's time over all processors (other programs: the PC's busy time less this process's).
    pub(crate) total: [f32; OWNERS],
    /// This process's time.
    pub(crate) process: f32,
    /// Each owner's busiest single thread's time.
    pub(crate) busiest: [f32; OWNERS],
    /// The biggest threads counted as the layer's other: (name, its threads' digits as `#`; ms a second over all of
    /// them, smoothed over about two seconds; how many threads), biggest first, at most [`LAYER_TOP`].
    pub(crate) layer_top: Vec<(String, f32, u32)>,
}

/// How many of the layer's other threads the window names.
const LAYER_TOP: usize = 6;
/// The least a name group takes to be named: 1 % of one processor, ms a second.
const LAYER_SHOWN_MS: f32 = 10.0;

static OWNERS_NOW: Mutex<Option<Owners>> = Mutex::new(None);

/// The last figures; keeps the looking thread going as [`shares`] does.
pub(crate) fn owners() -> Option<Owners> {
    if ASKED.swap(clock(), Relaxed) == 0 {
        let _ = std::thread::Builder::new().name("larp-sides".into()).spawn(look);
    }
    OWNERS_NOW.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// What a thread is, found once: its kind, and the processors it may run on.
#[derive(Clone, Copy)]
struct Info {
    kind: Kind,
    mask: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// The title's: update or render by whether it told.
    Title,
    /// Ours, named: submitting if it told, else the layer's.
    Named,
    Fixed(usize),
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

#[allow(clashing_extern_declarations)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetThreadGroupAffinity(thread: isize, affinity: *mut GroupAffinity) -> i32;
    fn GetModuleHandleExW(flags: u32, address: *const u16, module: *mut isize) -> i32;
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn GetProcAddress(module: isize, name: *const u8) -> *const core::ffi::c_void;
}

#[allow(clashing_extern_declarations)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationThread(thread: isize, class: u32, info: *mut u64, len: u32, returned: *mut u32) -> i32;
}

type SelectedMasks = unsafe extern "system" fn(isize, *mut GroupAffinity, u16, *mut u16) -> i32;

/// `GetThreadSelectedCpuSetMasks` (Windows 11), looked up so that older Windows still starts.
fn selected_masks() -> Option<SelectedMasks> {
    static F: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let f = *F.get_or_init(|| {
        let name: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        // SAFETY: plain lookups of a loaded module's export.
        unsafe {
            let module = GetModuleHandleW(name.as_ptr());
            if module == 0 { 0 } else { GetProcAddress(module, b"GetThreadSelectedCpuSetMasks\0".as_ptr()) as usize }
        }
    });
    // SAFETY: the export of that name has this signature.
    (f != 0).then(|| unsafe { std::mem::transmute::<usize, SelectedMasks>(f) })
}

fn name_of(handle: isize) -> String {
    let mut text: *mut u16 = std::ptr::null_mut();
    let mut name = String::new();
    // SAFETY: the system's string, read up to its end and freed with LocalFree.
    unsafe {
        if GetThreadDescription(handle, &mut text) >= 0 && !text.is_null() {
            let mut n = 0;
            while *text.add(n) != 0 && n < 256 {
                n += 1;
            }
            name = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
        }
    }
    name
}

fn info_of(tid: u32, all: u64) -> (Info, String) {
    // SAFETY: plain queries of a thread of this process; the handle is closed.
    unsafe {
        let handle = OpenThread(0x0840, 0, tid);
        if handle == 0 {
            return (Info { kind: Kind::Fixed(DRIVER), mask: all }, String::new());
        }
        let name = name_of(handle);
        let kind = if name.is_empty() {
            // Unnamed: the title's if it starts in the program itself, else the driver's or the system's.
            let mut start = 0u64;
            let mut module = 0isize;
            let exe = GetModuleHandleW(std::ptr::null());
            if NtQueryInformationThread(handle, 9, &mut start, 8, std::ptr::null_mut()) == 0
                && start != 0
                && GetModuleHandleExW(6, start as *const u16, &mut module) != 0
                && module == exe
            {
                Kind::Title
            } else {
                Kind::Fixed(DRIVER)
            }
        } else {
            let lower = name.to_ascii_lowercase();
            if lower.starts_with("larp-xlate") {
                Kind::Fixed(BUILDERS)
            } else if lower.starts_with("larp-behind") {
                // `LARP_BEHIND=1`'s thread runs the frame's submission behind the title: ours, submitting,
                // whether or not it told.
                Kind::Fixed(SUBMIT)
            } else if ["apu", "dsp", "xma", "audio", "opus", "sound"].iter().any(|w| lower.contains(w)) {
                Kind::Fixed(AUDIO)
            } else if lower.starts_with("title") {
                Kind::Title
            } else {
                Kind::Named
            }
        };
        let mut mask = all;
        let mut affinity = GroupAffinity::default();
        if GetThreadGroupAffinity(handle, &mut affinity) != 0 && affinity.group == 0 && affinity.mask != 0 {
            mask &= affinity.mask as u64;
        }
        if let Some(f) = selected_masks() {
            let mut sets = [GroupAffinity::default(); 4];
            let mut required = 0u16;
            if f(handle, sets.as_mut_ptr(), 4, &mut required) != 0 && required > 0 {
                let chosen = sets[..usize::from(required).min(4)].iter().filter(|g| g.group == 0).fold(0u64, |m, g| m | g.mask as u64);
                if chosen & mask != 0 {
                    mask &= chosen;
                }
            }
        }
        CloseHandle(handle);
        (Info { kind, mask: if mask == 0 { all } else { mask } }, name)
    }
}

/// Each logical processor's busy time so far (100 ns), from the system's processors' times (class 8).
fn core_times() -> Vec<u64> {
    let n = std::thread::available_parallelism().map_or(1, |n| n.get()).min(64);
    let mut buf = vec![0u64; n * 6];
    let mut len = 0u32;
    // SAFETY: a buffer of its size in bytes; class 8 fills six quadwords a processor.
    let status = unsafe { NtQuerySystemInformation(8, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len) };
    if status != 0 {
        return Vec::new();
    }
    let got = (len as usize / 48).min(n);
    (0..got).map(|p| (buf[p * 6 + 1] + buf[p * 6 + 2]).saturating_sub(buf[p * 6])).collect()
}

/// The owners' state between samples.
#[derive(Default)]
struct OwnerSampler {
    at: Option<Instant>,
    threads: HashMap<u32, u64>,
    cores: Vec<u64>,
    infos: HashMap<u32, (Info, Instant)>,
    /// Each thread's name group ([`group_of`]), found with its [`Info`].
    names: HashMap<u32, std::sync::Arc<str>>,
    /// The layer's other threads' time by name group, smoothed: ms a second and the threads last counted.
    layer: HashMap<std::sync::Arc<str>, (f32, u32)>,
    /// When the biggest were last written to the log.
    logged: Option<Instant>,
}

/// A thread's name with its trailing number as `#` ("larp-pipelines-3" is "larp-pipelines-#"), so that a pool's
/// threads count together; "(no name)" for one without.
fn group_of(name: &str) -> std::sync::Arc<str> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "(no name)".into();
    }
    let stem = trimmed.trim_end_matches(|c: char| c.is_ascii_digit());
    if stem.len() < trimmed.len() { format!("{stem}#").into() } else { trimmed.into() }
}

/// What a known thread of the layer's does, for the window: a few words after its name.
fn hint_of(group: &str) -> Option<&'static str> {
    let g = group.to_ascii_lowercase();
    let known: [(&str, &str); 22] = [
        ("larp-pipeline-blobs", "cached pipelines loaded"),
        ("larp-pipelines-progress", "pipeline progress"),
        ("larp-pipelines", "shader pipelines made"),
        ("larp-shed-dxil", "shader code let go"),
        ("larp-sides", "this window's own count"),
        ("larp-heapfeed-copy", "heap copies"),
        ("larp-heap-ahead", "heaps made ahead"),
        ("larp-feed-send", "heap feed sends"),
        ("larp-bufahead", "buffers made ahead"),
        ("larp-copy-slabs", "copies"),
        ("larp-textures", "texture events"),
        ("larp-detile-band", "textures untiled"),
        ("larp-mips", "texture levels streamed"),
        ("larp-mip-compaction", "texture levels packed"),
        ("larp-completion-reap", "finished work let go"),
        ("larp-submit-reap", "finished work let go"),
        ("larp-reaper", "finished work let go"),
        ("larp-log", "the log written"),
        ("larp-rawinput", "mouse input"),
        ("dstorage", "file reads (DirectStorage)"),
        ("sl.", "NVIDIA Streamline"),
        ("larp-frame-pacer", "frame pacing"),
    ];
    known.iter().find(|(k, _)| g.starts_with(k)).map(|(_, v)| *v)
}

impl OwnerSampler {
    /// Takes a sample of `threads` (id, processor time in 100 ns) at most every half second.
    fn sample(&mut self, threads: &[(u32, u64)], told: &[u32]) {
        let now = Instant::now();
        if self.at.is_some_and(|at| now.duration_since(at) < Duration::from_millis(500)) {
            return;
        }
        let cores = core_times();
        if cores.is_empty() {
            return;
        }
        let n = cores.len();
        let all = if n >= 64 { u64::MAX } else { (1u64 << n) - 1 };
        if let Some(at) = self.at.filter(|_| self.cores.len() == n) {
            let secs = now.duration_since(at).as_secs_f32().max(0.001);
            let to_ms = |v: u64| v as f32 / 1e4 / secs;
            let busy: Vec<f32> = cores.iter().zip(&self.cores).map(|(&a, &b)| to_ms(a.saturating_sub(b))).collect();
            let mut per_core = vec![[0f32; OWNERS]; n];
            let mut total = [0f32; OWNERS];
            let mut busiest = [0f32; OWNERS];
            let mut process = 0f32;
            let mut layer_now: HashMap<std::sync::Arc<str>, (f32, u32)> = HashMap::new();
            for &(tid, time) in threads {
                let Some(&before) = self.threads.get(&tid) else { continue };
                let ms = to_ms(time.saturating_sub(before));
                if ms <= 0.0 {
                    continue;
                }
                let stale = self.infos.get(&tid).is_none_or(|(_, at)| now.duration_since(*at) > Duration::from_secs(5));
                if stale {
                    let (info, name) = info_of(tid, all);
                    self.infos.insert(tid, (info, now));
                    self.names.insert(tid, group_of(&name));
                }
                let info = self.infos[&tid].0;
                let owner = match info.kind {
                    Kind::Title => if told.contains(&tid) { GAME_RENDER } else { GAME_UPDATE },
                    Kind::Named => if told.contains(&tid) { SUBMIT } else { LAYER },
                    Kind::Fixed(o) => o,
                };
                total[owner] += ms;
                busiest[owner] = busiest[owner].max(ms);
                if owner == LAYER {
                    let group = self.names.get(&tid).cloned().unwrap_or_else(|| group_of(""));
                    let e = layer_now.entry(group).or_insert((0.0, 0));
                    e.0 += ms;
                    e.1 += 1;
                }
                process += ms;
                let weight: f32 = (0..n).filter(|&c| info.mask >> c & 1 == 1).map(|c| busy[c]).sum();
                let count = (0..n).filter(|&c| info.mask >> c & 1 == 1).count().max(1) as f32;
                for c in (0..n).filter(|&c| info.mask >> c & 1 == 1) {
                    per_core[c][owner] += if weight > 0.0 { ms * busy[c] / weight } else { ms / count };
                }
            }
            // A core cannot carry more than it was busy: the laid-over shares scaled down to it; the rest of its busy
            // time is other programs'.
            for c in 0..n {
                let ours: f32 = per_core[c][..OTHER].iter().sum();
                if ours > busy[c] && ours > 0.0 {
                    let k = busy[c] / ours;
                    for v in &mut per_core[c][..OTHER] {
                        *v *= k;
                    }
                }
                let ours: f32 = per_core[c][..OTHER].iter().sum();
                per_core[c][OTHER] = (busy[c] - ours).max(0.0);
            }
            total[OTHER] = (busy.iter().sum::<f32>() - process).max(0.0);
            // The layer's other threads by name, each half second's count eased in (about two seconds), so the list
            // holds still enough to read; a name not seen eases out and is dropped once next to nothing.
            const EASE: f32 = 0.3;
            for (_, (ms, _)) in self.layer.iter_mut() {
                *ms *= 1.0 - EASE;
            }
            for (group, (ms, count)) in layer_now {
                let e = self.layer.entry(group).or_insert((0.0, 0));
                e.0 += ms * EASE;
                e.1 = count;
            }
            self.layer.retain(|_, (ms, _)| *ms >= 0.05);
            let mut top: Vec<(String, f32, u32)> = self
                .layer
                .iter()
                .map(|(g, &(ms, count))| (hint_of(g).map_or_else(|| g.to_string(), |h| format!("{g}  {h}")), ms, count))
                .collect();
            // Only what takes 1 % of a processor or more (10 ms a second): the rest is no cause.
            top.retain(|t| t.1 >= LAYER_SHOWN_MS);
            top.sort_by(|a, b| b.1.total_cmp(&a.1));
            top.truncate(LAYER_TOP);
            // And every ten seconds the same in the log, so a player's log names what the window showed.
            if self.logged.is_none_or(|at| now.duration_since(at) >= Duration::from_secs(10)) && !top.is_empty() {
                self.logged = Some(now);
                let list: Vec<String> = top.iter().map(|(n, ms, c)| format!("{n} {ms:.0} ms/s x{c}")).collect();
                tracing::info!(
                    layer_other_ms_per_s = total[LAYER],
                    process_ms_per_s = process,
                    "cores window: layer other, biggest: {}",
                    list.join("; ")
                );
            }
            *OWNERS_NOW.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Owners { per_core, core_busy: busy, total, process, busiest, layer_top: top });
        }
        self.at = Some(now);
        self.cores = cores;
        self.threads = threads.iter().copied().collect();
        if self.infos.len() > 8192 {
            self.infos.clear();
            self.names.clear();
        }
    }
}
