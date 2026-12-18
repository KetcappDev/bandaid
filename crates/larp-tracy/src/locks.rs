//! Priority inheritance for the layer's locks a frame waits behind (`LARP_LOCK_BOOST=1`). The lock counts
//! (`LARP_PAR_WAITS`) are not here.

use std::cell::Cell;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};

// ---------------------------------------------------------------- bandaid: LARP_LOCK_BOOST
//
// In a traced heavy scene the game thread that makes larp's pieces runs at the title's priority 7 and holds the
// pieces' lock and a host heap's `made` lock while preempted by the title's workers at 10 (its holds of the pieces'
// lock off-core 64 % of the time waited for, of `made` 40 %), and the present thread (15), the heap pass and the
// recording threads wait behind it. `LARP_LOCK_BOOST=1` (off by default): priority inheritance for those locks. A
// holder notes its thread (a handle opened once per thread) when it takes the lock; a taker that finds the lock
// held raises the holder to the boost level (the title's top worker level, told by `larp_gpu`'s `front`, never
// above it) when the holder runs lower, and the holder puts its own priority back when it lets go. The free path
// costs two atomic stores; off, one relaxed load.

/// A lock's holder for [`LARP_LOCK_BOOST`](boost_on): its thread's handle (0: none), and its priority before a boost
/// plus 100 (0: not boosted).
pub struct Holder {
    handle: std::sync::atomic::AtomicIsize,
    /// The thread raised now (its handle; 0: none) and its priority before, plus 100.
    boosted: std::sync::atomic::AtomicIsize,
    saved: std::sync::atomic::AtomicI32,
}

impl Holder {
    pub const fn new() -> Holder {
        Holder {
            handle: std::sync::atomic::AtomicIsize::new(0),
            boosted: std::sync::atomic::AtomicIsize::new(0),
            saved: std::sync::atomic::AtomicI32::new(0),
        }
    }
}

impl Default for Holder {
    fn default() -> Holder {
        Holder::new()
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> isize;
    fn GetCurrentThreadId() -> u32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
    fn GetThreadPriority(thread: isize) -> i32;
    fn SetThreadPriority(thread: isize, priority: i32) -> i32;
}

/// `LARP_LOCK_BOOST=1`, read at the first ask; switched while the game runs with [`set_boost`] (the in-game menu).
static ON: AtomicU8 = AtomicU8::new(0);

/// Whether lock holders are raised now.
#[inline]
pub fn boost_on() -> bool {
    match ON.load(Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = cfg!(windows) && std::env::var("LARP_LOCK_BOOST").is_ok_and(|v| v.trim() == "1");
            let _ = ON.compare_exchange(0, if on { 2 } else { 1 }, Relaxed, Relaxed);
            ON.load(Relaxed) == 2
        }
    }
}

/// Lock holders raised from now on (`on`) or no longer; a holder raised before keeps its raise until it lets go,
/// then gets its own level back ([`letting_go`] puts it back whatever the switch says).
pub fn set_boost(on: bool) {
    ON.store(if cfg!(windows) && on { 2 } else { 1 }, Relaxed);
}

/// The level a holder is raised to (a relative thread priority; [`set_boost_level`]).
static LEVEL: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// The title's top worker level, as `larp_gpu` finds it: what a boosted holder runs at.
pub fn set_boost_level(level: i32) {
    LEVEL.store(level, Relaxed);
}

/// Per lock kind ([`BOOST_PIECES`], [`BOOST_MADE`]): boosts made, holders already at the level or higher, boosts
/// put back by the holder.
pub const BOOST_PIECES: usize = 0;
pub const BOOST_MADE: usize = 1;
static BOOSTS: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];

thread_local! {
    /// This thread's handle with the rights to query and set its priority (0: not opened yet; -1: refused).
    static MINE: Cell<isize> = const { Cell::new(0) };
}

#[cfg(windows)]
fn my_handle() -> isize {
    let h = MINE.get();
    if h != 0 {
        return h;
    }
    // THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION.
    // SAFETY: a plain call for this thread; the handle lives as long as the process.
    let h = unsafe { OpenThread(0x0060, 0, GetCurrentThreadId()) };
    let h = if h == 0 { -1 } else { h };
    MINE.set(h);
    h
}

/// The lock of `h` was taken by this thread.
#[inline]
pub fn held(h: &Holder) {
    #[cfg(windows)]
    if boost_on() {
        let me = my_handle();
        if me > 0 {
            h.handle.store(me, Relaxed);
        }
    }
    #[cfg(not(windows))]
    let _ = h;
}

/// This thread lets the lock of `h` go: its own priority back if a taker raised it.
#[inline]
pub fn letting_go(h: &Holder, kind: usize) {
    #[cfg(windows)]
    if boost_on() || h.handle.load(Relaxed) != 0 || h.boosted.load(Relaxed) != 0 {
        // (Also with the switch turned off since this thread took the lock: its note goes and a raise made before
        // is put back.)
        h.handle.store(0, Relaxed);
        let me = MINE.get();
        if me > 0 && h.boosted.load(Relaxed) == me && h.boosted.compare_exchange(me, 0, Relaxed, Relaxed).is_ok() {
            let saved = h.saved.load(Relaxed);
            // SAFETY: this thread's pseudo handle and the priority it had.
            unsafe { SetThreadPriority(GetCurrentThread(), saved - 100) };
            BOOSTS[kind][2].fetch_add(1, Relaxed);
        }
    }
    #[cfg(not(windows))]
    let _ = (h, kind);
}

/// This thread found the lock of `h` held: its holder raised to the boost level if it runs lower.
pub fn contended(h: &Holder, kind: usize) {
    #[cfg(windows)]
    if boost_on() {
        let holder = h.handle.load(Relaxed);
        if holder <= 0 {
            return;
        }
        let level = LEVEL.load(Relaxed);
        // SAFETY: a handle opened by the holder's thread for this, which lives as long as the process.
        let now = unsafe { GetThreadPriority(holder) };
        if now == 0x7fff_ffff || now >= level {
            BOOSTS[kind][1].fetch_add(1, Relaxed);
            return;
        }
        if h.boosted.load(Relaxed) != 0 {
            return;
        }
        h.saved.store(now + 100, Relaxed);
        if h.boosted.compare_exchange(0, holder, Relaxed, Relaxed).is_ok() {
            // SAFETY: as above, a documented priority.
            unsafe { SetThreadPriority(holder, level) };
            BOOSTS[kind][0].fetch_add(1, Relaxed);
            // The holder may have let go meanwhile without seeing the boost: then its priority is put back here.
            if h.handle.load(Relaxed) != holder && h.boosted.compare_exchange(holder, 0, Relaxed, Relaxed).is_ok() {
                // SAFETY: as above.
                unsafe { SetThreadPriority(holder, now) };
            }
        }
    }
    #[cfg(not(windows))]
    let _ = (h, kind);
}

/// The boosts since the last call as text, over `frames` frames (`None`: off).
pub fn boost_report(frames: f64) -> Option<String> {
    if !boost_on() || frames <= 0.0 {
        return None;
    }
    let names = ["the pieces' lock", "a host heap's made"];
    let each: Vec<String> = (0..2)
        .map(|k| {
            let n: [f64; 3] = std::array::from_fn(|i| BOOSTS[k][i].swap(0, Relaxed) as f64 / frames);
            format!("{}: {:.1} holders raised, {:.1} found at the level or higher, {:.1} put back", names[k], n[0], n[1], n[2])
        })
        .collect();
    Some(format!("level {}; {}", LEVEL.load(Relaxed), each.join("; ")))
}
