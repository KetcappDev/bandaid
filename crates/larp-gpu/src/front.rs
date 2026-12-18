//! Whether the game's window is the one in front, said in the log, and what the process may ask of the system
//! for itself when it is not.
//!
//! The same process can run a few milliseconds a frame faster with its window in front than behind another
//! window. Windows treats the two differently (its documentation, "Quality of Service" and "Priority Boosts"): a
//! process whose window is in focus has High quality of service, one whose window is only visible Medium
//! ("varies by platform, between High and Low", which on processors of two kinds of cores may prefer the efficient
//! ones), one minimized or fully covered Low; the process of the foreground window has its priority class raised
//! over the background processes'. So the log says which of the two states a run was in, and where its threads ran:
//!
//! - once a presented frame, on the presenting thread ([`frame`]): is the foreground window one of this process's
//!   (two plain queries, under a microsecond), with a line at every change;
//! - once a list reset, an execute, a translated list and a present ([`here`]): the class of the processor the
//!   thread is on at that moment (one read of the processor's number; the classes are the host's own description,
//!   `GetLogicalProcessorInformationEx`, read once), so a run behind another window that is moved to the efficient
//!   cores shows it;
//! - with the frame line every five seconds ([`line`]): both, with the card scheduler's priority class of the
//!   process (`D3DKMTGetProcessSchedulingPriorityClass`) and what DXGI tells of how the swap chain's frames reach
//!   the screen (`IDXGISwapChainMedia::GetFrameStatisticsMedia`'s composition mode, if this swap chain answers
//!   that interface at all; the certain way is the system's present events, which need a trace).
//!
//! The switches (all off by default; none names a processor, a core or a mask):
//! - `LARP_GPU_PRIORITY=high`: the layer's three host queues are made with `D3D12_COMMAND_QUEUE_PRIORITY_HIGH`
//!   ([`queue_priority`]; a queue the device refuses at that priority is made as today's);
//! - `LARP_GPU_CLASS=above|high`: the process asks the card's scheduler for that priority class of its own
//!   (`D3DKMTSetProcessSchedulingPriorityClass`, [`start`]); the answer and the class read back are logged, and a
//!   refusal changes nothing.
//! (`LARP_QOS=high` and `LARP_CPU_CLASS` are the processor's side: `larp_hle::runtime::use_console_timers`.)

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dxgi::{DXGI_FRAME_STATISTICS_MEDIA, IDXGISwapChain3, IDXGISwapChainMedia};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, IsIconic};
use windows::core::Interface;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> isize;
    fn GetCurrentProcessId() -> u32;
    fn GetCurrentProcessorNumber() -> u32;
    fn GetLogicalProcessorInformationEx(relation: u32, buffer: *mut u8, len: *mut u32) -> i32;
}

#[link(name = "gdi32")]
unsafe extern "system" {
    fn D3DKMTSetProcessSchedulingPriorityClass(process: isize, class: i32) -> i32;
    fn D3DKMTGetProcessSchedulingPriorityClass(process: isize, class: *mut i32) -> i32;
}

/// The kinds of thread [`here`] is asked from.
pub(crate) const RECORDING: usize = 0;
pub(crate) const EXECUTING: usize = 1;
pub(crate) const TRANSLATING: usize = 2;
pub(crate) const PRESENTING: usize = 3;
const KINDS: [&str; 4] = ["recording (a list reset)", "executing", "translating (a list)", "presenting"];

/// Per kind: asks, and those that found the thread on a processor of a lower efficiency class than the host's
/// highest (an efficient core, where the host has two kinds). Since the last line.
static WHERE: [[AtomicU64; 2]; 4] = [const { [const { AtomicU64::new(0) }; 2] }; 4];

/// The host's processors: per processor number (of the first group; a host of more than 64 is not classed) whether
/// its efficiency class is below the highest, and how many classes there are.
fn classes() -> &'static ([bool; 64], usize) {
    static CLASSES: OnceLock<([bool; 64], usize)> = OnceLock::new();
    CLASSES.get_or_init(|| {
        const CORE: u32 = 0; // RelationProcessorCore
        let mut class = [0u8; 64];
        let mut len = 0u32;
        // SAFETY: the first call asks the length; the second fills a buffer of that length.
        unsafe { GetLogicalProcessorInformationEx(CORE, std::ptr::null_mut(), &mut len) };
        let mut bytes = vec![0u8; len as usize];
        // SAFETY: as above.
        if len == 0 || unsafe { GetLogicalProcessorInformationEx(CORE, bytes.as_mut_ptr(), &mut len) } == 0 {
            return ([false; 64], 1);
        }
        // Each entry: relationship u32, size u32, then the core's flags u8, efficiency class u8, 20 reserved bytes,
        // group count u16, and per group a mask of processors (u64) with its group number (u16).
        let mut at = 0usize;
        let mut seen: Vec<u8> = Vec::new();
        while at + 48 <= (len as usize).min(bytes.len()) {
            let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or_default()) as usize;
            if size < 48 || at + size > bytes.len() {
                break;
            }
            let efficiency = bytes[at + 9];
            let mask = u64::from_le_bytes(bytes[at + 32..at + 40].try_into().unwrap_or_default());
            let group = u16::from_le_bytes(bytes[at + 40..at + 42].try_into().unwrap_or_default());
            if group == 0 {
                for (p, c) in class.iter_mut().enumerate() {
                    if (mask >> p) & 1 == 1 {
                        *c = efficiency;
                    }
                }
            }
            if !seen.contains(&efficiency) {
                seen.push(efficiency);
            }
            at += size;
        }
        let top = seen.iter().copied().max().unwrap_or(0);
        (class.map(|c| c < top), seen.len().max(1))
    })
}

/// Whether logical processor `p` is of a lower efficiency class than the host's highest (never where the host has
/// one kind of core). (for its performance panel, `overlay::ours`.)
pub(crate) fn lower_class(p: usize) -> bool {
    let (lower, kinds) = classes();
    *kinds >= 2 && lower.get(p).copied().unwrap_or(false)
}

/// Counts where this thread runs right now, as one of `kind` ([`RECORDING`] and the others).
#[inline]
pub(crate) fn here(kind: usize) {
    let (lower, kinds) = classes();
    if *kinds < 2 {
        return;
    }
    // SAFETY: a plain query.
    let p = unsafe { GetCurrentProcessorNumber() } as usize;
    WHERE[kind][0].fetch_add(1, Relaxed);
    if lower.get(p).copied().unwrap_or(false) {
        WHERE[kind][1].fetch_add(1, Relaxed);
    }
}

// ---------------------------------------------------------------- bandaid: LARP_PLACE
//
// `LARP_PLACE=fast` (off by default): larp's own threads on the card's path (the translating threads `larp-xlate`,
// `larp-feed-send`, `larp-feed-copy`, `larp-heap-ahead`, `larp-relay`, `larp-land`, `larp-textures`) and the title's
// submitting thread (the one that calls ExecuteCommandLists, at its first execute) prefer the processors of the
// host's highest efficiency class: `SetThreadSelectedCpuSets` with the CPU set ids of that class within the
// process's processors (a preference the scheduler keeps where it can, not a mask; the host's own description,
// `GetSystemCpuSetInformation`). A host with one class, a host that does not describe its sets, or a refused call:
// nothing is changed (today's path), said once. `LARP_PLACE_PRIO=above|highest` (off by default): the same threads
// also get THREAD_PRIORITY_ABOVE_NORMAL (1) or THREAD_PRIORITY_HIGHEST (2). Each thread's result is counted and
// the counts are said once at the start and with each `line`.

// (Handles as `isize`; `crate::bufahead` declares two of these with pointers.)
#[allow(clashing_extern_declarations)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetSystemCpuSetInformation(info: *mut u8, len: u32, returned: *mut u32, process: isize, flags: u32) -> i32;
    fn SetThreadSelectedCpuSets(thread: isize, ids: *const u32, count: u32) -> i32;
    fn GetCurrentThread() -> isize;
    fn SetThreadPriority(thread: isize, priority: i32) -> i32;
    fn GetProcessAffinityMask(process: isize, mask: *mut usize, system: *mut usize) -> i32;
    fn GetThreadPriority(thread: isize) -> i32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
    fn GetCurrentThreadId() -> u32;
}

// ---------------------------------------------------------------- bandaid: LARP_YIELD
//
// `LARP_YIELD=1` (off by default): the work that is not on the card's path gives way to the title's threads (a
// sampled heavy scene: at the frame's start 12-13 threads of the process wait for a processor, the title's recording
// threads 44 % of the time they could run). larp's threads of that kind (`background_thread`: the XMA decoder;
// not the pipeline workers, which the menu's hold waits for) run at THREAD_PRIORITY_BELOW_NORMAL and prefer the processors of the
// host's lowest efficiency class (CPU sets; nothing changed on a host of one class); work done inside a title call
// that the title does not wait for in its frame (`background_section`: the audio decoder's Opus packets inside
// XApuEnqueueCommand) runs at below-normal priority on the calling thread and its priority is put back after.

/// `LARP_YIELD=1`, read once.
pub fn yield_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_YIELD").is_ok_and(|v| v.trim() == "1");
        if on {
            let ids = lowest_sets();
            tracing::info!(
                "bandaid yield (LARP_YIELD=1): background work at below-normal priority, preferring {} processors of the lowest efficiency class",
                ids.len()
            );
        }
        on
    })
}

/// The CPU set ids of the host's lowest efficiency class within the process's processors; empty on a host of one
/// class or one that does not describe its sets.
fn lowest_sets() -> &'static Vec<u32> {
    &class_sets().0
}

/// The CPU set ids of the host's highest efficiency class within the process's processors (as [`lowest_sets`]).
fn highest_sets() -> &'static Vec<u32> {
    &class_sets().1
}

/// ([`lowest_sets`], [`highest_sets`]).
fn class_sets() -> &'static (Vec<u32>, Vec<u32>) {
    static IDS: OnceLock<(Vec<u32>, Vec<u32>)> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut len = 0u32;
        // SAFETY: the first call asks the length; the second fills a buffer of that length (8-byte words).
        unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, 0, 0) };
        let mut words = vec![0u64; (len as usize).div_ceil(8)];
        if len == 0 || unsafe { GetSystemCpuSetInformation(words.as_mut_ptr().cast(), len, &mut len, 0, 0) } == 0 {
            return (Vec::new(), Vec::new());
        }
        let (mut allowed, mut system) = (0usize, 0usize);
        // SAFETY: this process's pseudo handle and places for the answers.
        let masked = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } != 0;
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
        // The SoC's low-power E cores (no third-level cache shared with the P cores; a Core Ultra's two) are left
        // out of both classes, as the hybrid tiers leave them out: on such a host they report the E cores' class,
        // and work sent to "the slow class" landed on them too.
        let lpe = larp_core::thread_policy::hybrid_topology().map_or(0, |t| t.lpe_mask);
        let mut sets: Vec<(u32, u8)> = Vec::new();
        let mut at = 0usize;
        while at + 20 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default()) as usize;
            if size < 20 || at + size > bytes.len() {
                break;
            }
            let kind = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or_default());
            let group = u16::from_le_bytes(bytes[at + 12..at + 14].try_into().unwrap_or_default());
            let p = bytes[at + 14];
            if kind == 0 && group == 0 && (!masked || p >= 64 || (allowed >> p) & 1 == 1) && (p >= 64 || (lpe >> p) & 1 == 0) {
                sets.push((u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap_or_default()), bytes[at + 18]));
            }
            at += size;
        }
        let (Some(low), Some(high)) = (sets.iter().map(|s| s.1).min(), sets.iter().map(|s| s.1).max()) else {
            return (Vec::new(), Vec::new());
        };
        if low == high {
            return (Vec::new(), Vec::new());
        }
        (sets.iter().filter(|s| s.1 == low).map(|s| s.0).collect(), sets.iter().filter(|s| s.1 == high).map(|s| s.0).collect())
    })
}

// ---------------------------------------------------------------- bandaid: LARP_CORES=smt
//
// Both hardware threads of a fast core were busy most of the time in heavy scenes, so each ran at
// about two thirds of a core. `LARP_CORES=smt` (off by default; it includes `spill`): from the host's description
// (CPU sets: logical processor, core, efficiency class), the fast class's cores are split into their first hardware
// threads ("primaries") and the others ("siblings"); the slower classes stay as they are. The title's frame-critical
// threads (its job pool placed on console processors 0-7, the threads it places on all fourteen (the render and
// submit threads), every thread that has reset a command list or executed one) prefer the fast class whole, with an
// ideal processor on a primary, one after another; everything else of the title's and the layer's throughput threads
// prefer the siblings and the slower classes, so no primary runs anything but frame-critical work. CPU sets only (a
// preference the scheduler keeps where it can), no mask; nothing on a host without a second hardware thread on its
// fast cores.

