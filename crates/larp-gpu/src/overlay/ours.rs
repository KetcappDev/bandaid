//! `LARP_OVERLAY_OURS=1` (off by default): the alternative performance panel, in place of the default one
//! (`super::perf`), with its own rows, wording, colours and layout (the glue to the layer is marked "port"). With
//! the switch unset nothing here runs: `super::perf` reads [`on`] (a `OnceLock`) and goes on as before.
//!
//! The performance panel, in the output's top left corner
//! ([`super::show_in_corner`]): the title's frame rate and frame time over
//! the last second (with the rate frame generation presents at, while it
//! runs, in brackets after the title's) and a graph of the last frames'
//! times, the same pair
//! for the slowest hundredth and thousandth of the last minute's frames and
//! for its longest frame, how busy the card is and what a frame copies, the
//! process's and the card's memory (the card's as use / the limit of the
//! kept textures / budget), what of the card's memory each of the layer's
//! pools holds (`crate::hostmem`), and the host pipelines made and being
//! made. Toggled with F9 (`larp_hle`'s
//! gameinput), shown from the start with `LARP_PERF_OVERLAY=1`. The
//! settings menu, in the middle, shows beside it.
//!
//! Hidden, a present reads one atomic here. Shown, each of the title's
//! frames at the host's present notes its time ([`frame`]), and four times a
//! second the panel is made anew from counts kept elsewhere: atomics, the
//! frame line's per-second figures ([`second`]) and the system's memory
//! queries; no lock of the submission path is taken.
//!
//! With `LARP_MENU=egui` the panel is drawn in the menu's style with egui ([`menu`]), as in the hooks
//! build; else as the overlay's text panel (`super::copy`).

pub(crate) mod look;
pub(crate) mod menu;
mod mark;
pub(crate) mod sides;
mod slow;
pub(crate) mod bench;

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// Port: whether `LARP_OVERLAY_OURS=1` is set (read once). Every entry of this module from the rest of the tree
/// asks this first.
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_OVERLAY_OURS").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("overlay: the alternative performance panel in place of the default one (LARP_OVERLAY_OURS=1)");
        }
        on
    })
}

/// Port: this thread is of the render side ([`sides::told`]), with the switch on: told at a translating thread's
/// start, a list's reset and an execute, and where the render phases begin.
#[inline]
pub(crate) fn told() {
    if on() {
        sides::told();
    }
}

/// Port: whether the panel shows (for the settings menu, `super::perf::size`).
pub(crate) fn shown() -> bool {
    shown_at(toggles())
}

/// The steps F9 goes through: hidden and shown; with the oplite look (`LARP_MENU_LOOK=oplite`, `menu::look`)
/// hidden, whole and compact.
fn states() -> u32 {
    if menu::look() { 3 } else { 2 }
}

/// Whether the panel shows at `toggles` presses.
fn shown_at(toggles: u32) -> bool {
    toggles % states() != 0
}

/// With the oplite look: whether the panel at `toggles` presses is its compact one: the rate and the
/// rings (F9 once the compact panel, twice the whole one, a third time off).
pub(crate) fn compact_at(toggles: u32) -> bool {
    states() == 3 && toggles % 3 == 1
}

/// Port: shows or hides the panel (the layer's settings menu, `super::perf::set_size`), as F9 would.
pub(crate) fn set_shown(show: bool) {
    // With the oplite look, hiding the whole panel steps through the compact one: two presses at most.
    for _ in 0..states() {
        if shown() == show {
            break;
        }
        toggle();
    }
}

/// Toggles of the panel so far, odd while it shows; [`UNREAD`] until the
/// environment was read.
static TOGGLES: AtomicU32 = AtomicU32::new(UNREAD);
const UNREAD: u32 = u32::MAX;

/// [`TOGGLES`], read from the environment the first time.
fn toggles() -> u32 {
    let t = TOGGLES.load(Ordering::Acquire);
    if t != UNREAD {
        return t;
    }
    let on = std::env::var("LARP_PERF_OVERLAY").is_ok_and(|v| !matches!(v.trim(), "" | "0"));
    // The oplite look: `mini`, `small` or `compact` its compact panel.
    let compact = menu::look()
        && std::env::var("LARP_PERF_OVERLAY")
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "mini" | "small" | "compact"));
    let _ = TOGGLES.compare_exchange(UNREAD, if compact { 1 } else if on && states() == 3 { 2 } else { u32::from(on) }, Ordering::AcqRel, Ordering::Acquire);
    TOGGLES.load(Ordering::Acquire)
}

/// Shows the panel if it is hidden, hides it if it shows.
pub fn toggle() {
    toggles();
    // Under the sampler's lock, so that a panel being made as it is hidden
    // is not shown after.
    let _sampler = sampler::lock();
    if !shown_at(TOGGLES.fetch_add(1, Ordering::AcqRel).wrapping_add(1)) {
        super::hide_corner();
    }
}

/// Swap chain presents so far, on either path (the title's frames, and
/// frame generation's own with them).
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// Frames shown by a present beyond the one it was given: those Streamline's
/// frame generation adds to it (`crate::skodar`).
pub(crate) fn presented_more(n: u64) {
    PRESENTS.fetch_add(n, Ordering::Relaxed);
}

/// A swap chain present was made.
pub(crate) fn presented() {
    PRESENTS.fetch_add(1, Ordering::Relaxed);
}

