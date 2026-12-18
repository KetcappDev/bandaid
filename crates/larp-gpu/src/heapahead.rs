//! Ahead-of-frame view-heap buffer pass (`LARP_HEAP_AHEAD`;
//! default OFF to match `launch.ps1`; set `LARP_HEAP_AHEAD=1`/`on` to enable the
//! background pass, or `LARP_HEAP_AHEAD=order` to run inline on a separate ordered host list).
//!
//! Moves the once-per-frame 8–11 ms view-heap buffer refresh pass
//! (`crate::draw::State::heap_buffers_pass`) off the title's recording threads onto
//! a dedicated `larp-heap-ahead` background thread kicked at `Present`. The pass
//! records into its own lightweight `HostList`, which is submitted immediately
//! ahead of the first `ExecuteCommandLists` in the frame containing a list that
//! uses heap-indexed buffer views.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use crate::list::Detached;
use crate::object::This;

/// Key under which a host list notes that it asked for the heap's strides
/// (`crate::host::HostList::first_use`).
pub(crate) const ASKED: usize = usize::MAX - 0x5e;

struct State {
    frame: u64,
    heap: usize,
    asked: bool,
    running: bool,
    covered: bool,
    ready: Option<Detached>,
    /// The catch-up: a present came while a pass was being made: it is made again once it ends, for the frame
    /// that begins (its look would be a frame old), its list dropped unsent.
    again: bool,
    /// The pass could not be made after lists counted on it ([`serves`] said yes): their submission makes it.
    failed: bool,
}

// SAFETY: D3D12 objects are free-threaded; the host list in `ready` is owned
// exclusively by whichever thread takes it out.
unsafe impl Send for State {}

static STATE: Mutex<State> = Mutex::new(State {
    frame: u64::MAX,
    heap: 0,
    asked: false,
    running: false,
    covered: false,
    ready: None,
    again: false,
    failed: false,
});
static WORK: Condvar = Condvar::new();

static MADE: Condvar = Condvar::new();

static STATS: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];
const PASSES: usize = 0;
const PASS_US: usize = 1;
const SENT: usize = 2;
const DROPPED: usize = 3;
const STOOD: usize = 4;
const STOOD_US: usize = 5;
const STOOD_MOST: usize = 6;
const SERVED: usize = 7;
const INSIDE: usize = 8;
/// The catch-up: slots made since the pass's look; catch-ups in lists as recorded, at the pass's
/// submission; record-time catch-ups left for the submission as a pass held the picks.
const CAUGHT: usize = 9;
const AT_RECORD: usize = 10;
const AT_SUBMIT: usize = 11;
const LEFT: usize = 12;

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Ahead,
    Order,
}

fn parse_mode(raw: Option<&str>) -> Mode {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("" | "0" | "off" | "false" | "no") => Mode::Off,
        Some("order") => Mode::Order,
        Some("1" | "on" | "true" | "yes") => Mode::Ahead,
        Some(other) => {
            tracing::warn!("heap ahead: unknown LARP_HEAP_AHEAD={other}; using off");
            Mode::Off
        }
    }
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let asked = parse_mode(std::env::var("LARP_HEAP_AHEAD").ok().as_deref());
        match asked {
            Mode::Off => Mode::Off,
            Mode::Order => {
                if !crate::host::late() {
                    tracing::warn!("LARP_HEAP_AHEAD=order needs late submissions; disabled");
                    return Mode::Off;
                }
                tracing::info!("view-heap buffer pass: separate ordered list (LARP_HEAP_AHEAD=order)");
                Mode::Order
            }
            Mode::Ahead => {
                if started() {
                    Mode::Ahead
                } else {
                    Mode::Off
                }
            }
        }
    })
}

/// Whether the pass is made ahead of the frame on our background thread (`LARP_HEAP_AHEAD=1`).
#[inline]
pub(crate) fn on() -> bool {
    mode() == Mode::Ahead
}

/// Whether `LARP_HEAP_AHEAD=order` is active.
#[inline]
pub(crate) fn order() -> bool {
    mode() == Mode::Order
}

/// `LARP_HEAP_AHEAD=order`: runs the frame's pass inline into its own host list.
pub(crate) fn made_in_order(
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    frame: u64,
) -> bool {
    if !order() {
        return false;
    }
    let unsent = {
        let mut st = state();
        if st.frame == frame {
            STATS[SERVED].fetch_add(1, Relaxed);
            return true;
        }
        st.frame = frame;
        st.running = true;
        st.ready.take()
    };
    if let Some(list) = unsent {
        STATS[DROPPED].fetch_add(1, Relaxed);
        crate::list::recycle(vec![list], &[]);
    }
    let began = Instant::now();
    let made = crate::list::spare_list().map(|list| {
        list.reset();
        if let Some(buffer) = host.strides_buffer() {
            list.keep(buffer);
        }
        crate::draw::State::heap_buffers_pass(&list, heap, host, frame);
        list.close();
        Detached::own(list)
    });
    STATS[PASSES].fetch_add(1, Relaxed);
    STATS[PASS_US].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
    STATS[INSIDE].fetch_add(1, Relaxed);
    {
        let mut st = state();
        st.running = false;
        st.ready = made;
    }
    MADE.notify_all();
    true
}