/// The sets of [`smt_on`]: (whole fast class, siblings and slower classes, the primaries' processor numbers).
struct SmtSets {
    whole: Vec<u32>,
    shared: Vec<u32>,
    primaries: Vec<u8>,
    said: String,
    /// `LARP_CORES_SPLIT`: `whole` is the update's part of the fast cores, `shared` every other processor.
    split: bool,
    /// `LARP_CORES_CHAIN`: the processors kept for the update's chain (in neither of the two above); else empty.
    chain: Vec<u32>,
    /// The cores those are.
    chain_cores: usize,
}

/// The processors kept for the update's chain (`LARP_CORES_CHAIN` with [`smt_on`]).
fn chain_kept() -> Option<&'static SmtSets> {
    if !smt_on() {
        return None;
    }
    smt_sets().as_ref().filter(|s| !s.chain.is_empty())
}

/// `LARP_CORES_CHAIN`: the calling job worker begins a node of the graph the update thread stands on: it runs
/// on the kept cores until [`chain_leave`]. False without kept cores.
///
/// One worker for each kept core at a time, so that the core's other hardware thread stays idle beside it: a
/// worker that finds every kept core taken stays where it is (false).
pub fn chain_enter() -> bool {
    let Some(sets) = chain_kept() else { return false };
    if ON_KEPT.fetch_add(1, Relaxed) >= sets.chain_cores as u32 {
        ON_KEPT.fetch_sub(1, Relaxed);
        return false;
    }
    // SAFETY: this thread's pseudo handle; ids the host listed.
    if unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), sets.chain.as_ptr(), sets.chain.len() as u32) } == 0 {
        ON_KEPT.fetch_sub(1, Relaxed);
        return false;
    }
    true
}

/// Job workers on the kept cores now ([`chain_enter`]).
static ON_KEPT: AtomicU32 = AtomicU32::new(0);

/// The calling job worker, which [`chain_enter`] moved, is off the chain again: back on the frame-critical
/// threads' processors.
pub fn chain_leave() {
    if let Some(sets) = chain_kept() {
        // SAFETY: as above.
        unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), sets.whole.as_ptr(), sets.whole.len() as u32) };
        ON_KEPT.fetch_sub(1, Relaxed);
    }
}

/// With `LARP_CORES_SPLIT` (and [`smt_on`]): the processors of every thread that is not one of the title's
/// frame-critical ones; a raise of such a thread for a wait keeps it there.
fn split_rest() -> Option<&'static Vec<u32>> {
    if !smt_on() {
        return None;
    }
    smt_sets().as_ref().filter(|s| s.split).map(|s| &s.shared)
}

/// The sets a thread of the layer's is raised onto while the title waits for it: the fast class, or with
/// `LARP_CORES_SPLIT` the rest's part ([`split_rest`]).
fn raised_sets() -> &'static Vec<u32> {
    if let Some(sets) = chain_kept() {
        return &sets.whole;
    }
    split_rest().unwrap_or_else(|| highest_sets())
}

/// `LARP_CORES_SPLIT`: the calling thread is the title's update thread: placed as a frame-critical thread,
/// once.
pub fn update_thread_place() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if DONE.replace(true) {
        return;
    }
    // (The menu's "Game threads on fast cores" knows the update thread from here.)
    update_thread_seen();
    if let Some(sets) = chain_kept() {
        // (`LARP_CORES_CHAIN`: the update thread itself lives on the kept cores; it runs about 1 ms a tick.)
        // SAFETY: this thread's pseudo handle; ids the host listed.
        unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), sets.chain.as_ptr(), sets.chain.len() as u32) };
        return;
    }
    if split_rest().is_none() {
        return;
    }
    // SAFETY: this thread's pseudo handle.
    smt_place(unsafe { GetCurrentThread() }, true);
}

fn smt_sets() -> &'static Option<SmtSets> {
    static SETS: OnceLock<Option<SmtSets>> = OnceLock::new();
    SETS.get_or_init(|| {
        let mut len = 0u32;
        // SAFETY: the first call asks the length; the second fills a buffer of that length (8-byte words).
        unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, 0, 0) };
        let mut words = vec![0u64; (len as usize).div_ceil(8)];
        if len == 0 || unsafe { GetSystemCpuSetInformation(words.as_mut_ptr().cast(), len, &mut len, 0, 0) } == 0 {
            return None;
        }
        let (mut allowed, mut system) = (0usize, 0usize);
        // SAFETY: this process's pseudo handle and places for the answers.
        let masked = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } != 0;
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
        // (id, logical processor, core, class)
        let mut sets: Vec<(u32, u8, u8, u8)> = Vec::new();
        let mut at = 0usize;
        while at + 20 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default()) as usize;
            if size < 20 || at + size > bytes.len() {
                break;
            }
            let kind = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or_default());
            let group = u16::from_le_bytes(bytes[at + 12..at + 14].try_into().unwrap_or_default());
            let p = bytes[at + 14];
            if kind == 0 && group == 0 && p < 64 && (!masked || (allowed >> p) & 1 == 1) {
                let id = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap_or_default());
                sets.push((id, p, bytes[at + 15], bytes[at + 18]));
            }
            at += size;
        }
        let high = sets.iter().map(|s| s.3).max()?;
        let mut cores: Vec<u8> = sets.iter().filter(|s| s.3 == high).map(|s| s.2).collect();
        cores.sort_unstable();
        cores.dedup();
        let (mut whole, mut shared, mut primaries) = (Vec::new(), Vec::new(), Vec::new());
        let mut siblings = 0;
        // `LARP_CORES_SPLIT=<n>|auto` (off by default): the fast cores are split between the update and the rest.
        // The title's frame-critical threads (its job pools, the update thread) have the first fast cores whole,
        // both hardware threads of each; every other thread of the process (the title's recording and render
        // threads, the layer's builders, submission, sound, streaming) has the last `n` fast cores whole and the
        // slower classes. Why: the update's chain is slower with the recording beside it than with the processor
        // to itself, and the recording finishes early: the recording takes cores and core
        // halves the update needs and it does not. `auto`: a third of the fast cores, at least one. From the
        // host's description only; nothing with fewer than three fast cores.
        let split = match std::env::var("LARP_CORES_SPLIT").as_deref().map(str::trim) {
            Ok("auto") => (cores.len() / 3).max(1),
            Ok(v) => v.parse::<usize>().unwrap_or(0),
            Err(_) => 0,
        };
        let split = if cores.len() >= 3 { split.min(cores.len() - 1) } else { 0 };
        // `LARP_CORES_CHAIN=<n>|auto` (off by default): the first `n` fast cores are kept for the update's chain
        // alone. Why: the graph the update thread stands on is carried by about one thread at a time, in steps of
        // about 40 microseconds that never wait; its steps cost 20 ms a tick on a quiet processor and 25 beside the
        // recording, because the other hardware thread of the core is busy. No thread has these cores in its sets,
        // the process's default sets leave them out, and a job worker selects them only while it runs a node of the
        // graph waited for (`LARP_JOB_CHAIN=1`, `chain_enter`). `auto`: one core for each six fast cores, at least
        // one. Nothing with fewer than four fast cores.
        let chain_cores = match std::env::var("LARP_CORES_CHAIN").as_deref().map(str::trim) {
            Ok("auto") => (cores.len() / 6).max(1),
            Ok(v) => v.parse::<usize>().unwrap_or(0),
            Err(_) => 0,
        };
        let chain_cores = if cores.len() >= 4 && split == 0 { chain_cores.min(cores.len() / 2) } else { 0 };
        let mut chain = Vec::new();
        for (at, core) in cores.iter().enumerate() {
            let mut lps: Vec<&(u32, u8, u8, u8)> = sets.iter().filter(|s| s.3 == high && s.2 == *core).collect();
            lps.sort_unstable_by_key(|s| s.1);
            if at < chain_cores {
                chain.extend(lps.iter().map(|s| s.0));
                continue;
            }
            let rest = split != 0 && at >= cores.len() - split;
            for (k, s) in lps.iter().enumerate() {
                if rest {
                    shared.push(s.0);
                } else {
                    whole.push(s.0);
                    if k == 0 {
                        primaries.push(s.1);
                    } else if split == 0 {
                        shared.push(s.0);
                    }
                }
                siblings += usize::from(k != 0);
            }
        }
        if siblings == 0 && split == 0 {
            return None;
        }
        let slower: Vec<u32> = sets.iter().filter(|s| s.3 < high).map(|s| s.0).collect();
        let said = if split != 0 {
            format!(
                "{} fast cores split (LARP_CORES_SPLIT): {} whole for the title's frame-critical threads, {split} whole and {} processors of \
                 slower classes for every other thread",
                cores.len(),
                cores.len() - split,
                slower.len()
            )
        } else {
            format!(
                "{} fast cores ({} primaries, {siblings} siblings), {} processors of slower classes",
                cores.len(),
                primaries.len(),
                slower.len()
            )
        };
        let said = if chain.is_empty() { said } else { format!("{said}; {chain_cores} fast cores kept for the update's chain (LARP_CORES_CHAIN)") };
        shared.extend(slower);
        Some(SmtSets { whole, shared, primaries, said, split: split != 0, chain, chain_cores })
    })
}

/// `LARP_CORES=smt`, read once; false on a host without a second hardware thread on its fast cores.
pub(crate) fn smt_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var("LARP_CORES").is_ok_and(|v| v.trim() == "smt");
        let on = asked && smt_sets().is_some();
        if on
            && let Some(sets) = smt_sets().as_ref().filter(|s| !s.chain.is_empty())
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetProcessDefaultCpuSets(process: isize, ids: *const u32, count: u32) -> i32;
            }
            let all: Vec<u32> = sets.whole.iter().chain(sets.shared.iter()).copied().collect::<std::collections::BTreeSet<u32>>().into_iter().collect();
            // (`LARP_CORES_CHAIN`: a thread with no selection of its own stays off the kept cores.)
            // SAFETY: this process's pseudo handle; ids the host listed.
            let ok = unsafe { SetProcessDefaultCpuSets(GetCurrentProcess() as isize, all.as_ptr(), all.len() as u32) } != 0;
            tracing::info!(ok, kept = sets.chain.len(), "bandaid: LARP_CORES_CHAIN: the process's default processors leave the kept cores out");
        }
        if on
            && let Some(sets) = smt_sets().as_ref().filter(|s| s.split)
        {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn SetProcessDefaultCpuSets(process: isize, ids: *const u32, count: u32) -> i32;
            }
            // (`LARP_CORES_SPLIT`: a thread with no selection of its own, the driver's and the system's among them,
            // runs on the rest's processors.)
            // SAFETY: this process's pseudo handle; ids the host listed.
            let ok = unsafe { SetProcessDefaultCpuSets(GetCurrentProcess() as isize, sets.shared.as_ptr(), sets.shared.len() as u32) } != 0;
            tracing::info!(ok, "bandaid: LARP_CORES_SPLIT: the process's default processors are the rest's");
        }
        if asked {
            tracing::info!(
                on,
                host = smt_sets().as_ref().map_or("no second hardware threads on the fast cores", |s| s.said.as_str()),
                "bandaid: LARP_CORES=smt: the title's frame-critical threads prefer the fast cores whole (an ideal \
                 processor on a primary), every other thread of the title's and the layer's throughput threads the \
                 siblings and the slower classes"
            );
        }
        on
    })
}

/// Threads placed by [`smt_on`]: frame-critical, shared, refused.
static SMT_PLACED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// Thread ids made frame-critical by what they did here (a list reset, an execute).
static SMT_CRITICAL: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// `LARP_CORES_REST=free` (a test switch, off by default; with `LARP_CORES=smt`): the title's threads that are not
/// frame-critical get no processor selection of their own: Windows places them on any processor, the fast cores'
/// first hardware threads among them, where `smt` alone keeps them to the fast cores' other hardware threads and
/// the slower classes. The frame-critical threads keep their preference for the fast cores. The layer's own threads
/// are placed as before.
///
/// `LARP_CORES_REST=fast` (a test switch too): those threads prefer the whole fast class (both hardware
/// threads of every fast core) and no slower class; with `LARP_SLOW_REST=1` beside it the layer's own
/// throughput threads prefer the slower classes alone while nothing waits for them, so the slower processors
/// hold the layer's work and none of the title's. From the host's description only.
fn rest_mode() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LARP_CORES_REST").as_deref().map(str::trim) {
        Ok("free") => {
            tracing::info!("bandaid: LARP_CORES_REST=free: the title's threads that are not frame-critical are placed by Windows on any processor");
            1
        }
        Ok("fast") => {
            tracing::info!("bandaid: LARP_CORES_REST=fast: the title's threads that are not frame-critical prefer the whole fast class and no slower one");
            2
        }
        _ => 0,
    })
}