/// The frame line's figures of its last second, as f32 bits (NaN before
/// the first): the card's busy share in percent, and the megabytes of title
/// memory a frame copied.
static BUSY: AtomicU32 = AtomicU32::new(u32::MAX);
static COPIED: AtomicU32 = AtomicU32::new(u32::MAX);
/// The frame line's clock of the card, per frame of its last second, as f32
/// bits (NaN before the first): the card's time (the frame's less the card's
/// idle), the processor's (the frame's less the submitting thread's wait for
/// the card), and the card's idle time (nothing of ours queued).
static GPU_MS: AtomicU32 = AtomicU32::new(u32::MAX);
static CPU_MS: AtomicU32 = AtomicU32::new(u32::MAX);
/// The submitting thread's wait for the card a frame, as f32 bits (NaN before the first): the oplite look judges
/// the bound by it (`look`).
static STOOD_MS: AtomicU32 = AtomicU32::new(u32::MAX);
/// The title's update ticks since the last frame line: microseconds in all, count (`update_tick`).
static TICKS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// One tick of the title's update took `us` microseconds.
pub(crate) fn update_tick(us: u64) {
    TICKS[0].fetch_add(us, Ordering::Relaxed);
    TICKS[1].fetch_add(1, Ordering::Relaxed);
    // The oplite look, the F8 window: the last tick, for each frame's processor side, `render_presented`.
    if menu::look() {
        LAST_TICK_US.store(us, Ordering::Relaxed);
    }
}

/// The oplite look (`LARP_MENU_LOOK=oplite`, the F8 window, `look::cores_view`): the title's last
/// update tick, microseconds; each frame's processor side (the longer of that tick and the frame's render side, as
/// the panel's "CPU" figure takes the two, but a frame at a time) in a ring of the last frames, each with the number
/// of the processors' load measurement under way as it ended ([`CORE_SEQ`]); and the last measurements of each
/// logical processor's load with their numbers ([`core_loads`]).
static LAST_TICK_US: AtomicU64 = AtomicU64::new(0);
const CPU_RING: usize = 256;
static CPU_FRAMES: [AtomicU64; CPU_RING] = [const { AtomicU64::new(0) }; CPU_RING];
static CPU_WRITTEN: AtomicU64 = AtomicU64::new(0);
static CORE_SEQ: AtomicU32 = AtomicU32::new(0);
static CORE_HISTORY: std::sync::Mutex<std::collections::VecDeque<(u32, Vec<f32>)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
/// The measurements kept: twelve seconds of them.
const CORE_HISTORY_LEN: usize = 24;
static IDLE_MS: AtomicU32 = AtomicU32::new(u32::MAX);
/// The processor line's two parts a frame, as f32 bits (NaN while none is told): the title's update tick and the
/// render side (`render_begins` to the frame's last submission returned).
static UPDATE_MS: AtomicU32 = AtomicU32::new(u32::MAX);
static RENDER_MS: AtomicU32 = AtomicU32::new(u32::MAX);
/// The render side's frames since the last frame line: microseconds in all, count.
static RENDERS: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];
/// When the frame's recording began and when the title's last submission of it returned, in [`render_clock`]'s
/// nanoseconds; 0 for none since the present before.
static RENDER_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SENT_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Nanoseconds since the first look at the clock here, never 0.
fn render_clock() -> u64 {
    static FIRST: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    FIRST.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64 + 1
}

/// The title's render thread begins to run a frame's phases (the first call since the present before counts).
pub(crate) fn render_begins() {
    sides::told();
    if RENDER_AT.load(Ordering::Relaxed) == 0 {
        RENDER_AT.store(render_clock(), Ordering::Relaxed);
    }
}

/// A submission of the title's returned (its lists translated and handed on).
pub(crate) fn submitted() {
    if RENDER_AT.load(Ordering::Relaxed) != 0 {
        SENT_AT.store(render_clock(), Ordering::Relaxed);
    }
}

/// The title presents: the frame's render side ran from its phases' beginning to its last submission's return.
pub(crate) fn render_presented() {
    let (began, sent) = (RENDER_AT.swap(0, Ordering::Relaxed), SENT_AT.swap(0, Ordering::Relaxed));
    if began != 0 && sent > began {
        RENDERS[0].fetch_add((sent - began) / 1000, Ordering::Relaxed);
        RENDERS[1].fetch_add(1, Ordering::Relaxed);
        // The oplite look, the F8 window: this frame's processor side, `LAST_TICK_US`.
        if menu::look() {
            let render_ms = (sent - began) as f32 / 1e6;
            let cpu = render_ms.max(LAST_TICK_US.load(Ordering::Relaxed) as f32 / 1000.0);
            let n = CPU_WRITTEN.load(Ordering::Relaxed);
            CPU_FRAMES[n as usize % CPU_RING]
                .store(u64::from(cpu.to_bits()) | u64::from(CORE_SEQ.load(Ordering::Relaxed)) << 32, Ordering::Relaxed);
            CPU_WRITTEN.store(n + 1, Ordering::Release);
        }
    }
}

/// Dropped at the end of a submission of the title's ([`submitted`]).
pub(crate) struct Submitting;

impl Drop for Submitting {
    fn drop(&mut self) {
        submitted();
    }
}