fn started() -> bool {
    if !crate::host::late() {
        tracing::warn!("LARP_HEAP_AHEAD=1 needs late submissions; pass stays inline");
        return false;
    }
    let worker = || {
        crate::host::frame_thread();
        crate::front::critical();
        // ABOVE_NORMAL (+1): stays ahead of NORMAL job/audio workers (0)
        // without preempting HIGHEST (+2) Render/Subrender recording threads.
        #[cfg(windows)]
        unsafe {
            use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
            SetThreadPriority(GetCurrentThread(), 1);
        }
        let ended = std::panic::catch_unwind(serve);
        if ended.is_err() {
            crate::host::fail(format_args!("larp-heap-ahead thread panicked"));
        }
    };
    if let Err(e) = std::thread::Builder::new().name("larp-heap-ahead".into()).spawn(worker) {
        tracing::warn!(error = %e, "LARP_HEAP_AHEAD=1: failed to spawn worker; pass stays inline");
        return false;
    }
    tracing::info!(
        "view-heap buffer pass: running ahead of each frame on dedicated worker thread (LARP_HEAP_AHEAD=1)"
    );
    true
}

fn serve() {
    loop {
        let heap = {
            let mut st = state();
            while !st.asked {
                st = WORK.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.asked = false;
            st.running = true;
            hold(st.heap)
        };
        // `LARP_CHAIN_PRIO`: at the level found now.
        crate::front::chain_thread();
        crate::front::refresh_levels();
        let began = Instant::now();
        let made = make(heap as This);
        let_go(heap);
        STATS[PASSES].fetch_add(1, Relaxed);
        STATS[PASS_US].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        let unsent = {
            let mut st = state();
            st.running = false;
            if std::mem::take(&mut st.again) {
                // A present came meanwhile: made again for the frame that began; this one is not sent.
                st.asked = true;
                made
            } else {
                st.ready = made;
                if st.ready.is_none() {
                    // Lists that ask from here on make the pass themselves; those that asked meanwhile have it
                    // made by their submission ([`before`]).
                    st.failed |= st.covered;
                    st.covered = false;
                }
                None
            }
        };
        if let Some(list) = unsent {
            drop_unsent(list);
        }
        MADE.notify_all();
    }
}

/// `LARP_HEAP_AHEAD_CATCHUP` (on unless `0`, `off` or `false`): the catch-up of the slots written after the
/// pass's look ([`catch_up_at_record`], [`catch_up_at_submit`]) and a pass still made at a present made again.
/// `0`: as before the fix (for an A/B of its cost; the one-frame T-poses come back).
fn catch_up_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("LARP_HEAP_AHEAD_CATCHUP")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"));
        tracing::info!(on, "heap ahead: slots written after the pass's look caught up (LARP_HEAP_AHEAD_CATCHUP)");
        on
    })
}

/// `heap` (a title heap, or 0) with a reference of ours, for use outside the state's lock; [`let_go`] gives it back.
fn hold(heap: usize) -> usize {
    if heap != 0 {
        crate::object::add_ref(heap as This);
    }
    heap
}

/// `LARP_HEAP_AHEAD_CATCHUP=submit` (off by default: the catch-up runs at every list's record and at the pass's
/// submission): only the catch-up at the pass's submission ([`catch_up_at_submit`], in [`before`]). That one runs
/// when the first list that asked is submitted, after it was recorded: later than the inline pass looked, so the
/// slots written after the early look are made as freshly as the inline pass made them. The catch-ups as lists are
/// recorded (about 13 a frame, on the list-building threads) only cover lists recorded after that submission, which
/// the inline pass never covered either.
fn catch_up_submit_only() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_HEAP_AHEAD_CATCHUP").is_ok_and(|v| v.trim().eq_ignore_ascii_case("submit"));
        if on {
            tracing::info!("heap ahead catch-up: only at the pass's submission (LARP_HEAP_AHEAD_CATCHUP=submit)");
        }
        on
    })
}