/// Places `thread` (a handle with the right to set its information) as [`smt_on`] says for a frame-critical thread
/// or another; its mask is lifted to the process's processors.
fn smt_place(thread: isize, critical: bool) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadAffinityMask(thread: isize, mask: usize) -> usize;
        fn SetThreadIdealProcessor(thread: isize, ideal: u32) -> u32;
    }
    let Some(sets) = smt_sets() else { return };
    let rest = if critical { 0 } else { rest_mode() };
    let ids = if critical || rest == 2 { &sets.whole } else { &sets.shared };
    let (mut allowed, mut system) = (0usize, 0usize);
    // (`LARP_CORES_REST=free`: a thread that is not frame-critical gets no selection of its own.)
    let free = rest == 1;
    // SAFETY: plain calls on our own process and a thread of it; ids the host listed (none: the thread's own
    // selection cleared, so the process's, every processor, holds for it).
    let ok = unsafe {
        GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) != 0
            && allowed != 0
            && SetThreadAffinityMask(thread, allowed) != 0
            && if free {
                SetThreadSelectedCpuSets(thread, std::ptr::null(), 0) != 0
            } else {
                SetThreadSelectedCpuSets(thread, ids.as_ptr(), ids.len() as u32) != 0
            }
    };
    if ok && critical {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let k = NEXT.fetch_add(1, Relaxed) as usize % sets.primaries.len();
        // SAFETY: as above; a processor of the process.
        unsafe { SetThreadIdealProcessor(thread, u32::from(sets.primaries[k])) };
    }
    SMT_PLACED[if !ok { 2 } else if critical { 0 } else { 1 }].fetch_add(1, Relaxed);
}

/// `larp_hle`'s placement: the title places `thread` on console processors; `critical`: as one of its
/// frame-critical kinds (its 0-7 pool, all fourteen). A thread that reset or executed a list here is critical
/// whatever the title places it as. Nothing without [`smt_on`].
pub fn smt_title_place(thread: isize, critical: bool) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetThreadId(thread: isize) -> u32;
    }
    if !smt_on() {
        return;
    }
    // SAFETY: a handle the title passed.
    let tid = unsafe { GetThreadId(thread) };
    if TITLE_SOUND.lock().unwrap_or_else(|e| e.into_inner()).contains(&tid) {
        // (`LARP_TITLE_AUDIO_PLACE=slow`: the thread keeps the selection it was given there.)
        return;
    }
    let critical = critical || SMT_CRITICAL.lock().unwrap_or_else(|e| e.into_inner()).contains(&tid);
    smt_place(thread, critical);
}

/// Thread ids of the title's placed by [`title_sound_place`].
static TITLE_SOUND: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// `LARP_TITLE_AUDIO_PLACE=slow` (a test switch, off by default): is it asked for and has the host at least
/// two processors of a lower efficiency class.
pub fn title_sound_slow() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var("LARP_TITLE_AUDIO_PLACE").is_ok_and(|v| v.trim() == "slow");
        let on = asked && lowest_sets().len() >= 2;
        if asked {
            tracing::info!(on, slower = lowest_sets().len(), "bandaid: LARP_TITLE_AUDIO_PLACE=slow: the title's thread that sends the sound commands prefers the lowest class");
        }
        on
    })
}

/// [`title_sound_slow`]: the calling thread of the title's, the one that sends its sound commands (told by
/// `larp_hle` after some thousand of them), prefers the host's lowest efficiency class from now on, at the level
/// the title gave it, and [`smt_title_place`] leaves it there. Everything else that thread does moves with it.
/// The thread is 15 to 17 ms of work a frame on the fast cores' second hardware threads; "for now" a stutter in
/// the sound is accepted, so nothing here guards the mixer's deadlines.
pub fn title_sound_place() {
    if !title_sound_slow() {
        return;
    }
    let ids = lowest_sets();
    // SAFETY: plain calls on the calling thread; ids the host listed.
    let (tid, ok) = unsafe { (GetCurrentThreadId(), SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) != 0) };
    TITLE_SOUND.lock().unwrap_or_else(|e| e.into_inner()).push(tid);
    tracing::info!(tid, ok, "bandaid: LARP_TITLE_AUDIO_PLACE=slow: the title's sound thread placed on the lowest class");
}

/// `LARP_RENDER_PLACE=slow` (a test switch, off by default; "lets move that specific thread that runs it to slow
/// ones"): the title's render thread, the one that runs the phase runner (told by the app's hook at its first
/// call), prefers the host's lowest efficiency class from then on, at the level the title gave it, and
/// [`smt_title_place`] leaves it there. The recording threads it hands tasks to are not moved.
/// Nothing on a host with fewer than two processors of a lower class.
pub fn title_render_place() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if DONE.replace(true) {
        return;
    }
    // (The menu's "Render threads on fast cores" knows the title's render thread from here: the title does not
    // always place it through the console processors.)
    // SAFETY: this thread's pseudo handle, turned into its id by `game_thread_seen`.
    game_thread_seen(unsafe { GetCurrentThread() }, KIND_RENDER);
    let asked = std::env::var("LARP_RENDER_PLACE").is_ok_and(|v| v.trim() == "slow");
    if !asked {
        return;
    }
    let ids = lowest_sets();
    if ids.len() < 2 {
        tracing::info!(slower = ids.len(), "bandaid: LARP_RENDER_PLACE=slow: not on this host");
        return;
    }
    // SAFETY: plain calls on the calling thread; ids the host listed.
    let (tid, ok) = unsafe { (GetCurrentThreadId(), SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) != 0) };
    TITLE_SOUND.lock().unwrap_or_else(|e| e.into_inner()).push(tid);
    tracing::info!(tid, ok, slower = ids.len(), "bandaid: LARP_RENDER_PLACE=slow: the title's render thread placed on the lowest class");
}

/// The calling title thread resets or executes command lists: frame-critical from now on ([`smt_on`]); once a
/// thread (a thread-local test after that).
pub(crate) fn smt_self_critical() {
    thread_local! {
        static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        static SEEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    if !SEEN.replace(true) && !BUILDER.get() {
        // The menu's "Render threads on fast cores": a thread that records or executes command lists is one of the
        // frame's render side, whatever the title placed it as (one of the update's stays one). The builders have
        // their own switch, "Builders on fast cores".
        // SAFETY: this thread's pseudo handle.
        game_thread_seen(unsafe { GetCurrentThread() }, KIND_RENDER);
    }
    if DONE.get() || !smt_on() {
        return;
    }
    DONE.set(true);
    match record_tier() {
        RecordTier::Critical => {}
        // Left as the title's placement made it: the siblings and the slower classes.
        RecordTier::Shared => return,
        RecordTier::Any => {
            // SAFETY: this thread's pseudo handle; no ids clears the thread's own selection, so the process's
            // (every processor) holds for it.
            if unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), std::ptr::null(), 0) } != 0 {
                SMT_PLACED[1].fetch_add(1, Relaxed);
            }
            return;
        }
    }
    SMT_CRITICAL.lock().unwrap_or_else(|e| e.into_inner()).push(unsafe { GetCurrentThreadId() });
    // SAFETY: this thread's pseudo handle.
    smt_place(unsafe { GetCurrentThread() }, true);
}

/// Where a title thread that records or executes command lists runs under [`smt_on`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordTier {
    /// With the frame-critical threads: the fast class whole, an ideal processor on a primary (as before).
    Critical,
    /// With the throughput threads: the fast cores' second hardware threads and the slower classes.
    Shared,
    /// No class of its own: any processor of the process, the scheduler's choice.
    Any,
}

/// `LARP_CORES_RECORD=shared|any` (off by default: `critical`, as before), read once. The update's chain (the
/// title's job workers, which the update thread stands waiting for about 30 ms a frame) has no slack, while the
/// render side stands several ms a frame waiting for the update: with every recording
/// thread counted frame-critical, so many threads ask for the primaries that the chain's jobs
/// wait a few ms a frame for a core held at their own level. `shared` leaves the recording threads where the
/// title's own placement put them under [`smt_on`]; `any` lifts their class limit. From the host's description
/// only; nothing without [`smt_on`].
fn record_tier() -> RecordTier {
    static TIER: OnceLock<RecordTier> = OnceLock::new();
    *TIER.get_or_init(|| {
        let tier = match std::env::var("LARP_CORES_RECORD").as_deref().map(str::trim) {
            Ok("shared") => RecordTier::Shared,
            Ok("any") => RecordTier::Any,
            Ok("critical") => RecordTier::Critical,
            // (`LARP_CORES_SPLIT`: the recording threads belong to the rest unless told otherwise.)
            _ if split_rest().is_some() => RecordTier::Shared,
            _ => RecordTier::Critical,
        };
        if tier != RecordTier::Critical {
            tracing::info!(
                "bandaid: LARP_CORES_RECORD: the title's threads that record or execute lists are not frame-critical: {}",
                if tier == RecordTier::Shared { "the siblings and the slower classes, as the title's placement left them" } else { "any processor" }
            );
        }
        tier
    })
}

/// The sets a throughput thread prefers ([`prefer_slow`]): the siblings and slower classes with [`smt_on`], else the
/// lowest class.
fn throughput_sets() -> &'static Vec<u32> {
    // `LARP_SLOW_REST=1`, off by default: the layer's throughput threads prefer the slower classes alone, not the
    // fast cores' second hardware threads too. Why: a game thread has a fast
    // core to itself only part of the time it runs, the slower processors are often idle, and much of our own
    // threads' work runs on a fast core beside a game thread. From the host's description only: nothing on a host
    // of one class, or with fewer than two processors of the slower classes.
    static SLOW_REST: OnceLock<bool> = OnceLock::new();
    if *SLOW_REST.get_or_init(|| {
        let asked = std::env::var("LARP_SLOW_REST").is_ok_and(|v| v.trim() == "1");
        let on = asked && lowest_sets().len() >= 2;
        if asked {
            tracing::info!(
                on,
                slower = lowest_sets().len(),
                "bandaid: LARP_SLOW_REST=1: the layer's throughput threads prefer the slower classes alone"
            );
        }
        on
    }) {
        return lowest_sets();
    }
    if smt_on()
        && let Some(sets) = smt_sets()
    {
        return &sets.shared;
    }
    lowest_sets()
}

/// The line's part for [`smt_on`].
fn smt_said() -> String {
    let demand = if demand_on() {
        let v: Vec<u64> = DEMAND_RAISED.iter().map(|c| c.swap(0, Relaxed)).collect();
        format!("; LARP_PLACE=demand workers raised since the last line: translators {}, storage {}, audio {}", v[0], v[1], v[2])
    } else {
        String::new()
    };
    if !smt_on() {
        return demand;
    }
    let v: Vec<u64> = SMT_PLACED.iter().map(|c| c.load(Relaxed)).collect();
    format!("; LARP_CORES=smt placements so far: frame-critical {}, shared {}, refused {}{demand}", v[0], v[1], v[2])
}

// ---------------------------------------------------------------- bandaid: LARP_XLATE_PLACE=slow-first
//
// In heavy scenes, while the title's workers fill the fast processors, the slow ones can stand idle about
// half the time. `LARP_XLATE_PLACE=slow-first` (off by default): work nobody waits for prefers the host's lowest
// efficiency class (CPU sets, a preference the scheduler keeps where it can): the translating threads while no
// execute waits for a translation (when one does, they prefer the highest class until every such wait has ended,
// with the raise of [`boost`]), and the layer's frame threads off the chain (feed-send, land, batch, textures; they
// are not bound then, as with `LARP_CORES=spill`) and the XMA decoder. From the host's description only; nothing on a
// host of one class.

/// `LARP_XLATE_PLACE=slow-first` as it stands: read once at the start, switched while the game runs by the F10
/// menu ([`set_slow_first`]); false on a host of one class.
pub(crate) fn slow_first() -> bool {
    match SLOW_FIRST.load(Relaxed) {
        2 => true,
        1 => false,
        _ => {
            let on = slow_first_at_start();
            let _ = SLOW_FIRST.compare_exchange(0, 1 + u8::from(on), Relaxed, Relaxed);
            SLOW_FIRST.load(Relaxed) == 2
        }
    }
}

/// Whether the menu's placement (`LARP_XLATE_PLACE=slow-first`) is on now.
pub fn slow_first_now() -> bool {
    slow_first()
}

/// [`slow_first`]: 0 not read yet, 1 off, 2 on.
static SLOW_FIRST: AtomicU8 = AtomicU8::new(0);

/// Whether the host has two classes of processor to place by (the slow class without the low-power E cores).
pub fn slow_first_available() -> bool {
    !lowest_sets().is_empty() && !highest_sets().is_empty()
}

/// The threads [`slow_first`] places, kept so that a switch while the game runs reaches those already running:
/// the layer's frame threads off the chain, its storage threads and the XMA decoder (a handle each that may set its
/// information), and the translating threads apart (they move to the fast class while an execute waits, [`boost`]).
static SLOW_THREADS: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());
static XLATE_THREADS: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());