/// The frame line's figures of the second just counted (`host`'s meter):
/// also the frame's time and, per frame, the card's idle time and the
/// submitting thread's wait for the card, all in milliseconds.
pub(crate) fn second(busy_percent: f64, copied_mb: f64, frame_ms: f64, idle_ms: f64, stood_ms: f64) {
    BUSY.store((busy_percent as f32).to_bits(), Ordering::Relaxed);
    COPIED.store((copied_mb as f32).to_bits(), Ordering::Relaxed);
    if frame_ms > 0.0 {
        let idle = idle_ms.clamp(0.0, frame_ms);
        GPU_MS.store(((frame_ms - idle) as f32).to_bits(), Ordering::Relaxed);
        // The processor's own frame: the longer of its two sides, which run beside each other: the title's update
        // tick (the driver's low-latency sleep, which stands for the card, lies outside it) and the render side
        // (from the render thread's phases to the frame's last submission). Each has a line of its own. Where
        // neither is told (menus, another build): the frame without the submitting thread's wait for the card.
        let [us, n] = [0, 1].map(|i| TICKS[i].swap(0, Ordering::Relaxed));
        let [render_us, renders] = [0, 1].map(|i| RENDERS[i].swap(0, Ordering::Relaxed));
        let a_frame = |us: u64, n: u64| if n > 0 { (us as f64 / n as f64 / 1000.0).min(frame_ms) } else { f64::NAN };
        let (update, render) = (a_frame(us, n), a_frame(render_us, renders));
        // (`f64::max` gives the other where one is not a number.)
        let cpu = if n > 0 || renders > 0 { update.max(render) } else { frame_ms - stood_ms.clamp(0.0, frame_ms) };
        UPDATE_MS.store((update as f32).to_bits(), Ordering::Relaxed);
        RENDER_MS.store((render as f32).to_bits(), Ordering::Relaxed);
        CPU_MS.store((cpu as f32).to_bits(), Ordering::Relaxed);
        IDLE_MS.store((idle as f32).to_bits(), Ordering::Relaxed);
        STOOD_MS.store((stood_ms.clamp(0.0, frame_ms) as f32).to_bits(), Ordering::Relaxed);
    }
}

/// The process's processor time over the last half second or more, as a share of all the PC's processors in percent
/// (f32 bits, NaN before the second sample), and the sample it was measured from (when, processor time in 100 ns).
static CPU_SHARE: AtomicU32 = AtomicU32::new(u32::MAX);
/// (Port, the cores window: the frame's mean time over the last second as the panel last made it, f32 bits.)
pub(crate) static FRAME_MS: AtomicU32 = AtomicU32::new(u32::MAX);
static CPU_SAMPLE: std::sync::Mutex<Option<(std::time::Instant, u64)>> = std::sync::Mutex::new(None);

/// [`CPU_SHARE`], measured again when half a second has passed since its sample.
fn cpu_share() -> f32 {
    use windows_sys::Win32::Foundation::FILETIME;
    let now = std::time::Instant::now();
    let mut sample = CPU_SAMPLE.lock().unwrap_or_else(|e| e.into_inner());
    if sample.is_none_or(|(at, _)| now.duration_since(at).as_millis() >= 500) {
        let mut times = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
        let [created, exited, kernel, user] = &mut times;
        // SAFETY: a plain query of our own process.
        let ok = unsafe {
            windows_sys::Win32::System::Threading::GetProcessTimes(
                windows_sys::Win32::System::Threading::GetCurrentProcess(),
                created,
                exited,
                kernel,
                user,
            )
        } != 0;
        if ok {
            let v = |f: &FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
            let busy = v(&times[2]) + v(&times[3]);
            if let Some((at, before)) = *sample {
                let processors = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
                let wall = now.duration_since(at).as_secs_f64() * 1e7 * processors;
                let share = (busy.saturating_sub(before) as f64 / wall * 100.0).clamp(0.0, 100.0);
                CPU_SHARE.store((share as f32).to_bits(), Ordering::Relaxed);
            }
            *sample = Some((now, busy));
        }
    }
    f32::from_bits(CPU_SHARE.load(Ordering::Relaxed))
}

// (Port: `sides` declares the same function with a byte buffer.)
#[allow(clashing_extern_declarations)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, info: *mut u64, len: u32, returned: *mut u32) -> i32;
}

/// The PC's logical processors (the first 64): when they were last read, each one's idle and whole time then
/// (100 ns), and each one's busy share between the two reads before, in percent.
struct CoreLoads {
    at: Option<std::time::Instant>,
    before: Vec<[u64; 2]>,
    busy: Vec<f32>,
}
static CORE_LOADS: std::sync::Mutex<CoreLoads> = std::sync::Mutex::new(CoreLoads { at: None, before: Vec::new(), busy: Vec::new() });

/// How busy each logical processor of the PC was over the last half second or more, in percent, whatever ran on
/// it (empty before the second read, or where the system does not tell). A plain read of the system's counters.
fn core_loads() -> Vec<f32> {
    // A processor's entry: idle, kernel (with idle) and user time, two more times and a count: six quadwords.
    const ENTRY: usize = 6;
    let now = std::time::Instant::now();
    let mut held = CORE_LOADS.lock().unwrap_or_else(|e| e.into_inner());
    if held.at.is_none_or(|at| now.duration_since(at).as_millis() >= 500) {
        let mut words = [0u64; ENTRY * 64];
        let mut returned = 0u32;
        // SAFETY: the buffer is ours, its length in bytes passed; class 8 is the processors' times.
        let status = unsafe { NtQuerySystemInformation(8, words.as_mut_ptr(), (words.len() * 8) as u32, &mut returned) };
        held.at = Some(now);
        if status == 0 {
            let n = (returned as usize / (ENTRY * 8)).min(64);
            let times: Vec<[u64; 2]> = (0..n).map(|p| [words[p * ENTRY], words[p * ENTRY + 1] + words[p * ENTRY + 2]]).collect();
            if held.before.len() == n {
                held.busy = times
                    .iter()
                    .zip(&held.before)
                    .map(|(t, b)| {
                        let all = t[1].saturating_sub(b[1]);
                        if all == 0 { 0.0 } else { (1.0 - t[0].saturating_sub(b[0]) as f32 / all as f32).clamp(0.0, 1.0) * 100.0 }
                    })
                    .collect();
                // The oplite look, the F8 window: the measurement kept with its number; the frames that ended while it
                // was under way carry the number before it, `render_presented`.
                if menu::look() {
                    let seq = CORE_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
                    let mut history = CORE_HISTORY.lock().unwrap_or_else(|e| e.into_inner());
                    history.push_back((seq, held.busy.clone()));
                    while history.len() > CORE_HISTORY_LEN {
                        history.pop_front();
                    }
                }
            }
            held.before = times;
        }
    }
    held.busy.clone()
}