/// Gives back a reference taken by [`hold`] or [`serves`].
fn let_go(heap: usize) {
    if heap == 0 {
        return;
    }
    // SAFETY: COM object AddRef'd by us; Release is vtable slot 2.
    unsafe {
        let table = *(heap as *const *const [usize; 3]);
        let release: extern "system" fn(This) -> u32 = std::mem::transmute((*table)[2]);
        release(heap as This);
    }
}

/// The pass's list, left open (the catch-up records into it at its submission, [`before`]; it is closed on the
/// thread that takes it).
fn make(heap: This) -> Option<Detached> {
    if heap.is_null() {
        return None;
    }
    let heap = crate::descriptor::heap(heap);
    let host = heap.host()?;
    let list = crate::list::spare_list()?;
    list.reset();
    list.first_use(ASKED);
    if let Some(buffer) = host.strides_buffer() {
        list.keep(buffer);
    }
    crate::draw::State::heap_buffers_pass(&list, heap, host, crate::frame::current());
    Some(Detached::own(list))
}

/// A pass's list (open) that is not to be sent: closed and given back (counted).
fn drop_unsent(list: Detached) {
    list.host().close();
    STATS[DROPPED].fetch_add(1, Relaxed);
    crate::list::recycle(vec![list], &[]);
}

/// Called when a command list first asks for heap buffer views of `heap`:
/// registers `heap` and returns `true` if our ahead-of-frame pass covers this frame.
pub(crate) fn serves(heap: usize) -> bool {
    if !on() {
        return false;
    }
    let mut st = state();
    if st.heap != heap {
        crate::object::add_ref(heap as This);
        let before = std::mem::replace(&mut st.heap, heap);
        st.covered = false;
        drop(st);
        let_go(before);
        STATS[INSIDE].fetch_add(1, Relaxed);
        return false;
    }
    let covered = st.covered;
    drop(st);
    STATS[if covered { SERVED } else { INSIDE }].fetch_add(1, Relaxed);
    covered
}

/// `LARP_HEAP_AHEAD_CATCHUP_LEAN=1` (off by default): a catch-up refreshes or holds only the copies of the slots it
/// made, instead of the whole held set again (`draw::State::heap_catch_up`).
pub(crate) fn catch_up_lean() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_HEAP_AHEAD_CATCHUP_LEAN")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes"));
        tracing::info!(on, "heap ahead catch-up: only the slots made refreshed (LARP_HEAP_AHEAD_CATCHUP_LEAN)");
        on
    })
}

/// A list served by the pass ([`serves`]) is recorded: the slots the title wrote since
/// the pass's look are caught up into `list` (`crate::draw::State::heap_catch_up`), if no pass holds the picks now
/// (else they are left for the pass's submission, [`before`]). Without it such a slot was read by index with its
/// old view for a frame: the one-frame T-poses.
pub(crate) fn catch_up_at_record(
    heap: &crate::descriptor::Heap,
    host: &crate::descriptor::host::HostHeap,
    list: &crate::host::HostList,
) {
    if !catch_up_on() || catch_up_submit_only() {
        return;
    }
    match crate::draw::State::heap_catch_up(heap, host, list, false) {
        Some(0) => {}
        Some(n) => {
            STATS[CAUGHT].fetch_add(n as u64, Relaxed);
            STATS[AT_RECORD].fetch_add(1, Relaxed);
        }
        None => {
            STATS[LEFT].fetch_add(1, Relaxed);
        }
    }
}

/// The catch-up into the pass's list (open still) at its submission, for `heap` (held by the caller; 0: none).
fn catch_up_at_submit(heap: usize, list: &Detached) {
    if heap == 0 || !catch_up_on() {
        return;
    }
    let heap = crate::descriptor::heap(heap as This);
    let Some(host) = heap.host() else { return };
    if let Some(n) = crate::draw::State::heap_catch_up(heap, host, list.host(), true)
        && n > 0
    {
        STATS[CAUGHT].fetch_add(n as u64, Relaxed);
        STATS[AT_SUBMIT].fetch_add(1, Relaxed);
    }
}

/// Called at `Present`: kicks off the next frame's view-heap pass on the
/// background thread and drops any unsent list from the ending frame.
pub(crate) fn kick() {
    if !on() {
        return;
    }
    let unsent = {
        let mut st = state();
        let unsent = st.ready.take();
        st.failed = false;
        if st.heap == 0 {
            st.covered = false;
            st.again = false;
        } else {
            if st.running {
                // (The catch-up: a pass still being made looked before this present: made again.
                // Without it that pass is this frame's.)
                st.again |= catch_up_on();
            } else {
                st.asked = true;
            }
            st.covered = true;
        }
        unsent
    };
    WORK.notify_one();
    if let Some(list) = unsent {
        drop_unsent(list);
    }
}