/// A handle of the calling thread another may place it by (THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION), or 0.
fn own_handle() -> isize {
    // SAFETY: plain calls.
    unsafe { OpenThread(0x0060, 0, GetCurrentThreadId()) }
}

/// The calling thread is one [`slow_first`] places: kept for a later switch (on a host of two classes).
pub(crate) fn keep_slow_thread() {
    if !slow_first_available() {
        return;
    }
    let h = own_handle();
    if h != 0 {
        SLOW_THREADS.lock().unwrap_or_else(|e| e.into_inner()).push(h);
    }
}

/// The F10 menu's placement switch: `LARP_XLATE_PLACE=slow-first` on or off while the game runs. The threads it
/// places that are running now move at once (CPU sets only, a preference the scheduler keeps where it can): on, to
/// the throughput sets; off, their selection cleared (where Windows puts them). False where the host has one class.
pub fn set_slow_first(on: bool) -> bool {
    if !slow_first_available() {
        return false;
    }
    let _ = slow_first();
    let was = SLOW_FIRST.swap(1 + u8::from(on), Relaxed) == 2;
    if was == on {
        return true;
    }
    let ids: &[u32] = if on { throughput_sets() } else { &[] };
    let place = |h: isize| {
        // SAFETY: handles opened with the right to set the thread's information; ids the host listed (none: the
        // selection cleared).
        unsafe { SetThreadSelectedCpuSets(h, if ids.is_empty() { std::ptr::null() } else { ids.as_ptr() }, ids.len() as u32) };
    };
    let threads = SLOW_THREADS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    threads.iter().copied().for_each(place);
    // The translators: (the Threads page's Builders, Slow or Fast, keeps them there either way.)
    let mut moved = 0;
    if !builders_placed() {
        let xlate = XLATE_THREADS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut b = BOOST.lock().unwrap_or_else(|e| e.into_inner());
        if on {
            // [`boost`] moves them to the fast class while an execute waits, and back.
            for &h in &xlate {
                if !b.1.contains(&h) {
                    b.1.push(h);
                }
            }
            BOOSTING.store(true, Relaxed);
        } else {
            BOOSTING.store(XLATE_PRIO.load(Relaxed) != 0 || chain_mode() != 0, Relaxed);
        }
        // (While a wait has them raised, the end of the wait puts them on the throughput sets.)
        if !on || b.0 == 0 {
            xlate.iter().copied().for_each(place);
        }
        moved = xlate.len();
    }
    tracing::info!(
        on,
        threads = threads.len(),
        translators = moved,
        "bandaid: placement switched from the menu: translators and the layer's throughput threads {}",
        if on { "prefer the slow class while nothing waits for them (LARP_XLATE_PLACE=slow-first)" } else { "are placed by Windows" }
    );
    true
}

/// `LARP_XLATE_PLACE=slow-first` (or `LARP_PLACE=demand`) at the start.
fn slow_first_at_start() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // `LARP_PLACE=demand` keeps every worker pool on the slow side by default too, [`demand_on`].
        let asked = std::env::var("LARP_XLATE_PLACE").is_ok_and(|v| v.trim() == "slow-first") || demand_asked();
        let on = asked && !lowest_sets().is_empty() && !highest_sets().is_empty();
        if asked {
            tracing::info!(
                on,
                slow = lowest_sets().len(),
                fast = highest_sets().len(),
                "bandaid: translators and the layer's throughput threads prefer the slow class while nothing waits for them (LARP_XLATE_PLACE=slow-first)"
            );
        }
        on
    })
}

/// `LARP_PLACE=demand` asked (read once).
fn demand_asked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_PLACE").is_ok_and(|v| v.trim() == "demand"))
}

/// `LARP_PLACE=demand` (off by default): one placement for the layer's worker pools (translators, storage workers,
/// the audio decoder ahead): each lives on the slow side (the slow class, and the fast cores' siblings with
/// `LARP_CORES=smt`) at its own priority; the moment a critical thread waits for a work item one of them holds (an
/// execute for a list a translator runs, a title thread at a storage status entry, an audio dequeue), that worker
/// alone is raised to the title's level and the fast class ([`waited_thread`]) until the item is done; an item no
/// worker has begun is done by the waiting thread itself.
/// Nothing on a host of one class without second hardware threads.
pub fn demand_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = demand_asked() && (!lowest_sets().is_empty() || smt_sets().is_some());
        if demand_asked() {
            tracing::info!(
                on,
                "bandaid: LARP_PLACE=demand: worker pools on the slow side, the one worker a critical thread waits for                  raised to the title's level and the fast class until its item is done; an item nobody began done by                  the waiter"
            );
        }
        on
    })
}

/// Workers raised by [`demand_on`] (counted at [`waited_thread`]'s raise), by pool: translators, storage, audio.
pub static DEMAND_RAISED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The calling thread (throughput work nobody waits for) prefers the lowest class ([`slow_first`]), and with
/// `LARP_ECOQOS=1` asks Windows for the efficiency quality of service ([`eco_qos`]).
pub(crate) fn prefer_slow() {
    keep_slow_thread();
    if !slow_first() {
        return;
    }
    let ids = throughput_sets();
    // SAFETY: this thread's pseudo handle and ids the host listed.
    unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
    eco_qos();
}

/// A storage thread of `larp_hle` (inflating, detiling) starts: with `LARP_XLATE_PLACE=slow-first` it prefers the
/// lowest efficiency class as the layer's other throughput threads do ([`prefer_slow`]). Nothing otherwise.
pub fn throughput_thread() {
    // `LARP_STORAGE_PLACE=fast`, off by default: the storage threads are left where the scheduler
    // puts them (in the slowest frames the title waits for a storage request whose worker stands
    // ready with no processor, about 6 ms a frame more than in typical frames).
    static FAST: OnceLock<bool> = OnceLock::new();
    if *FAST.get_or_init(|| {
        let on = std::env::var("LARP_STORAGE_PLACE").is_ok_and(|v| v.trim() == "fast");
        if on {
            tracing::info!("bandaid: storage threads not placed on the slow side (LARP_STORAGE_PLACE=fast)");
        }
        on
    }) {
        return;
    }
    prefer_slow();
}

/// `LARP_AUDIO_PLACE=slow` (off by default): the calling audio helper thread of the layer keeps its level (the
/// multimedia scheduler's, `LARP_AUDIO_HELPER=fast`) and prefers the host's lowest efficiency class. At that level
/// it is run at once wherever it is, so the slower class costs it speed only, and it no longer takes a fast
/// processor from the title's job workers, which run below it (the audio helpers take some ms of processor a
/// frame). From the host's description only: nothing on a host of one class or with fewer than two
/// processors of the lowest class. Whether the sound holds is read from the mixer's wait counts, not assumed.
pub fn audio_helper_place() {
    let asked = audio_slow_now();
    if lowest_sets().len() < 2 {
        return;
    }
    // Kept for a later switch in the in-game menu ([`set_audio_slow`]).
    let h = own_handle();
    if h != 0 {
        AUDIO_THREADS.lock().unwrap_or_else(|e| e.into_inner()).push(h);
    }
    if asked {
        let ids = lowest_sets();
        // SAFETY: this thread's pseudo handle; ids the host listed.
        unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
    }
}

/// `LARP_AUDIO_PLACE=slow` now: 0 unread, 1 off, 2 on (the in-game menu switches it, [`set_audio_slow`]).
static AUDIO_SLOW: AtomicU8 = AtomicU8::new(0);
/// The layer's audio helper threads so far (handles that may set their information), for a later switch.
static AUDIO_THREADS: std::sync::Mutex<Vec<isize>> = std::sync::Mutex::new(Vec::new());

/// Whether the layer's audio helpers prefer the slow cores now (only on a host of two classes).
pub fn audio_slow_now() -> bool {
    match AUDIO_SLOW.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let asked = std::env::var("LARP_AUDIO_PLACE").is_ok_and(|v| v.trim() == "slow");
            if asked {
                tracing::info!(on = lowest_sets().len() >= 2, slower = lowest_sets().len(), "bandaid: LARP_AUDIO_PLACE=slow: the layer's audio helpers prefer the lowest class");
            }
            let _ = AUDIO_SLOW.compare_exchange(0, if asked { 2 } else { 1 }, Relaxed, Relaxed);
            AUDIO_SLOW.load(Relaxed) == 2
        }
    }
}

/// The layer's audio helpers to the slow cores (`on`) or wherever Windows puts them, every one running now and
/// those made later. Whether the switch took (false on a host of one class: nothing to place).
pub fn set_audio_slow(on: bool) -> bool {
    let _ = audio_slow_now();
    AUDIO_SLOW.store(if on { 2 } else { 1 }, Relaxed);
    if lowest_sets().len() < 2 {
        return false;
    }
    let ids = lowest_sets();
    let handles = AUDIO_THREADS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    for h in handles {
        // SAFETY: handles opened with the right to set the thread's information; a thread that ended refuses.
        unsafe {
            if on {
                SetThreadSelectedCpuSets(h, ids.as_ptr(), ids.len() as u32);
            } else {
                SetThreadSelectedCpuSets(h, std::ptr::null(), 0);
            }
        }
    }
    tracing::info!(on, "bandaid: audio helpers on the slow cores switched in the in-game menu");
    true
}

/// `LARP_STORAGE_HELP=1`, `LARP_APU_AHEAD=1`: a throughput thread of the layer's the title now waits for (`up`)
/// runs as chain work: at the title's top worker level and preferring the fast class, as the translators do for an
/// execute's wait ([`boost`]); then back (`up` false): normal priority and, with `slow_side`, the throughput sets
/// ([`prefer_slow`]), else no preference. `thread`: a handle with the right to set its information.
pub fn waited_thread(thread: isize, up: bool, slow_side: bool) {
    let empty: Vec<u32> = Vec::new();
    let (ids, prio) = if up {
        (raised_sets(), chain_prio().max(0))
    } else if slow_side && slow_first() {
        (throughput_sets(), 0)
    } else {
        (&empty, 0)
    };
    // SAFETY: the caller's handle; ids the host listed (none: the thread's selection cleared).
    unsafe {
        SetThreadPriority(thread, prio);
        SetThreadSelectedCpuSets(thread, if ids.is_empty() { std::ptr::null() } else { ids.as_ptr() }, ids.len() as u32);
    }
}

/// `LARP_ECOQOS=1` (off by default; with `LARP_XLATE_PLACE=slow-first`): the calling throughput thread asks for
/// Windows' efficiency quality of service (`SetThreadInformation` ThreadPowerThrottling, execution speed throttled),
/// which Intel's guidance for hybrid processors names beside CPU sets for such work. Counted in the placement line's
/// refusals if refused.
fn eco_qos() {
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| {
        let on = std::env::var("LARP_ECOQOS").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("bandaid: throughput threads ask for the efficiency quality of service (LARP_ECOQOS=1)");
        }
        on
    }) {
        return;
    }
    #[repr(C)]
    struct PowerThrottling {
        version: u32,
        control: u32,
        state: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadInformation(thread: isize, class: i32, info: *const std::ffi::c_void, size: u32) -> i32;
    }
    // THREAD_POWER_THROTTLING_CURRENT_VERSION 1, THREAD_POWER_THROTTLING_EXECUTION_SPEED 1; ThreadPowerThrottling 3.
    let p = PowerThrottling { version: 1, control: 1, state: 1 };
    // SAFETY: this thread's pseudo handle and a structure of the documented layout.
    let ok = unsafe { SetThreadInformation(GetCurrentThread(), 3, std::ptr::from_ref(&p).cast(), size_of::<PowerThrottling>() as u32) } != 0;
    PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
}

/// Threads given way: those placed, those refused.
static YIELDED: [AtomicU32; 2] = [const { AtomicU32::new(0) }; 2];

/// The calling thread does work off the card's path: below-normal priority, the lowest efficiency class preferred
/// (`LARP_YIELD=1`; nothing without it).
pub fn background_thread() {
    if !yield_on() {
        // `LARP_XLATE_PLACE=slow-first`: the XMA decoder prefers the slow class.
        prefer_slow();
        return;
    }
    // SAFETY: this thread's pseudo handle, a documented priority, ids the host listed.
    let ok = unsafe { SetThreadPriority(GetCurrentThread(), -1) } != 0 && {
        let ids = lowest_sets();
        ids.is_empty() || unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } != 0
    };
    YIELDED[usize::from(!ok)].fetch_add(1, Relaxed);
}

/// [`background_thread`] whether or not `LARP_YIELD` is on (for `LARP_YIELD_PIPES`).
pub(crate) fn background_thread_anyway() {
    // SAFETY: this thread's pseudo handle, a documented priority, ids the host listed.
    let ok = unsafe { SetThreadPriority(GetCurrentThread(), -1) } != 0 && {
        let ids = lowest_sets();
        ids.is_empty() || unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } != 0
    };
    YIELDED[usize::from(!ok)].fetch_add(1, Relaxed);
}