pub(crate) use sampler::{frame, refresh};

mod sampler {
    use std::collections::VecDeque;
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use super::super::{Band, Panel, Row, Span, Tone};
    use crate::hostmem::{Place, Pool};
    use super::{BUSY, COPIED, CPU_MS, GPU_MS, IDLE_MS, Ordering, PRESENTS, RENDER_MS, TOGGLES, UPDATE_MS, core_loads, cpu_share, toggles};

    /// The panel's width in characters. The graph has a bar for each three
    /// pixels of it before scaling ([`GRAPH`] frames).
    const COLUMNS: u16 = 34;
    const GRAPH: usize = COLUMNS as usize * 4;
    /// An efficient core's bar among the cores'.
    const SLOW_CORE: [u8; 3] = [150, 132, 220];
    /// A section's mark, the frame's three parts, and what the frame waits on.
    const ACCENT: [u8; 3] = [236, 96, 170];
    const UPDATE_LANE: [u8; 3] = [110, 200, 255];
    const RENDER_LANE: [u8; 3] = [150, 220, 170];
    const CARD_LANE: [u8; 3] = [170, 150, 240];
    const LIMIT: [u8; 3] = [244, 190, 60];
    /// The part of a side's time its threads stood ready with no free processor.
    const HELD: [u8; 3] = [240, 96, 96];
    /// How often the panel is made anew.
    const REFRESH: Duration = Duration::from_millis(250);
    /// The frames the rate and the time are of: the last second's.
    const RATE_OVER_MS: f32 = 1000.0;
    /// The frames the lows and the longest frame are of: the last minute's.
    const LOWS_OVER_MS: f32 = 60_000.0;
    /// The lows have a figure from this many frames on.
    const LOWS_LEAST: usize = 100;
    /// The samples of the presents' count the presented rate is over (the
    /// last second's, at [`REFRESH`]).
    const PRESENT_SAMPLES: usize = 5;

    /// What the panel is made from, kept while it shows.
    pub(super) struct Sampler {
        /// The [`TOGGLES`] it was started at: shown again, it starts anew.
        toggles: u32,
        last: Instant,
        /// The last frames' times, milliseconds, oldest first.
        times: VecDeque<f32>,
        /// The times of the last [`LOWS_OVER_MS`] of frames, oldest first,
        /// and their sum.
        minute: VecDeque<f32>,
        minute_ms: f32,
        refreshed: Option<Instant>,
        /// The presents' count at the last refreshes, oldest first.
        presents: VecDeque<(Instant, u64)>,
    }

    static SAMPLER: Mutex<Option<Sampler>> = Mutex::new(None);

    pub(super) fn lock() -> MutexGuard<'static, Option<Sampler>> {
        SAMPLER.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One of the title's frames reached the host's present (on either
    /// path).
    pub(crate) fn frame() {
        // F5 marks a moment in the log, `super::mark`; always on, a key read every 20 ms.
        super::mark::frame();
        // Why the frame got slower (`LARP_SLOW_WATCH=1`): the frame counted, `super::slow`.
        super::slow::frame();
        // The F10 menu's one-minute benchmark: the frame's time, while it records, `super::bench`.
        super::bench::frame();
        // The oplite look: F8 and its window of the logical processors, whatever F9 shows, `super::look`.
        if super::menu::look() {
            super::look::cores_frame();
        }
        if !super::shown_at(toggles()) {
            return;
        }
        let mut held = lock();
        let t = TOGGLES.load(Ordering::Acquire);
        if !super::shown_at(t) {
            return;
        }
        let now = Instant::now();
        if held.as_ref().is_none_or(|s| s.toggles != t) {
            *held = Some(Sampler {
                toggles: t,
                last: now,
                times: VecDeque::with_capacity(GRAPH + 1),
                minute: VecDeque::new(),
                minute_ms: 0.0,
                refreshed: None,
                presents: VecDeque::with_capacity(PRESENT_SAMPLES + 1),
            });
        }
        let s = held.as_mut().expect("made above");
        if s.refreshed.is_some() {
            let ms = now.duration_since(s.last).as_secs_f32() * 1000.0;
            s.times.push_back(ms);
            if s.times.len() > GRAPH {
                s.times.pop_front();
            }
            s.minute.push_back(ms);
            s.minute_ms += ms;
            while s.minute.len() > 1 && s.minute_ms - s.minute[0] >= LOWS_OVER_MS {
                s.minute_ms -= s.minute.pop_front().unwrap_or(0.0);
            }
        }
        s.last = now;
        if s.refreshed.is_some_and(|at| now.duration_since(at) < REFRESH) {
            return;
        }
        s.refreshed = Some(now);
        s.presents.push_back((now, PRESENTS.load(Ordering::Relaxed)));
        if s.presents.len() > PRESENT_SAMPLES {
            s.presents.pop_front();
        }
        // `LARP_OVERLAY_THREAD=1`: made on the overlay's thread, not on
        // the present's.
        if super::super::on_thread() {
            DUE.store(true, Ordering::Release);
            drop(held);
            super::super::wake_drawer();
            return;
        }
        {
            static FIRST: std::sync::Once = std::sync::Once::new();
            FIRST.call_once(|| tracing::info!("overlay (ours): the first panel is made (at the present)"));
        }
        s.look();
        super::super::show_in_corner(s.panel());
    }

    fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
        Span {
            column,
            text: text.into(),
            tone,
        }
    }