/// Whether the frame's pass is still to be sent (or made at the submission after it failed).
fn wanted(st: &State) -> bool {
    st.failed || ((st.covered || order()) && (st.ready.is_some() || st.running || st.asked))
}

/// `LARP_EXEC_BATCH`: whether [`before`] would put a pass's list ahead of `lists` (nothing waited for or
/// taken).
pub(crate) fn wants(lists: &[This]) -> bool {
    if !on() && !order() {
        return false;
    }
    if !wanted(&state()) {
        return false;
    }
    lists.iter().flat_map(|&l| crate::list::host_lists_of(l)).any(|h| h.used(ASKED))
}

/// Called before submitting `lists`: if any list asked for heap buffers and our
/// frame pass hasn't been sent yet, waits for the pass to finish and returns its
/// host list to submit immediately ahead of `lists` (caught up and closed here).
pub(crate) fn before(lists: &[This]) -> Option<Detached> {
    if !on() && !order() {
        return None;
    }
    if !wanted(&state()) {
        return None;
    }
    if !lists.iter().flat_map(|&l| crate::list::host_lists_of(l)).any(|h| h.used(ASKED)) {
        return None;
    }
    let mut st = state();
    if st.running || st.asked {
        let began = Instant::now();
        while st.running || st.asked {
            st = MADE
                .wait_timeout(st, std::time::Duration::from_millis(20))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let us = began.elapsed().as_micros() as u64;
        STATS[STOOD].fetch_add(1, Relaxed);
        STATS[STOOD_US].fetch_add(us, Relaxed);
        STATS[STOOD_MOST].fetch_max(us, Relaxed);
    }
    let list = st.ready.take();
    let failed = list.is_none() && std::mem::take(&mut st.failed);
    let heap = if order() { 0 } else { hold(st.heap) };
    drop(st);
    if order() {
        // (`LARP_HEAP_AHEAD=order`: made inline and closed already.)
        if list.is_some() {
            STATS[SENT].fetch_add(1, Relaxed);
        }
        return list;
    }
    let list = match list {
        Some(list) => {
            catch_up_at_submit(heap, &list);
            Some(list)
        }
        // The pass failed after lists counted on it: made here, sent before them.
        None if failed => make(heap as This),
        None => None,
    };
    let_go(heap);
    if let Some(list) = &list {
        list.host().close();
        STATS[SENT].fetch_add(1, Relaxed);
    }
    list
}

/// Logs per-frame heap-ahead stats at debug level.
pub(crate) fn report(frames: f64) {
    if (!on() && !order()) || frames <= 0.0 || !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    let v: Vec<f64> = STATS.iter().map(|a| a.swap(0, Relaxed) as f64).collect();
    tracing::debug!(
        "heap ahead (LARP_HEAP_AHEAD) per frame: {:.2} passes ({:.2} ms each), {:.2} sent ahead, {:.2} dropped; \
         submit stood {:.2}x ({:.2} ms avg, {:.1} ms max); served={:.1} inline={:.1}",
        v[PASSES] / frames,
        if v[PASSES] > 0.0 { v[PASS_US] / 1000.0 / v[PASSES] } else { 0.0 },
        v[SENT] / frames,
        v[DROPPED] / frames,
        v[STOOD] / frames,
        v[STOOD_US] / 1000.0 / frames,
        v[STOOD_MOST] / 1000.0,
        v[SERVED] / frames,
        v[INSIDE] / frames,
    );
}

/// The catch-up's line (info, with the 5 s report): slots made since the pass's look a frame, and where.
pub(crate) fn catch_up_line(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let [caught, record, submit, left] = [CAUGHT, AT_RECORD, AT_SUBMIT, LEFT].map(|i| STATS[i].swap(0, Relaxed) as f64);
    tracing::info!(
        "heap ahead catch-up: {:.1} slots a frame made after the pass's look; catch-ups {:.2} a frame as lists \
         were recorded, {:.2} at the pass's submission; {:.2} left for the submission as a pass held the picks",
        caught / frames,
        record / frames,
        submit / frames,
        left / frames,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_exe_defaults_heap_ahead_to_off() {
        assert_eq!(parse_mode(None), Mode::Off);
        assert_eq!(parse_mode(Some("")), Mode::Off);
        assert_eq!(parse_mode(Some("   ")), Mode::Off);
        assert_eq!(parse_mode(Some("0")), Mode::Off);
        assert_eq!(parse_mode(Some("1")), Mode::Ahead);
        assert_eq!(parse_mode(Some("on")), Mode::Ahead);
        assert_eq!(parse_mode(Some("order")), Mode::Order);
        assert_eq!(parse_mode(Some("bogus")), Mode::Off);
    }
}