/// `f`, work inside a title call that the title's frame does not wait for, at below-normal priority on this thread
/// (`LARP_YIELD=1`), the thread's priority put back after.
pub fn background_section<R>(f: impl FnOnce() -> R) -> R {
    if !yield_on() {
        return f();
    }
    // SAFETY: this thread's pseudo handle and documented priorities.
    let was = unsafe { GetThreadPriority(GetCurrentThread()) };
    let lowered = was > -1 && was != 0x7fff_ffff && unsafe { SetThreadPriority(GetCurrentThread(), -1) } != 0;
    let r = f();
    if lowered {
        // SAFETY: as above.
        unsafe { SetThreadPriority(GetCurrentThread(), was) };
    }
    r
}

/// What `LARP_PLACE` / `LARP_PLACE_PRIO` ask for, read once: (the CPU set ids of the highest class, or none; the
/// priority, 0 none).
fn place_plan() -> &'static (Vec<u32>, i32) {
    static PLAN: OnceLock<(Vec<u32>, i32)> = OnceLock::new();
    PLAN.get_or_init(|| {
        // `fast`: larp's few threads on the card's path and the title's submitting thread; `all`: the translating
        // threads too (eight translators on the performance class crowded the title's threads,
        // which are bound there, and the feed's and heap pass's threads with them).
        let place = std::env::var("LARP_PLACE").map(|v| v.trim().to_owned()).unwrap_or_default();
        let fast = place == "fast" || place == "all";
        TRANSLATORS_TOO.store(place == "all", Relaxed);
        let prio = match std::env::var("LARP_PLACE_PRIO").as_deref().map(str::trim) {
            Ok("above") => 1,
            Ok("highest") => 2,
            Ok("" | "0" | "normal") | Err(_) => 0,
            Ok(other) => {
                tracing::warn!("LARP_PLACE_PRIO={other}: not known (above, highest); no priority asked");
                0
            }
        };
        let mut ids = Vec::new();
        let mut said = String::from("not asked");
        if fast {
            let mut len = 0u32;
            // SAFETY: the first call asks the length; the second fills a buffer of that length (8-byte words).
            unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, 0, 0) };
            let mut words = vec![0u64; (len as usize).div_ceil(8)];
            let ok = len != 0 && unsafe { GetSystemCpuSetInformation(words.as_mut_ptr().cast(), len, &mut len, 0, 0) } != 0;
            let (mut allowed, mut system) = (0usize, 0usize);
            // SAFETY: this process's pseudo handle and places for the answers.
            let masked = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } != 0;
            if !ok {
                said = "the host does not describe its CPU sets: nothing changed".into();
            } else {
                let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
                // Each entry: size u32, type u32 (0: a CPU set), id u32, group u16, logical processor u8, core u8,
                // last-level cache u8, NUMA node u8, efficiency class u8, flags u8, ...
                let mut sets: Vec<(u32, u8, u8)> = Vec::new(); // (id, processor, class) of group 0
                let mut at = 0usize;
                while at + 20 <= bytes.len() {
                    let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default()) as usize;
                    if size < 20 || at + size > bytes.len() {
                        break;
                    }
                    let kind = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap_or_default());
                    let group = u16::from_le_bytes(bytes[at + 12..at + 14].try_into().unwrap_or_default());
                    if kind == 0 && group == 0 {
                        let id = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap_or_default());
                        sets.push((id, bytes[at + 14], bytes[at + 18]));
                    }
                    at += size;
                }
                let inside = |p: u8| !masked || p >= 64 || (allowed >> p) & 1 == 1;
                let sets: Vec<(u32, u8, u8)> = sets.into_iter().filter(|s| inside(s.1)).collect();
                let top = sets.iter().map(|s| s.2).max();
                let classes = { let mut c: Vec<u8> = sets.iter().map(|s| s.2).collect(); c.sort_unstable(); c.dedup(); c.len() };
                match top {
                    Some(top) if classes >= 2 => {
                        ids = sets.iter().filter(|s| s.2 == top).map(|s| s.0).collect();
                        let procs: Vec<String> = sets.iter().filter(|s| s.2 == top).map(|s| s.1.to_string()).collect();
                        said = format!(
                            "the {} processors of efficiency class {top} of {} ({}) preferred (of {} classes)",
                            ids.len(),
                            sets.len(),
                            procs.join(" "),
                            classes
                        );
                    }
                    _ => said = format!("{} CPU sets of one efficiency class: nothing changed", sets.len()),
                }
            }
        }
        tracing::info!(
            "bandaid placement (LARP_PLACE={}, LARP_PLACE_PRIO={}): {said}",
            if !fast { "off" } else if place == "all" { "all (translating threads too)" } else { "fast (not the translating threads)" },
            match prio { 1 => "above", 2 => "highest", _ => "off" },
        );
        (ids, prio)
    })
}

/// Per kind of result: threads whose preference was taken, refused; priorities taken, refused.
static PLACED: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
/// `LARP_PLACE=all`.
static TRANSLATORS_TOO: AtomicBool = AtomicBool::new(false);

/// A translating thread: placed as [`critical`] only with `LARP_PLACE=all`. With `LARP_XLATE_PRIO=below|lowest`
/// (off by default; for when the title's recording threads and job pools stand ready with no processor much
/// of their runnable time) it runs at THREAD_PRIORITY_BELOW_NORMAL (-1) or THREAD_PRIORITY_LOWEST (-2): the title's
/// threads are given a processor first, the translations take what is left (the efficient cores' idle time among it).
pub(crate) fn translator() {
    BUILDER.set(true);
    let _ = place_plan();
    if TRANSLATORS_TOO.load(Relaxed) {
        critical();
    }
    static PRIO: OnceLock<i32> = OnceLock::new();
    let prio = *PRIO.get_or_init(|| {
        let p = match std::env::var("LARP_XLATE_PRIO").as_deref().map(str::trim) {
            Ok("below") => -1,
            Ok("lowest") => -2,
            _ => 0,
        };
        if p != 0 {
            tracing::info!("deferred lists: translating threads at priority {p} (LARP_XLATE_PRIO)");
        }
        p
    });
    let builders = place_of(PLACE_BUILDERS);
    if builders == PLACE_SLOW || builders == PLACE_SHARED || builders == PLACE_OFF && !slow_first() && place_of(PLACE_REST) != PLACE_OFF {
        // The Threads page's Builders from the start: Slow or Shared; Off while Everything else is placed: both
        // classes (as `place_builders` gives them when switched).
        if let Some(ids) = place_sets(builders, true) {
            // SAFETY: this thread's pseudo handle and ids the host listed.
            unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
        }
    } else if xlate_fast() {
        // `LARP_XLATE_CLASS=fast`: the fast class, normal priority, always.
        let ids = highest_sets();
        if !ids.is_empty() {
            // SAFETY: this thread's pseudo handle and ids the host listed.
            unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
        }
    } else if slow_first() {
        // (CPU sets only: no efficiency QoS on a thread that moves to the fast class when waited for.)
        let ids = throughput_sets();
        // SAFETY: this thread's pseudo handle and ids the host listed.
        unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) };
    }
    // Kept for the menu's placement switch, [`set_slow_first`].
    let xlate_handle = if slow_first_available() { own_handle() } else { 0 };
    if xlate_handle != 0 {
        XLATE_THREADS.lock().unwrap_or_else(|e| e.into_inner()).push(xlate_handle);
    }
    if prio != 0 || chain_mode() != 0 || slow_first() {
        if prio != 0 {
            // SAFETY: this thread's pseudo handle and a documented priority.
            let ok = unsafe { SetThreadPriority(GetCurrentThread(), prio) } != 0;
            PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
        }
        // A handle another thread may raise it with ([`boost`]): THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION.
        // (The one kept for the menu's switch where there is one.)
        let handle = if xlate_handle != 0 { xlate_handle } else { own_handle() };
        if handle != 0 {
            BOOST.lock().unwrap_or_else(|e| e.into_inner()).1.push(handle);
        }
        XLATE_PRIO.store(prio, Relaxed);
        BOOSTING.store(true, Relaxed);
    }
}

/// `LARP_XLATE_CLASS=fast` (off by default): the translating threads prefer the fast class at all times
/// (the frame waits for their lists; in spike frames they are among the largest items ready with no
/// processor), whatever `LARP_XLATE_PLACE` or `LARP_PLACE=demand` do with the other pools.
pub(crate) fn xlate_fast() -> bool {
    if XLATE_FAST.load(Relaxed) == 0 {
        // (The Threads page's Builders, which reads `LARP_XLATE_CLASS=fast` too.)
        let on = place_of(PLACE_BUILDERS) == PLACE_FAST;
        if XLATE_FAST.compare_exchange(0, 1 + u8::from(on), Relaxed, Relaxed).is_ok() && on {
            tracing::info!("deferred lists: translating threads on the fast class at all times (LARP_XLATE_CLASS=fast or LARP_PLACE_BUILDERS=fast)");
        }
    }
    XLATE_FAST.load(Relaxed) == 2
}

/// The builders keep their place while an execute waits: the Threads page put them on the slow or the fast class.
fn builders_placed() -> bool {
    place_of(PLACE_BUILDERS) != PLACE_OFF
}

/// [`xlate_fast`]: 0 not read yet, 1 off, 2 on (the F10 menu's Threads page switches it).
static XLATE_FAST: AtomicU8 = AtomicU8::new(0);

thread_local! {
    /// The calling thread is one of the translating threads (the builders), [`translator`].
    static BUILDER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `LARP_XLATE_LEVEL=title|above`, off by default: the translating threads run at the title's top worker level (the
/// level `LARP_CHAIN_PRIO=title` finds from the title's own threads and raises them to during an execute's wait) at
/// all times, never lowered; `above` one step over it (capped at THREAD_PRIORITY_HIGHEST). In heavy scenes the
/// translators can be off their cores half their working time, mostly preempted by the title's job pools. At their
/// level they share the processor round robin instead. 0 off, 1 title, 2 above.
pub(crate) fn xlate_level_mode() -> u8 {
    match XLATE_LEVEL.load(Relaxed) {
        0 => {
            let m = match std::env::var("LARP_XLATE_LEVEL").as_deref().map(str::trim) {
                Ok("title") => 1,
                Ok("above") => 2,
                _ => 0,
            };
            if m != 0 {
                tracing::info!("deferred lists: translating threads at the title's top worker level{} at all times (LARP_XLATE_LEVEL)", if m == 2 { " + 1" } else { "" });
            }
            let _ = XLATE_LEVEL.compare_exchange(0, m + 1, Relaxed, Relaxed);
            XLATE_LEVEL.load(Relaxed) - 1
        }
        v => v - 1,
    }
}

/// [`xlate_level_mode`] + 1 (0 unread); the in-game menu switches it ([`set_builder_level`]).
static XLATE_LEVEL: AtomicU8 = AtomicU8::new(0);

/// The builders' level from their next job on: the title's top worker level (`title`) or their own (`LARP_XLATE_PRIO`,
/// normal by default).
pub fn set_builder_level(title: bool) {
    let _ = xlate_level_mode();
    XLATE_LEVEL.store(if title { 2 } else { 1 }, Relaxed);
    tracing::info!(title, "deferred lists: builders' level switched in the in-game menu");
}

/// Whether the builders run at the title's level now.
pub fn builder_level_now() -> bool {
    xlate_level_mode() != 0
}

thread_local!(static XLATE_SET: std::cell::Cell<i32> = const { std::cell::Cell::new(i32::MIN) });

/// [`xlate_level_mode`]: the calling translating thread put at the level now (set only when the level found
/// changed). Called before each job.
pub(crate) fn xlate_level_now() {
    let mode = xlate_level_mode();
    if mode == 0 {
        // Switched off in the menu after this thread was raised: back to its own level.
        if XLATE_SET.get() != i32::MIN {
            XLATE_SET.set(i32::MIN);
            // SAFETY: this thread's pseudo handle and a documented relative priority.
            unsafe { SetThreadPriority(GetCurrentThread(), XLATE_PRIO.load(Relaxed)) };
        }
        return;
    }
    let level = title_level_cached();
    if level == i32::MIN {
        return;
    }
    let want = (level.max(0) + i32::from(mode == 2)).min(2);
    if XLATE_SET.get() != want {
        XLATE_SET.set(want);
        // SAFETY: this thread's pseudo handle and a documented relative priority.
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), want) } != 0;
        PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
        tracing::info!(level = want, "deferred lists: a translating thread at the title's level (LARP_XLATE_LEVEL)");
    }
}

/// Translators' handles are kept for [`boost`] (`LARP_XLATE_PRIO` or `LARP_CHAIN_PRIO`).
static BOOSTING: AtomicBool = AtomicBool::new(false);