    /// A span that ends at the panel's right edge.
    fn right(text: impl Into<String>, tone: Tone) -> Span {
        let text = text.into();
        span(COLUMNS.saturating_sub(text.chars().count() as u16), text, tone)
    }

    /// A row of a label at the left and its value at the right.
    fn line(label: &str, value: impl Into<String>, tone: Tone) -> Row {
        Row {
            band: Band::Plain,
            spans: vec![span(0, label, Tone::Dim), right(value, tone)],
        }
    }

    /// A frame time as the rate it makes and itself, in the columns every
    /// such row shares: "<rate> fps  <time> ms", the time with a decimal
    /// under 100 ms.
    fn rate_and_time(ms: f32) -> String {
        let time = if ms < 99.95 { format!("{ms:.1}") } else { format!("{ms:.0}") };
        format!("{:>3.0} fps {time:>6} ms", 1000.0 / ms.max(0.001))
    }

    fn gb(bytes: u64) -> f64 {
        bytes as f64 / f64::from(1u32 << 30)
    }

    /// A size as the pools' rows give it: GB with a decimal from 1 GB on,
    /// else MB.
    fn size(bytes: u64) -> String {
        if bytes >= 1 << 30 { format!("{:.1} GB", gb(bytes)) } else { format!("{} MB", bytes >> 20) }
    }

    /// A pool's colour, distinct from the others' on the panel's dark
    /// ground.
    fn colour(pool: Pool) -> [u8; 3] {
        match pool {
            Pool::Streamed => [86, 156, 255],
            Pool::Textures => [255, 146, 72],
            Pool::Copies => [96, 206, 124],
            Pool::FedHeap => [236, 206, 76],
            Pool::Geometry => [184, 124, 255],
            Pool::RayTracing => [255, 98, 124],
            Pool::Bind => [80, 214, 214],
            Pool::FrameGen => [244, 124, 206],
            Pool::Sharpen => [140, 232, 176],
            Pool::Upload => [168, 196, 92],
            Pool::ReadBack => [204, 164, 126],
            Pool::Diagnostics => [164, 164, 196],
            Pool::AliasPool => [226, 232, 120],
        }
    }

    /// The rate frame generation presents at, in the head.
    const GENERATED: [u8; 3] = [132, 204, 148];

    /// The card's and the processor's busy bars, in larp's blue as the frame bars.
    const BUSY_BAR: [u8; 3] = [146, 210, 255];

    /// The free space of the layer's heaps, what is under [`ROW_LEAST`]
    /// together, and the card's memory no pool names.
    const FREE: [u8; 3] = [112, 132, 162];
    const OTHER: [u8; 3] = [136, 140, 150];
    const UNNAMED: [u8; 3] = [84, 92, 110];

    /// A pool with less than this on the card has no row of its own.
    const ROW_LEAST: u64 = 64 << 20;

    /// The card's memory by the layer's pools, under the `VRAM` row: a bar
    /// of the pools and the free space of the layer's heaps stacked,
    /// largest first, and the memory no pool names after them, on a scale
    /// whose whole width is the larger of `budget` and `used` (or of what
    /// the pools hold), with a mark at the budget; then, largest first, a
    /// row for each of these of [`ROW_LEAST`] or more, its name in its
    /// colour and its size, with a bar of its share of the same scale
    /// under it; the smaller ones, whatever they are, in one row.
    fn memory(rows: &mut Vec<Row>, budget: u64, used: u64) {
        let a = crate::hostmem::now();
        let mut parts: Vec<(&str, u64, [u8; 3])> =
            a.largest(Place::Card).into_iter().map(|(p, bytes)| (p.name(), bytes, colour(p))).collect();
        if a.free[Place::Card as usize] > 0 {
            parts.push(("heaps' free space", a.free[Place::Card as usize], FREE));
        }
        parts.sort_by_key(|&(_, bytes, _)| std::cmp::Reverse(bytes));
        let named = a.total(Place::Card);
        let unnamed = used.saturating_sub(named);
        let scale = budget.max(used).max(named).max(1);
        let share = |bytes: u64| (u128::from(bytes) * u128::from(u16::MAX) / u128::from(scale)) as u16;
        let meter = |parts: Vec<(u16, [u8; 3])>, mark: Option<u16>, thick: u8| Row {
            band: Band::Meter { parts, mark, thick },
            spans: Vec::new(),
        };
        let stacked = parts.iter().map(|&(_, bytes, c)| (share(bytes), c)).chain([(share(unnamed), UNNAMED)]).collect();
        rows.push(meter(stacked, Some(share(budget)), 4));
        if unnamed > 0 {
            let at = parts.iter().position(|p| p.1 < unnamed).unwrap_or(parts.len());
            parts.insert(at, ("named by no pool", unnamed, UNNAMED));
        }
        let small: u64 = parts.iter().filter(|p| p.1 < ROW_LEAST).map(|p| p.1).sum();
        parts.retain(|p| p.1 >= ROW_LEAST);
        if small > 0 {
            parts.push(("the smaller ones", small, OTHER));
        }
        for (name, bytes, c) in parts {
            // The remainder's name in the panel's dim tone: its colour is
            // dimmer, as its bar's place is.
            let tone = if c == UNNAMED { Tone::Dim } else { Tone::Rgb(c) };
            let spans = vec![span(0, name, tone), right(size(bytes), Tone::Text)];
            rows.push(Row { band: Band::Plain, spans });
            rows.push(meter(vec![(share(bytes), c)], None, 2));
        }
    }