/// `LARP_XLATE_PRIO`'s priority (0: off); the waits that raised the translators now, and their handles.
static XLATE_PRIO: AtomicI32 = AtomicI32::new(0);
static BOOST: std::sync::Mutex<(u32, Vec<isize>)> = std::sync::Mutex::new((0, Vec::new()));
static BOOSTS: AtomicU64 = AtomicU64::new(0);

/// A title thread waits for a list a translating thread is translating (`crate::defer::settle` at an execute): with
/// `LARP_XLATE_PRIO` the translating threads run at normal priority until every such wait has ended (`up` false).
pub(crate) fn boost(up: bool) {
    // (`LARP_PLACE=demand`: only the translator a wait needs is raised, `crate::defer`.)
    if !BOOSTING.load(Relaxed) || demand_on() {
        return;
    }
    // `LARP_XLATE_STAY=1`, off by default: the translating threads keep their level and their place while an
    // execute waits for one of their lists. Why: where the processors bound the frame the render side ends about
    // 8 ms before the update does, and the translators' work on the fast cores is taken from the update's job
    // workers; a late list costs nothing while the update is the longer of the two.
    static STAY: OnceLock<bool> = OnceLock::new();
    if *STAY.get_or_init(|| {
        let on = std::env::var("LARP_XLATE_STAY").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("deferred lists: translating threads keep level and place while an execute waits (LARP_XLATE_STAY=1)");
        }
        on
    }) {
        return;
    }
    let prio = XLATE_PRIO.load(Relaxed);
    let high = boost_level();
    let moving = slow_first() && !builders_placed();
    if prio == high && !moving {
        return;
    }
    // (`LARP_XLATE_LEVEL`: the translators stay at their level; a boost would lower them after.)
    if xlate_level_mode() != 0 && !moving {
        return;
    }
    let mut b = BOOST.lock().unwrap_or_else(|e| e.into_inner());
    let set = if up {
        b.0 += 1;
        (b.0 == 1).then_some(high)
    } else {
        b.0 = b.0.saturating_sub(1);
        (b.0 == 0).then_some(prio)
    };
    if let Some(p) = set {
        if p == high {
            BOOSTS.fetch_add(1, Relaxed);
        }
        let ids = if p == high { raised_sets() } else { throughput_sets() };
        for &h in &b.1 {
            // SAFETY: handles opened with the right to set the priority (which grants the CPU sets' too); ids the
            // host listed.
            unsafe {
                if prio != high {
                    SetThreadPriority(h, p);
                }
                if moving {
                    SetThreadSelectedCpuSets(h, ids.as_ptr(), ids.len() as u32);
                }
            }
        }
    }
}

/// The calling thread, one of larp's on the card's path (or the title's submitting thread), placed as
/// `LARP_PLACE` / `LARP_PLACE_PRIO` say. Nothing without them.
pub(crate) fn critical() {
    let (ids, prio) = place_plan();
    if !ids.is_empty() {
        // SAFETY: this thread's pseudo handle and ids the host listed.
        let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), ids.as_ptr(), ids.len() as u32) } != 0;
        PLACED[usize::from(!ok)].fetch_add(1, Relaxed);
    }
    if *prio != 0 {
        // SAFETY: this thread's pseudo handle and a documented priority.
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), *prio) } != 0;
        PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
    }
}

/// `LARP_REC_PRIO=above`, off by default: a thread of the title's that resets a list (a recording thread) runs
/// at THREAD_PRIORITY_ABOVE_NORMAL, once set at its first reset: the recording span is the frame's loop, and
/// its threads can wait for a processor a large part of their runnable time.
#[inline]
pub(crate) fn recording_once() {
    thread_local!(static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if DONE.with(|d| d.replace(true)) {
        return;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    if *ON.get_or_init(|| {
        let on = std::env::var("LARP_REC_PRIO").is_ok_and(|v| v.trim() == "above");
        if on {
            tracing::info!("the title's recording threads at above-normal priority (LARP_REC_PRIO=above)");
        }
        on
    }) {
        // SAFETY: this thread's pseudo handle and a documented priority.
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), 1) } != 0;
        PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
    }
}

/// [`critical`] once for each thread that executes (the title's submitting thread).
#[inline]
pub(crate) fn critical_once() {
    thread_local!(static DONE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) });
    if !DONE.with(|d| d.replace(true)) {
        critical();
        no_boost_once();
    }
}

// ---------------------------------------------------------------- bandaid: LARP_NO_BOOST, LARP_CHAIN_PRIO
//
// In a traced heavy scene the game thread that makes larp's pieces (the title's streaming and resource
// thread, normal priority 8) lost its core while runnable 15-25 ms a frame, most often to a title worker of pool A
// at priority 10 freshly woken; larp-heap-ahead (8) likewise. `LARP_NO_BOOST=1` (off by default): the system's
// dynamic boosts of a woken thread are turned off for the whole process (`SetProcessPriorityBoost`), so a woken
// thread runs at its own priority. `LARP_CHAIN_PRIO=above|highest` (off by default): the threads that make larp's
// pieces (at their first making, `crate::pieces`) and larp-heap-ahead run at THREAD_PRIORITY_ABOVE_NORMAL (1) or
// THREAD_PRIORITY_HIGHEST (2), never lowered (a thread already at that or more is left as it is). By role, not by
// processor. Counted in the placement line.

fn no_boost_once() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        if !std::env::var("LARP_NO_BOOST").is_ok_and(|v| v.trim() == "1") {
            return;
        }
        // (Not over a choice made in the menu before.)
        if WAKE_ASKED.compare_exchange(0, 1, Relaxed, Relaxed).is_err() {
            return;
        }
        // SAFETY: this process's pseudo handle.
        let ok = unsafe { SetProcessPriorityBoost(GetCurrentProcess() as isize, 1) } != 0;
        tracing::info!(ok, "bandaid: the system's dynamic priority boosts are off for the process (LARP_NO_BOOST=1)");
    });
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetProcessPriorityBoost(process: isize, disable: i32) -> i32;
    fn GetProcessPriorityBoost(process: isize, disabled: *mut i32) -> i32;
}

/// The wake-up boost as last chosen by the layer: 0 not chosen, 1 off, 2 on. The title's own
/// `SetProcessPriorityBoost` (`larp_hle`'s placement) follows a choice made here.
static WAKE_ASKED: AtomicU8 = AtomicU8::new(0);

/// What the layer chose for the wake-up boost: `Some(on)`, or `None` if it chose nothing.
pub fn wake_boost_asked() -> Option<bool> {
    match WAKE_ASKED.load(Relaxed) {
        1 => Some(false),
        2 => Some(true),
        _ => None,
    }
}

/// Whether Windows boosts the process's threads when they wake (`None`: it did not say).
pub fn wake_boost_now() -> Option<bool> {
    let mut disabled = 0i32;
    // SAFETY: this process's pseudo handle and a place for the answer.
    (unsafe { GetProcessPriorityBoost(GetCurrentProcess() as isize, &mut disabled) } != 0).then_some(disabled == 0)
}

/// The wake-up boost on or off for every thread of the process, from the in-game menu. Whether Windows took it.
pub fn set_wake_boost(on: bool) -> bool {
    WAKE_ASKED.store(if on { 2 } else { 1 }, Relaxed);
    // SAFETY: this process's pseudo handle.
    let ok = unsafe { SetProcessPriorityBoost(GetCurrentProcess() as isize, i32::from(!on)) } != 0;
    tracing::info!(on, ok, "bandaid: the wake-up boost switched in the in-game menu");
    ok
}

/// `LARP_CORES=spill` (off by default; `fast` otherwise, `larp_hle`'s placement): the threads the title itself runs
/// under normal priority, and the layer's frame threads that are not the chain's (all but larp-heap-ahead and
/// larp-relay), are not bound to the better cores and may run on every processor of the process; the title's other
/// threads stay as `fast` binds them. A thread the title runs low is unbound when the threads' priorities are looked
/// at ([`title_level`], at most every two seconds) and, made a chain thread ([`chain_thread`]), at its raise.
/// Nothing on a host of one efficiency class.
pub(crate) fn spill_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        // `smt` includes `spill`.
        let asked = std::env::var("LARP_CORES").is_ok_and(|v| matches!(v.trim(), "spill" | "smt"));
        let on = asked && !lowest_sets().is_empty();
        if asked {
            tracing::info!(
                on,
                "bandaid: LARP_CORES=spill: the title's threads under normal priority and the layer's frame threads off the chain                  may run on every processor (nothing on a host of one efficiency class)"
            );
        }
        on
    })
}

/// The calling thread is one of the layer's chain threads by name (larp-heap-ahead, larp-relay).
pub(crate) fn chain_named() -> bool {
    // `LARP_BEHIND_CHAIN=1`, off by default: the line's thread of `LARP_BEHIND` (larp-behind) is a chain thread too:
    // every submission and present of the frame passes through it, and without this it is told to prefer the slow
    // side like a throughput thread (every present asked found it on a processor of a lower class).
    static BEHIND: OnceLock<bool> = OnceLock::new();
    let behind = *BEHIND.get_or_init(|| {
        let on = std::env::var("LARP_BEHIND_CHAIN").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("bandaid: LARP_BEHIND_CHAIN=1: the line's thread (larp-behind) is placed as a chain thread");
        }
        on
    });
    match std::thread::current().name() {
        Some("larp-heap-ahead" | "larp-relay") => true,
        Some("larp-behind") => behind,
        _ => false,
    }
}

/// Threads unbound by [`spill_on`], since the start.
static SPILLED: AtomicU64 = AtomicU64::new(0);

/// `thread` (a handle with the right to set its information) may run on every processor of the process.
fn unbind(thread: isize) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadAffinityMask(thread: isize, mask: usize) -> usize;
    }
    let (mut allowed, mut system) = (0usize, 0usize);
    // SAFETY: plain calls on our own process and a thread of it.
    let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) } != 0
        && allowed != 0
        && unsafe { SetThreadAffinityMask(thread, allowed) } != 0;
    if ok {
        SPILLED.fetch_add(1, Relaxed);
    }
    ok
}

/// `LARP_CHAIN_PRIO`: 0 off, -1 `title` (the level is found from the title's threads, [`title_level`]), else the
/// priority asked; read once.
fn chain_mode() -> i32 {
    static MODE: OnceLock<i32> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("LARP_CHAIN_PRIO").as_deref().map(str::trim) {
        Ok("above") => 1,
        Ok("highest") => 2,
        Ok("title") => -1,
        _ => 0,
    })
}

/// The priority chain work runs at (0: off): with `LARP_CHAIN_PRIO=title`, the highest relative priority the
/// process's threads hold under THREAD_PRIORITY_TIME_CRITICAL (the title's top worker level; never above a
/// time-critical thread such as an audio mixer), looked at anew at each call (cheap: a snapshot of the threads,
/// made a few times a run); every level found is said when it changes.
fn chain_prio() -> i32 {
    match chain_mode() {
        0 => 0,
        -1 => title_level_cached(),
        p => {
            static SAID: OnceLock<()> = OnceLock::new();
            SAID.get_or_init(|| tracing::info!("bandaid: chain threads at priority {p} (LARP_CHAIN_PRIO)"));
            p
        }
    }
}

/// The level [`title_level`] found last (`i32::MIN`: not yet). Found on a thread of its own (`larp-levels`, below
/// normal priority, every two seconds; started at the first ask): the threads' snapshot takes milliseconds, which a
/// chain thread must not spend (done on the asking thread it made a 40-80 ms frame every two seconds).
static LEVEL_FOUND: AtomicI32 = AtomicI32::new(i32::MIN);

fn title_level_cached() -> i32 {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new().name("larp-levels".into()).spawn(|| {
            // SAFETY: this thread's pseudo handle and a documented priority.
            unsafe { SetThreadPriority(GetCurrentThread(), -1) };
            // (Every two seconds for the first minute, then every ten: the snapshot walks every thread of the
            // system, some 45 ms of a processor each time, and the title's levels do not move once it runs.)
            let mut asked = 0u32;
            loop {
                LEVEL_FOUND.store(title_level(), Relaxed);
                asked += 1;
                std::thread::sleep(std::time::Duration::from_secs(if asked < 30 { 2 } else { 10 }));
            }
        });
    });
    LEVEL_FOUND.load(Relaxed).max(0)
}

/// With `LARP_LOCK_BOOST=1`: the level a lock's holder is raised to, found anew at most every two seconds
/// (called by the chain's threads: the heap pass, a making of pieces).
pub(crate) fn refresh_levels() {
    if larp_tracy::locks::boost_on() || spill_on() {
        let _ = title_level_cached();
    }
}

/// [`chain_prio`] for `title`: the process's threads' relative priorities now (a toolhelp snapshot), the highest
/// under 15; said with the whole count by level whenever the answer changes.
pub(crate) fn title_level() -> i32 {
    #[repr(C)]
    struct ThreadEntry32 {
        size: u32,
        usage: u32,
        thread: u32,
        owner: u32,
        base_pri: i32,
        delta_pri: i32,
        flags: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
        fn Thread32First(snap: isize, e: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snap: isize, e: *mut ThreadEntry32) -> i32;
        fn CloseHandle(h: isize) -> i32;
    }
    static LAST: AtomicI32 = AtomicI32::new(i32::MIN);
    let me = unsafe { GetCurrentProcessId() };
    let mut levels = std::collections::BTreeMap::<i32, u32>::new();
    // SAFETY: a snapshot of the system's threads, read entry by entry, closed after; each thread of ours opened with
    // the query right only and closed after.
    unsafe {
        let snap = CreateToolhelp32Snapshot(0x4, 0);
        if snap == -1 || snap == 0 {
            return LAST.load(Relaxed).max(0);
        }
        let mut e = ThreadEntry32 { size: size_of::<ThreadEntry32>() as u32, usage: 0, thread: 0, owner: 0, base_pri: 0, delta_pri: 0, flags: 0 };
        let mut more = Thread32First(snap, &mut e) != 0;
        while more {
            if e.owner == me {
                let h = OpenThread(0x0800, 0, e.thread); // THREAD_QUERY_LIMITED_INFORMATION
                if h != 0 {
                    let p = GetThreadPriority(h);
                    if p != 0x7fff_ffff {
                        *levels.entry(p).or_default() += 1;
                    }
                    CloseHandle(h);
                    // `LARP_CORES=spill`: a thread run under normal priority may run on every processor (once).
                    if p < 0 && spill_on() {
                        static DONE: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());
                        let mut done = DONE.lock().unwrap_or_else(|e| e.into_inner());
                        if !done.contains(&e.thread) {
                            done.push(e.thread);
                            let s = OpenThread(0x0060, 0, e.thread); // THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION
                            if s != 0 {
                                unbind(s);
                                CloseHandle(s);
                            }
                        }
                    }
                }
            }
            more = Thread32Next(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
    let level = levels.keys().copied().filter(|&p| p < 15).max().unwrap_or(0).max(0);
    larp_tracy::locks::set_boost_level(level);
    if LAST.swap(level, Relaxed) != level {
        let all: Vec<String> = levels.iter().map(|(p, n)| format!("{p}: {n}")).collect();
        tracing::info!(
            "bandaid: the title's top worker level {level} (chain threads with LARP_CHAIN_PRIO=title, lock holders raised to it with LARP_LOCK_BOOST=1); the process's threads by relative priority: {}; threads unbound by LARP_CORES=spill so far {}",
            all.join(", "),
            SPILLED.load(Relaxed)
        );
    }
    level
}

/// The calling thread does chain work ([`chain_prio`]): raised to the level, never below its own; again when the
/// level found changes (cheap otherwise: a thread-local and the level found last).
pub(crate) fn chain_thread() {
    if chain_mode() == 0 {
        return;
    }
    thread_local! {
        /// The level last applied here (`i32::MIN`: none), and the thread's own priority before the first.
        static APPLIED: std::cell::Cell<(i32, i32)> = const { std::cell::Cell::new((i32::MIN, 0)) };
    }
    let p = chain_prio();
    let (applied, own) = APPLIED.get();
    if applied == p {
        return;
    }
    // SAFETY: this thread's pseudo handle and documented priorities.
    let own = if applied == i32::MIN { unsafe { GetThreadPriority(GetCurrentThread()) } } else { own };
    APPLIED.set((p, own));
    if own == 0x7fff_ffff {
        return;
    }
    let want = p.max(own);
    // `LARP_CORES=spill`: a thread the title runs under normal priority stays unbound while raised.
    if applied == i32::MIN && own < 0 && spill_on() {
        unbind(unsafe { GetCurrentThread() });
    }
    let ok = unsafe { SetThreadPriority(GetCurrentThread(), want) } != 0;
    PLACED[2 + usize::from(!ok)].fetch_add(1, Relaxed);
    CHAIN_RAISED.fetch_add(1, Relaxed);
    tracing::debug!(own, level = want, "bandaid: a chain thread's priority set (LARP_CHAIN_PRIO)");
}

/// Chain threads' priorities set ([`chain_thread`]).
static CHAIN_RAISED: AtomicU64 = AtomicU64::new(0);

/// The level a translator runs at while an execute waits for it ([`boost`]): `LARP_CHAIN_PRIO`'s, else normal.
fn boost_level() -> i32 {
    chain_prio().max(0)
}

/// Presented frames since the last line: all, with the window in front, with it minimized.
static FRAMES: [AtomicU32; 3] = [const { AtomicU32::new(0) }; 3];
/// The state at the frame before: 0 none yet, 1 in front, 2 behind; and the frames it has lasted.
static WAS: AtomicU8 = AtomicU8::new(0);
static LASTED: AtomicU64 = AtomicU64::new(0);

/// A frame was presented to `hwnd` (on the presenting thread).
pub(crate) fn frame(hwnd: HWND) {
    here(PRESENTING);
    crate::host::exec_presented();
    let mut process = 0u32;
    // SAFETY: plain queries; no foreground window gives process 0.
    let (front, small) = unsafe {
        GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut process));
        (process == GetCurrentProcessId(), IsIconic(hwnd).as_bool())
    };
    FRAMES[0].fetch_add(1, Relaxed);
    if front {
        FRAMES[1].fetch_add(1, Relaxed);
    }
    if small {
        FRAMES[2].fetch_add(1, Relaxed);
    }
    let now = if front { 1 } else { 2 };
    let was = WAS.swap(now, Relaxed);
    let lasted = LASTED.fetch_add(1, Relaxed);
    if was != now {
        LASTED.store(1, Relaxed);
        tracing::info!(
            "bandaid window: the game's window is now {} ({}); the card scheduler's class of the process: {}",
            if front { "IN FRONT (the foreground window)" } else { "BEHIND (another process's window is the foreground window)" },
            if was == 0 { "the first presented frame".to_owned() } else { format!("after {lasted} frames the other way") },
            class_name(gpu_class()),
        );
    }
}

/// The card scheduler's priority class of this process, or the refusal's status.
fn gpu_class() -> Result<i32, i32> {
    let mut class = 0i32;
    // SAFETY: this process's pseudo handle and a place for the answer.
    let status = unsafe { D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut class) };
    if status == 0 { Ok(class) } else { Err(status) }
}

fn class_name(class: Result<i32, i32>) -> String {
    match class {
        Ok(c) => ["idle", "below normal", "normal", "above normal", "high", "realtime"]
            .get(c as usize)
            .map_or_else(|| format!("{c}"), |n| (*n).to_owned()),
        Err(status) => format!("not told (status {status:#x})"),
    }
}

/// `LARP_GPU_PRIORITY=high`: the priority the layer's host queues are made with (0: normal, today's).
pub(crate) fn queue_priority() -> i32 {
    match std::env::var("LARP_GPU_PRIORITY").as_deref().map(str::trim) {
        Ok("high") => 100, // D3D12_COMMAND_QUEUE_PRIORITY_HIGH
        Ok("" | "0" | "normal") | Err(_) => 0,
        Ok(other) => {
            tracing::warn!("LARP_GPU_PRIORITY={other}: not known (high); the queues are made as without it");
            0
        }
    }
}

/// At the host device's making: the card scheduler's class of the process is logged, and asked for first with
/// `LARP_GPU_CLASS=above|high` (the process's own scheduling attribute, gone with the process).
pub(crate) fn start() {
    let (_, kinds) = classes();
    let _ = place_plan();
    let before = gpu_class();
    let asked = match std::env::var("LARP_GPU_CLASS").as_deref().map(str::trim) {
        Ok("above") => Some(("above normal", 3)),
        Ok("high") => Some(("high", 4)),
        Ok("" | "0" | "normal") | Err(_) => None,
        Ok(other) => {
            tracing::warn!("LARP_GPU_CLASS={other}: not known (above, high); nothing asked");
            None
        }
    };
    let said = match asked {
        // SAFETY: this process's pseudo handle and a class of the documented list.
        Some((name, class)) => match unsafe { D3DKMTSetProcessSchedulingPriorityClass(GetCurrentProcess(), class) } {
            0 => format!("; asked for {name} (LARP_GPU_CLASS): taken, now {}", class_name(gpu_class())),
            status => format!("; asked for {name} (LARP_GPU_CLASS): refused (status {status:#x}), still {}", class_name(gpu_class())),
        },
        None => String::new(),
    };
    tracing::info!(
        "bandaid window (front): the card scheduler's class of the process at the start: {}{said}; host queues' priority {} \
         (LARP_GPU_PRIORITY); the host's processors have {kinds} efficiency class(es)",
        class_name(before),
        queue_priority(),
    );
}

/// Asked by [`line`], answered at the next present ([`presented`]): how DXGI says the frames reach the screen.
static ASK_MODE: AtomicBool = AtomicBool::new(true);
/// The answer: the composition mode (0 composed, 1 overlay, 2 none, 3 composition failure), -1 not asked yet,
/// -2 the swap chain has no such interface, -3 the call failed ([`MODE_ERROR`]).
static MODE: AtomicI32 = AtomicI32::new(-1);
static MODE_ERROR: AtomicI32 = AtomicI32::new(0);

/// Right after the swap chain's present (the presenting thread): answers [`ASK_MODE`], once a line.
pub(crate) fn presented(swap_chain: &IDXGISwapChain3) {
    if !ASK_MODE.swap(false, Relaxed) {
        return;
    }
    let Ok(media) = swap_chain.cast::<IDXGISwapChainMedia>() else {
        MODE.store(-2, Relaxed);
        return;
    };
    let mut stats = DXGI_FRAME_STATISTICS_MEDIA::default();
    // SAFETY: a live swap chain and a place for the answer.
    match unsafe { media.GetFrameStatisticsMedia(&mut stats) } {
        Ok(()) => MODE.store(stats.CompositionMode.0, Relaxed),
        Err(e) => {
            MODE_ERROR.store(e.code().0, Relaxed);
            MODE.store(-3, Relaxed);
        }
    }
}

/// The line with the frame line (every five seconds), over the frames since the last.
pub(crate) fn line() {
    let [all, front, small] = [0, 1, 2].map(|i| FRAMES[i].swap(0, Relaxed));
    if all == 0 {
        return;
    }
    let (_, kinds) = classes();
    let places = if *kinds < 2 {
        "one class of processors on this host".to_owned()
    } else {
        let said: Vec<String> = WHERE
            .iter()
            .zip(KINDS)
            .map(|(w, kind)| {
                let (asks, lower) = (w[0].swap(0, Relaxed), w[1].swap(0, Relaxed));
                if asks == 0 { format!("{kind} none") } else { format!("{kind} {:.0}% of {asks}", lower as f64 * 100.0 / asks as f64) }
            })
            .collect();
        said.join(", ")
    };
    let mode = match MODE.load(Relaxed) {
        0 => "composed by the desktop".to_owned(),
        1 => "on an overlay plane".to_owned(),
        2 => "none".to_owned(),
        3 => "composition failure".to_owned(),
        -1 => "not asked yet".to_owned(),
        -2 => "not told (this swap chain has no IDXGISwapChainMedia)".to_owned(),
        -3 => format!("not told (the call failed, {:#x})", MODE_ERROR.load(Relaxed)),
        other => format!("{other}"),
    };
    ASK_MODE.store(true, Relaxed);
    let placed = PLACED.iter().map(|p| p.load(Relaxed)).collect::<Vec<_>>();
    let places = if yield_on() {
        format!("{places}; LARP_YIELD threads given way {} (refused {})", YIELDED[0].load(Relaxed), YIELDED[1].load(Relaxed))
    } else {
        places
    };
    let places = if XLATE_PRIO.load(Relaxed) != 0 {
        format!("{places}; translating threads raised for an execute's wait {} times since the last line", BOOSTS.swap(0, Relaxed))
    } else {
        places
    };
    let places = if placed.iter().any(|&p| p != 0) {
        format!(
            "{places}; LARP_PLACE threads preferred {} (refused {}), priority raised {} (refused {})",
            placed[0], placed[1], placed[2], placed[3]
        )
    } else {
        places
    };
    let places = format!("{places}{}", smt_said());
    tracing::info!(
        "bandaid window (front): the game's window was the foreground window at {:.0}% of {all} presents (now {}{}); \
         asks that found the thread on a processor of a lower efficiency class: {places}; the card scheduler's class of the \
         process: {}; the frames as DXGI tells: {mode}",
        f64::from(front) * 100.0 / f64::from(all),
        if WAS.load(Relaxed) == 1 { "in front" } else { "behind" },
        if small != 0 { ", minimized" } else { "" },
        class_name(gpu_class()),
    );
}