    /// `LARP_OVERLAY_THREAD=1`: a refresh [`frame`] left to the
    /// overlay's thread ([`refresh`]).
    static DUE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// On the overlay's thread (`super::super::drawer`): the panel made anew
    /// if [`frame`] found it due, under the sampler's lock (so a panel made
    /// as it is hidden is not shown after, as in [`frame`]).
    pub(crate) fn refresh() {
        if !DUE.swap(false, Ordering::AcqRel) {
            return;
        }
        let held = lock();
        if !super::shown_at(TOGGLES.load(Ordering::Acquire)) {
            return;
        }
        if let Some(s) = held.as_ref() {
            s.look();
            super::super::show_in_corner(s.panel());
        }
    }

    impl Sampler {
        /// With the oplite look (`LARP_MENU_LOOK=oplite`), its panel's figures made anew and kept for the present
        /// (`super::menu`).
        fn look(&self) {
            if super::menu::look() {
                let view = super::look::view(&self.minute, &self.presents, super::compact_at(self.toggles));
                super::menu::set_look_perf(larp_egui::look::Perf::new(&view));
            }
        }

        fn panel(&self) -> Panel {
            // The title's frames: the last second's rate, large, and its
            // frame time; after the rate, in brackets, what the swap chain
            // was given while frame generation runs.
            let each = crate::dlssfg::generated_each();
            let shown = match (self.presents.front(), self.presents.back()) {
                (Some(&(t0, c0)), Some(&(t1, c1))) if each > 0 && t1 > t0 => {
                    Some((c1 - c0) as f64 / t1.duration_since(t0).as_secs_f64())
                }
                _ => None,
            };
            let (mut n, mut sum) = (0u32, 0.0f32);
            for &ms in self.times.iter().rev() {
                if sum >= RATE_OVER_MS {
                    break;
                }
                (n, sum) = (n + 1, sum + ms);
            }
            let mut head = Vec::new();
            if n > 0 {
                let rate = format!("{:.0}", n as f32 * 1000.0 / sum);
                let mut after = rate.chars().count() as u16 * 2 + 1;
                head.push(span(0, rate, Tone::Heading));
                if let Some(shown) = shown {
                    let shown = format!("({shown:.0})");
                    let width = shown.chars().count() as u16;
                    head.push(span(after, shown, Tone::Rgb(GENERATED)));
                    after += width + 1;
                }
                head.push(span(after, "fps", Tone::Dim));
                head.push(right(format!("{:.1} ms", sum / n as f32), Tone::Value));
            } else {
                head.push(span(0, "-", Tone::Dim));
                head.push(span(3, "fps", Tone::Dim));
            }
            let mut rows = vec![Row { band: Band::Head, spans: head }];
            // The frames' times, a bar each, the top of the graph the
            // longest (at least 33.3 ms, a frame at 30 fps); one more than
            // half again as long as the median is a hitch.
            let longest = self.times.iter().copied().fold(0.0f32, f32::max);
            let mut sorted: Vec<f32> = self.times.iter().copied().collect();
            sorted.sort_by(f32::total_cmp);
            let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
            let top = longest.max(1000.0 / 30.0);
            let bars = self
                .times
                .iter()
                .map(|&ms| {
                    let tone = if ms > 1.5 * median { Tone::Fixed } else { Tone::Value };
                    ((ms / top * 255.0).clamp(0.0, 255.0) as u8, tone)
                })
                .collect();
            rows.push(Row {
                band: Band::Bars(bars),
                spans: Vec::new(),
            });
            // The last minute's frames: the slowest hundredth and the
            // slowest thousandth of them, each as the mean of those
            // frames' times (at least one frame), and the longest.
            let mut slowest: Vec<f32> = self.minute.iter().copied().collect();
            slowest.sort_by(|a, b| b.total_cmp(a));
            let low = |share: f32| {
                let k = ((slowest.len() as f32 * share).ceil() as usize).max(1);
                slowest[..k].iter().sum::<f32>() / k as f32
            };
            if slowest.len() >= LOWS_LEAST {
                rows.push(line("1% low", rate_and_time(low(0.01)), Tone::Value));
                rows.push(line("0.1% low", rate_and_time(low(0.001)), Tone::Value));
                rows.push(line("longest", rate_and_time(slowest[0]), Tone::Dim));
            } else {
                for label in ["1% low", "0.1% low", "longest"] {
                    rows.push(line(label, "-", Tone::Dim));
                }
            }
            // The frame's parts, always shown (a dash where a part is not told, as in menus): the title's update, the
            // render side and the card, each with a bar on one scale (the frame's time, or the longest part), the one
            // the frame waits on named above them and drawn in the limit's colour; then the way of one frame through
            // the three, end to end.
            let [busy, copied] = [&BUSY, &COPIED].map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
            let [cpu, gpu, idle] = [&CPU_MS, &GPU_MS, &IDLE_MS].map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
            let [update, render] = [&UPDATE_MS, &RENDER_MS].map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
            let ms = |v: f32| if v.is_nan() { "-".to_owned() } else { format!("{v:.1} ms") };
            let percent = |v: f32| if v.is_nan() { "-".to_owned() } else { format!("{v:.0}%") };
            let bar = |rows: &mut Vec<Row>, parts: Vec<(f32, [u8; 3])>, thick: u8| {
                let parts = parts
                    .into_iter()
                    .filter(|(share, _)| !share.is_nan())
                    .map(|(share, colour)| ((share.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16, colour))
                    .collect();
                rows.push(Row { band: Band::Meter { parts, mark: None, thick }, spans: Vec::new() });
            };
            let section = |rows: &mut Vec<Row>, name: &str, note: String| {
                rows.push(Row { band: Band::Rule, spans: Vec::new() });
                rows.push(Row {
                    band: Band::Plain,
                    spans: vec![span(0, "|", Tone::Rgb(ACCENT)), span(2, name, Tone::Heading), right(note, Tone::Dim)],
                });
            };
            let lanes = [("update", update, UPDATE_LANE), ("render", render, RENDER_LANE), ("card", gpu, CARD_LANE)];
            let limit = lanes.iter().filter(|l| !l.1.is_nan()).max_by(|a, b| a.1.total_cmp(&b.1)).map(|l| l.0);
            let (bound, bound_colour) = match limit {
                Some("card") => ("GPU-bound: the card", CARD_LANE),
                Some("update") => ("CPU-bound: update", LIMIT),
                Some("render") => ("CPU-bound: render", LIMIT),
                _ => ("bound by: -", UNNAMED),
            };
            let recent = self.times.iter().rev().take(30);
            let frame_ms = recent.clone().sum::<f32>() / recent.count().max(1) as f32;
            let scale = lanes.iter().map(|l| l.1).filter(|v| !v.is_nan()).fold(frame_ms, f32::max).max(1.0);
            section(&mut rows, "Frame", ms(frame_ms));
            rows.push(Row { band: Band::Plain, spans: vec![span(0, bound, Tone::Rgb(bound_colour))] });
            // The two processor sides' time split by what their threads did (`super::sides`: looks at the
            // threads' states while the panel shows): of the threads that wanted a processor, the share that
            // stood ready without one. That share of the side's time is drawn in `HELD` and named "no free
            // core"; the rest is work. An estimate: it takes the side's threads to be held up alike.
            let sides = super::sides::shares();
            let held_share = |side: usize| {
                sides.and_then(|s| {
                    let (running, ready) = (s[side][0], s[side][1]);
                    (running + ready > 0.05).then(|| ready / (running + ready))
                })
            };
            for (name, value, colour) in lanes {
                let limits = limit == Some(name);
                let colour = if limits { LIMIT } else { colour };
                let mut spans = vec![span(0, name, Tone::Rgb(colour))];
                if limits {
                    spans.push(span(8, "< limit", Tone::Rgb(LIMIT)));
                }
                spans.push(right(ms(value), if limits { Tone::Rgb(LIMIT) } else { Tone::Text }));
                rows.push(Row { band: Band::Plain, spans });
                let held = match name {
                    "update" => held_share(super::sides::UPDATE),
                    "render" => held_share(super::sides::RENDER),
                    _ => None,
                };
                match held.filter(|_| !value.is_nan()) {
                    Some(held) => {
                        bar(&mut rows, vec![(value * (1.0 - held) / scale, colour), (value * held / scale, HELD)], 4);
                        rows.push(Row {
                            band: Band::Plain,
                            spans: vec![
                                span(1, format!("work {:.1}", value * (1.0 - held)), Tone::Dim),
                                right(format!("no free core {:.1} ms", value * held), if held >= 0.1 { Tone::Rgb(HELD) } else { Tone::Dim }),
                            ],
                        });
                    }
                    None => bar(&mut rows, vec![(value / scale, colour)], 4),
                }
            }
            // (One frame's way: its update, then its recording and sending, then the card's work on it.)
            let chain: f32 = lanes.iter().map(|l| l.1).sum();
            rows.push(line("latency (sum)", ms(chain), Tone::Text));
            bar(&mut rows, lanes.iter().map(|&(_, value, colour)| (value / chain, colour)).collect(), 5);
            // The processor: the longer of its two sides a frame, the process's share of the whole PC and the PC's
            // own load, then each logical processor's (whatever runs on it): the efficient cores in a colour of
            // their own, a processor at 90 % or more in the limit's.
            let share = cpu_share();
            let loads = core_loads();
            let mean = |lower: Option<bool>| {
                let of: Vec<f32> = loads
                    .iter()
                    .enumerate()
                    .filter(|&(p, _)| lower.is_none_or(|lower| crate::front::lower_class(p) == lower))
                    .map(|(_, &l)| l)
                    .collect();
                if of.is_empty() { f32::NAN } else { of.iter().sum::<f32>() / of.len() as f32 }
            };
            section(&mut rows, "CPU", ms(cpu));
            // The frame's mean time over the last second, for the processor time a frame.
            let frame_ms = {
                let (mut n, mut sum) = (0u32, 0.0f32);
                for &t in self.times.iter().rev() {
                    if sum >= RATE_OVER_MS {
                        break;
                    }
                    (n, sum) = (n + 1, sum + t);
                }
                if n > 0 { sum / n as f32 } else { f32::NAN }
            };
            super::FRAME_MS.store(frame_ms.to_bits(), Ordering::Relaxed);
            // All the process's threads' processor time a frame (the share of the whole PC times its processors
            // times the frame), and that as processors kept busy.
            {
                let processors = std::thread::available_parallelism().map_or(1, |n| n.get()) as f32;
                let busy_cores = share / 100.0 * processors;
                let total = busy_cores * frame_ms;
                let text = if total.is_nan() { "-".to_owned() } else { format!("{total:.0} ms ({busy_cores:.1} cores)") };
                rows.push(line("all threads", text, Tone::Value));
            }
            for (name, value) in [("process", share), ("system", mean(None))] {
                rows.push(line(name, percent(value), Tone::Text));
                bar(&mut rows, vec![(value / 100.0, if value >= 90.0 { LIMIT } else { BUSY_BAR })], 3);
            }
            // Each side's threads on average: running, and ready with no free processor.
            if let Some(s) = sides {
                for (name, side) in [("update threads", super::sides::UPDATE), ("render threads", super::sides::RENDER)] {
                    let (running, ready) = (s[side][0], s[side][1]);
                    rows.push(line(name, format!("{running:.1} run {ready:.1} held"), if ready >= 0.1 * (running + ready) && ready >= 0.5 { Tone::Rgb(HELD) } else { Tone::Text }));
                    bar(&mut rows, vec![(running / loads.len().max(1) as f32, BUSY_BAR), (ready / loads.len().max(1) as f32, HELD)], 3);
                }
            }
            let (fast, slow) = (mean(Some(false)), mean(Some(true)));
            let kinds = if slow.is_nan() { String::new() } else { format!("fast {} slow {}", percent(fast), percent(slow)) };
            rows.push(line(&format!("cores {}", loads.len()), kinds, Tone::Text));
            if !loads.is_empty() {
                let slots = (GRAPH / loads.len()).max(1);
                let wide = slots.saturating_sub(1).max(1);
                let mut bars = Vec::with_capacity(GRAPH);
                for (p, &load) in loads.iter().enumerate() {
                    let tone = if load >= 90.0 {
                        Tone::Rgb(LIMIT)
                    } else if crate::front::lower_class(p) {
                        Tone::Rgb(SLOW_CORE)
                    } else {
                        Tone::Value
                    };
                    let tall = ((load / 100.0 * 255.0) as u8).max(10);
                    bars.extend(std::iter::repeat((tall, tone)).take(wide));
                    if slots >= 2 {
                        bars.push((0, Tone::Dim));
                    }
                }
                rows.push(Row { band: Band::Bars(bars), spans: Vec::new() });
                // Each logical processor's busy time a frame in ms, whatever ran on it, right under its own bar: its
                // load times the frame's mean time. Two rows, the even processors' numbers in the first and the odd
                // ones' in the second, so that neighbours' numbers do not run together.
                if !frame_ms.is_nan() {
                    for first in 0..2 {
                        let mut spans = Vec::new();
                        for p in (first..loads.len()).step_by(2) {
                            let load = loads[p];
                            let middle = (p * slots) as f32 + wide as f32 / 2.0;
                            let text = format!("{:.0}", load / 100.0 * frame_ms);
                            let half = text.chars().count() as f32 / 2.0;
                            let column = (middle / GRAPH as f32 * f32::from(COLUMNS) - half).round().max(0.0) as u16;
                            let tone = if load >= 90.0 {
                                Tone::Rgb(LIMIT)
                            } else if crate::front::lower_class(p) {
                                Tone::Rgb(SLOW_CORE)
                            } else {
                                Tone::Value
                            };
                            spans.push(span(column.min(COLUMNS.saturating_sub(text.chars().count() as u16)), text, tone));
                        }
                        rows.push(Row { band: Band::Plain, spans });
                    }
                }
            }
            // The card's last second, from the frame line: how busy it was, its time a frame and its idle time
            // (`host`'s clock of the card), and what a frame copied.
            section(&mut rows, "GPU", ms(gpu));
            rows.push(line("busy", percent(busy), Tone::Text));
            bar(&mut rows, vec![(busy / 100.0, if busy >= 95.0 { LIMIT } else { BUSY_BAR })], 3);
            rows.push(line("idle a frame", ms(idle), Tone::Text));
            rows.push(line("copied a frame", if copied.is_nan() { "-".to_owned() } else { format!("{copied:.0} MB") }, Tone::Text));
            section(&mut rows, "Memory", String::new());
            // Memory: the process's private memory in the PC's physical
            // memory (`crate::host::private_resident`); the card's own memory in
            // use, the target the layer aims to stay under
            // (`crate::cardmem`) and the budget, then that memory by the
            // layer's pools ([`memory`]); and the PC's memory shared with
            // the card once it is used.
            rows.push(line("RAM", format!("{:.1} GB", gb(crate::host::private_resident())), Tone::Value));
            if let Some(g) = crate::host::host().and_then(|h| h.video_memory_groups()) {
                let over = |group: [u64; 4]| if group[1] > group[0] { Tone::Fixed } else { Tone::Value };
                let target = crate::cardmem::figures().map_or(g[0][0], |f| f.target());
                rows.push(line("VRAM", format!("{:.1} / {:.1} / {:.1} GB", gb(g[0][1]), gb(target), gb(g[0][0])), over(g[0])));
                memory(&mut rows, g[0][0], g[0][1]);
                if g[1][1] >= 1 << 29 {
                    rows.push(line("shared", format!("{:.1} / {:.1} GB", gb(g[1][1]), gb(g[1][0])), over(g[1])));
                }
            }
            // Host pipelines made and loaded so far; and, while any is being
            // made, those being made now and those queued behind them (the
            // queue's count holds both).
            let [made, loaded, making, waiting] = crate::pipeline::host_counts();
            rows.push(line("pipelines", format!("{}", made + loaded), Tone::Value));
            if waiting > 0 {
                rows.push(line("compiling", format!("{making} now, {} queued", waiting.saturating_sub(making)), Tone::Fixed));
            }
            Panel { columns: COLUMNS, rows }
        }
    }
}