// ---------------------------------------------------------------- bandaid: the F10 menu's Threads page
//
// Four groups of threads, each Off, Slow or Fast while the game runs (Off by default; `LARP_PLACE_UPDATE`,
// `LARP_PLACE_RENDER`, `LARP_PLACE_BUILDERS`, `LARP_PLACE_REST` = `slow` or `fast` at the start; the builders' Fast
// also by `LARP_XLATE_CLASS=fast`), on a host with two classes of core (the Core Ultra's low-power cores in
// neither, as in [`class_sets`]):
// - Update: the threads the game's update needs to finish its tick, the update thread itself and the title's job
//   pool (the threads it places on console processors 0-7, which the update hands its jobs to).
// - Render: the title's render thread (known by the hook on it), its submit thread and every thread that records
//   or executes command lists (the title's recording workers, the layer's submission), the builders apart.
// - Builders: the layer's translating threads.
// - Everything else: the title's other threads by name, and through the process's default every thread with no
//   selection of its own: the driver's, Windows' and the layer's own (file reads, audio).
// Slow: the host's slowest class. Shared: the slowest class and the second hardware thread of each fast core (as
// `LARP_CORES=smt` placed the throughput threads), so that the fast cores' first hardware threads stay for the
// groups that are Fast; the slowest class alone where the fast cores have one hardware thread each. Fast: the
// fastest class. Off: no choice of ours, any processor (a thread of a group
// that is Off is given every processor of both classes while Everything else is placed, so that the process's
// default does not take it along). A thread the layer places itself (the menu's Thread placement, the audio
// helpers) keeps its own selection. CPU sets only (a preference the scheduler keeps where it can, not a mask); a
// thread's mask from the title's placement is widened to the process's processors so that the preference can hold.

/// The groups, by index.
pub const PLACE_UPDATE: usize = 0;
pub const PLACE_RENDER: usize = 1;
pub const PLACE_BUILDERS: usize = 2;
pub const PLACE_REST: usize = 3;
/// A group's place: no choice of ours, the slow class, the slow class and the fast cores' second hardware threads
/// ("Shared"), the fast class.
pub const PLACE_OFF: u8 = 0;
pub const PLACE_SLOW: u8 = 1;
pub const PLACE_SHARED: u8 = 2;
pub const PLACE_FAST: u8 = 3;

/// The title's thread is one of the update's (`KIND_UPDATE`), the render side's (`KIND_RENDER`) or another.
pub const KIND_OTHER: u8 = 0;
pub const KIND_UPDATE: u8 = 1;
pub const KIND_RENDER: u8 = 2;

/// The title's threads seen (thread id, a handle that may set and query its information, its kind) and whether a
/// selection of ours is on it.
static GAME_THREADS: std::sync::Mutex<Vec<(u32, isize, u8, bool)>> = std::sync::Mutex::new(Vec::new());
/// Each group's place: 0 not read yet, else 1 + the place.
static PLACES: [AtomicU8; 4] = [const { AtomicU8::new(0) }; 4];

/// Whether the host has a fast and a slow class (the Threads page does nothing elsewhere).
pub fn core_classes_available() -> bool {
    !lowest_sets().is_empty() && !highest_sets().is_empty()
}

/// A group's place now ([`PLACE_OFF`], [`PLACE_SLOW`], [`PLACE_FAST`]).
pub fn place_of(group: usize) -> u8 {
    let at = &PLACES[group.min(3)];
    if at.load(Relaxed) == 0 {
        let var = ["LARP_PLACE_UPDATE", "LARP_PLACE_RENDER", "LARP_PLACE_BUILDERS", "LARP_PLACE_REST"][group.min(3)];
        let mut place = match std::env::var(var).as_deref().map(str::trim) {
            Ok("slow") => PLACE_SLOW,
            Ok("shared") => PLACE_SHARED,
            Ok("fast") => PLACE_FAST,
            _ => PLACE_OFF,
        };
        if group == PLACE_BUILDERS && place == PLACE_OFF && std::env::var("LARP_XLATE_CLASS").is_ok_and(|v| v.trim() == "fast") {
            place = PLACE_FAST;
        }
        if !core_classes_available() {
            place = PLACE_OFF;
        }
        if at.compare_exchange(0, 1 + place, Relaxed, Relaxed).is_ok() && place != PLACE_OFF {
            tracing::info!(var, place, "cores: a group placed from the start (1 slow, 2 shared, 3 fast)");
            if group == PLACE_REST {
                process_default(place);
            }
        }
    }
    at.load(Relaxed) - 1
}

/// The sets of a place; `off_too`: for a thread of a group that is Off while Everything else is placed (both
/// classes, so that the process's default does not take it along).
fn place_sets(place: u8, off_too: bool) -> Option<Vec<u32>> {
    match place {
        PLACE_SLOW => Some(lowest_sets().clone()),
        PLACE_SHARED => Some(shared_sets().clone()),
        PLACE_FAST => Some(highest_sets().clone()),
        _ if off_too => Some(lowest_sets().iter().chain(highest_sets()).copied().collect()),
        _ => None,
    }
}

/// The Threads page's Shared: the slowest class and the second hardware thread of each fast core. From the host's
/// description only.
fn shared_sets() -> &'static Vec<u32> {
    static IDS: OnceLock<Vec<u32>> = OnceLock::new();
    IDS.get_or_init(|| {
        let mut ids = lowest_sets().clone();
        let fast = highest_sets();
        let mut len = 0u32;
        // SAFETY: the first call asks the length; the second fills a buffer of that length (8-byte words).
        unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut len, 0, 0) };
        let mut words = vec![0u64; (len as usize).div_ceil(8)];
        if len == 0 || unsafe { GetSystemCpuSetInformation(words.as_mut_ptr().cast(), len, &mut len, 0, 0) } == 0 {
            return ids;
        }
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
        // (id, logical processor, core) of the fast class's sets.
        let mut sets: Vec<(u32, u8, u8)> = Vec::new();
        let mut at = 0usize;
        while at + 20 <= bytes.len() {
            let size = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or_default()) as usize;
            if size < 20 || at + size > bytes.len() {
                break;
            }
            let id = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap_or_default());
            if fast.contains(&id) {
                sets.push((id, bytes[at + 14], bytes[at + 15]));
            }
            at += size;
        }
        sets.sort_unstable_by_key(|s| (s.2, s.1));
        let mut seconds = 0;
        for (k, s) in sets.iter().enumerate() {
            if k > 0 && sets[k - 1].2 == s.2 {
                ids.push(s.0);
                seconds += 1;
            }
        }
        tracing::info!(processors = ids.len(), slow = lowest_sets().len(), seconds, "cores: Shared is the slow cores and the fast cores' second hardware threads");
        ids
    })
}

/// Every thread of the process with no selection of its own prefers the place's class, or any processor (Off).
fn process_default(place: u8) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetProcessDefaultCpuSets(process: isize, ids: *const u32, count: u32) -> i32;
    }
    let ids = place_sets(place, false).unwrap_or_default();
    // SAFETY: this process's pseudo handle; ids the host listed (none: the default cleared).
    let ok = unsafe {
        if ids.is_empty() {
            SetProcessDefaultCpuSets(GetCurrentProcess(), std::ptr::null(), 0) != 0
        } else {
            SetProcessDefaultCpuSets(GetCurrentProcess(), ids.as_ptr(), ids.len() as u32) != 0
        }
    };
    tracing::info!(place, ok, processors = ids.len(), "cores: every thread with no selection of its own: 0 anywhere, 1 slow, 2 shared, 3 fast");
}

/// Places one of the title's threads of `kind` as its group says now; true if a selection of ours is on it after.
fn place_game_thread(h: isize, kind: u8, ours: bool) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetThreadAffinityMask(thread: isize, mask: usize) -> usize;
    }
    let group = match kind {
        KIND_UPDATE => PLACE_UPDATE,
        KIND_RENDER => PLACE_RENDER,
        _ => PLACE_REST,
    };
    let rest = place_of(PLACE_REST);
    match place_sets(place_of(group), group != PLACE_REST && rest != PLACE_OFF) {
        Some(ids) => {
            let (mut allowed, mut system) = (0usize, 0usize);
            // SAFETY: plain calls on our own process and a thread of it; ids the host listed.
            unsafe {
                if GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) != 0 && allowed != 0 {
                    SetThreadAffinityMask(h, allowed);
                }
                SetThreadSelectedCpuSets(h, ids.as_ptr(), ids.len() as u32) != 0
            }
        }
        None => {
            if ours {
                // SAFETY: as above; the thread's own selection cleared.
                unsafe { SetThreadSelectedCpuSets(h, std::ptr::null(), 0) };
            }
            false
        }
    }
}

/// `larp_hle`'s placement, in every mode: the title placed `thread` (its handle, maybe the calling thread's pseudo
/// one) as `kind` ([`KIND_UPDATE`]: its job pool on console processors 0-7; [`KIND_RENDER`]: a thread on all
/// fourteen). Kept for the Threads page and placed as it says now. A thread of the update's stays one; one of the
/// render side's stays one.
pub fn game_thread_seen(thread: isize, kind: u8) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetThreadId(thread: isize) -> u32;
    }
    if !core_classes_available() {
        return;
    }
    // SAFETY: a handle the title passed.
    let tid = unsafe { GetThreadId(thread) };
    if tid == 0 {
        return;
    }
    let mut list = GAME_THREADS.lock().unwrap_or_else(|e| e.into_inner());
    let at = match list.iter().position(|t| t.0 == tid) {
        Some(i) => {
            let was = list[i].2;
            list[i].2 = if was == KIND_UPDATE || kind == KIND_UPDATE { KIND_UPDATE } else { was.max(kind) };
            i
        }
        None => {
            // SAFETY: a plain call; the handle is kept for the process's life.
            let h = unsafe { OpenThread(0x0060, 0, tid) };
            if h == 0 || list.len() >= 1024 {
                return;
            }
            list.push((tid, h, kind, false));
            list.len() - 1
        }
    };
    let (h, kind, ours) = (list[at].1, list[at].2, list[at].3);
    list[at].3 = place_game_thread(h, kind, ours);
}

/// The calling thread is the title's update thread (its tick): one of the update's, once.
pub(crate) fn update_thread_seen() {
    // SAFETY: this thread's pseudo handle, turned into its id by `game_thread_seen`.
    game_thread_seen(unsafe { GetCurrentThread() }, KIND_UPDATE);
}

/// The builders placed as their group says now (Off: where Thread placement puts them, else anywhere).
fn place_builders() -> usize {
    let place = place_of(PLACE_BUILDERS);
    XLATE_FAST.store(1 + u8::from(place == PLACE_FAST), Relaxed);
    let ids: Vec<u32> = match place {
        PLACE_OFF if slow_first() => throughput_sets().clone(),
        p => place_sets(p, place_of(PLACE_REST) != PLACE_OFF).unwrap_or_default(),
    };
    let xlate = XLATE_THREADS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if place == PLACE_OFF && slow_first() {
        // [`boost`] moves them to the fast class while an execute waits, and back (as set_slow_first does).
        let mut b = BOOST.lock().unwrap_or_else(|e| e.into_inner());
        for &h in &xlate {
            if !b.1.contains(&h) {
                b.1.push(h);
            }
        }
        BOOSTING.store(true, Relaxed);
    }
    for &h in &xlate {
        // SAFETY: handles opened with the right to set the thread's information; ids the host listed (none: the
        // selection cleared).
        unsafe { SetThreadSelectedCpuSets(h, if ids.is_empty() { std::ptr::null() } else { ids.as_ptr() }, ids.len() as u32) };
    }
    xlate.len()
}

/// The F10 menu's Threads page: `group` to `place` while the game runs. False where the host has one class.
pub fn set_place(group: usize, place: u8) -> bool {
    if !core_classes_available() || group > 3 || place > PLACE_FAST {
        return false;
    }
    let was = place_of(group);
    PLACES[group].store(1 + place, Relaxed);
    if group == PLACE_REST && was != place {
        process_default(place);
    }
    // Every group again: a group that is Off is given both classes while Everything else is placed.
    let builders = place_builders();
    let mut list = GAME_THREADS.lock().unwrap_or_else(|e| e.into_inner());
    for t in list.iter_mut() {
        t.3 = place_game_thread(t.1, t.2, t.3);
    }
    let kinds = |k: u8| list.iter().filter(|t| t.2 == k).count();
    tracing::info!(
        update = place_of(PLACE_UPDATE),
        render = place_of(PLACE_RENDER),
        builders_place = place_of(PLACE_BUILDERS),
        rest = place_of(PLACE_REST),
        update_threads = kinds(KIND_UPDATE),
        render_threads = kinds(KIND_RENDER),
        other_threads = kinds(KIND_OTHER),
        builders,
        "cores: the Threads page (0 off, 1 slow, 2 shared, 3 fast)"
    );
    true
}
