//! Why the frame got slower: `LARP_SLOW_WATCH=1` (off by default). A thread of its own looks once a second at the
//! frame rate (the title's frames counted here, panels shown or not) and at what can make the same scene slower on
//! the same machine: the processors' speed as Windows counts it (the share of their base clock they run at, and the
//! share Windows says a power or heat limit takes off), the power line and the battery saver, the PC's free memory
//! and the reads of memory that was out of it, the card's memory against its budget, the process's processor time,
//! the game's window in front or not, and the frame's stages (the title's update tick, the render side, the card).
//!
//! The best five seconds of the last two minutes are the frame's level. When five seconds in a row run 15 % (and
//! 2 ms) or more slower than it, one line in the log sets those five seconds beside the level's, figure by figure,
//! and names what moved most likely to have done it; a line again when the frame is back near its level. And every
//! thirty seconds a short line of the same figures, so a player's log has the trail. Nothing is changed: it looks.

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// The title's frames so far (counted at each one, [`frame`]).
static FRAMES: AtomicU64 = AtomicU64::new(0);

/// One of the title's frames: counted, and the watch started at the first (if asked).
pub(super) fn frame() {
    FRAMES.fetch_add(1, Ordering::Relaxed);
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        if std::env::var("LARP_SLOW_WATCH").is_ok_and(|v| v.trim() == "1") {
            tracing::info!("slowdown watch: on (LARP_SLOW_WATCH=1): a line when the frame gets 15 % slower than its level, and what moved");
            let _ = std::thread::Builder::new().name("larp-slow-watch".into()).spawn(watch);
        }
    });
}

/// What a power or heat limit takes off the processors, percent, as read last (an `f32`'s bits; NaN until the first
/// read, and where the counter is not there): for the compact counter's chip.
static LIMIT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0x7fc0_0000);
/// The limit counter's highest reading so far (an `f32`'s bits; 0: none yet).
static LIMIT_BEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// When the limit was last asked for (ms since the first asking, plus one; 0: never).
static LIMIT_ASKED: AtomicU64 = AtomicU64::new(0);

/// What a power or heat limit takes off the processors now, percent, from the counter's reading `raw`
/// (`% Performance Limit`: the performance the processors may give, percent of their nominal; with no limit it reads
/// 100, or less on some processors with slow cores): its fall from the highest reading so far. A PC that
/// is limited from the start and stays so reads 0. Kept for [`limit`].
fn taken(raw: f32) -> f32 {
    let taken = if raw.is_finite() && raw > 0.0 {
        // The bits of positive floats order as the floats do.
        let best = f32::from_bits(LIMIT_BEST.fetch_max(raw.to_bits(), Ordering::Relaxed)).max(raw);
        ((1.0 - raw / best) * 100.0).max(0.0)
    } else {
        f32::NAN
    };
    LIMIT.store(taken.to_bits(), Ordering::Relaxed);
    taken
}

/// What a power or heat limit takes off the processors, percent, as read last (within the last second or so); none
/// while not known. The slowdown watch reads it where it runs; else a thread of its own does, once a second while
/// it is asked for (the compact counter shown) and not at all while it is not.
pub(super) fn limit() -> Option<f32> {
    static FIRST: OnceLock<Instant> = OnceLock::new();
    let now = FIRST.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
    LIMIT_ASKED.store(now, Ordering::Relaxed);
    static READER: OnceLock<()> = OnceLock::new();
    READER.get_or_init(|| {
        if std::env::var("LARP_SLOW_WATCH").is_ok_and(|v| v.trim() == "1") {
            return;
        }
        let first = *FIRST.get_or_init(Instant::now);
        let _ = std::thread::Builder::new().name("larp-limit-read".into()).spawn(move || {
            let mut pdh: Option<Pdh> = None;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                let asked = LIMIT_ASKED.load(Ordering::Relaxed);
                if first.elapsed().as_millis() as u64 + 1 > asked + 3000 {
                    continue;
                }
                if pdh.is_none() {
                    pdh = Pdh::open();
                    if pdh.is_none() {
                        return;
                    }
                    continue;
                }
                if let Some(p) = pdh.as_mut() {
                    taken(p.read()[1]);
                }
            }
        });
    });
    let v = f32::from_bits(LIMIT.load(Ordering::Relaxed));
    v.is_finite().then_some(v)
}

/// A second's figures. NaN: not known.
#[derive(Clone, Copy)]
struct Second {
    frame_ms: f32,
    update_ms: f32,
    render_ms: f32,
    card_ms: f32,
    card_busy: f32,
    /// The processors' speed: percent of their base clock (past 100 with turbo).
    speed: f32,
    /// What Windows says a limit (power, heat) takes off the processors, percent.
    limit: f32,
    mhz: f32,
    free_mb: f32,
    /// Reads of memory paged out, a second.
    page_reads: f32,
    vram_mb: f32,
    vram_budget_mb: f32,
    /// The process's processor time, ms a second.
    cpu_ms: f32,
    on_battery: bool,
    saver: bool,
    front: bool,
}

/// Five seconds and more of the frame at least this much slower than its level make a slowdown.
const SLOWER: f32 = 1.15;
const SLOWER_MS: f32 = 2.0;
const SPAN: usize = 5;
const KEPT: usize = 120;

fn watch() {
    let mut pdh = Pdh::open();
    let mut kept: VecDeque<Second> = VecDeque::with_capacity(KEPT + 1);
    let mut last_frames = FRAMES.load(Ordering::Relaxed);
    let mut last_cpu = process_cpu_100ns();
    let mut last_at = Instant::now();
    let mut slow_for = 0usize;
    let mut reported: Option<f32> = None;
    let mut trail_at = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let now = Instant::now();
        let secs = now.duration_since(last_at).as_secs_f32().max(0.001);
        last_at = now;
        let frames = FRAMES.load(Ordering::Relaxed);
        let made = frames.saturating_sub(last_frames) as f32;
        last_frames = frames;
        let cpu = process_cpu_100ns();
        let cpu_ms = cpu.saturating_sub(last_cpu) as f32 / 1e4 / secs;
        last_cpu = cpu;
        let figures = pdh.as_mut().map(Pdh::read).unwrap_or([f32::NAN; 5]);
        let (on_battery, saver) = power();
        let (vram_mb, vram_budget_mb) = crate::host::host()
            .and_then(|h| h.video_memory())
            .map_or((f32::NAN, f32::NAN), |[budget, used, ..]| (used as f32 / 1048576.0, budget as f32 / 1048576.0));
        let read = |v: &std::sync::atomic::AtomicU32| f32::from_bits(v.load(Ordering::Relaxed));
        let s = Second {
            frame_ms: if made >= 1.0 { secs * 1000.0 / made } else { f32::NAN },
            update_ms: read(&super::UPDATE_MS),
            render_ms: read(&super::RENDER_MS),
            card_ms: read(&super::GPU_MS),
            card_busy: read(&super::BUSY),
            speed: figures[0],
            limit: taken(figures[1]),
            mhz: figures[2],
            free_mb: figures[3],
            page_reads: figures[4],
            vram_mb,
            vram_budget_mb,
            cpu_ms,
            on_battery,
            saver,
            front: in_front(),
        };
        // A second of no frames (a load, the menu held) is not kept: it is no level and no slowdown.
        if !s.frame_ms.is_finite() || s.frame_ms > 1000.0 {
            slow_for = 0;
            continue;
        }
        kept.push_back(s);
        if kept.len() > KEPT {
            kept.pop_front();
        }
        if trail_at.elapsed() >= Duration::from_secs(30) {
            trail_at = now;
            tracing::info!("slowdown watch: now {}", line(&mean(kept.iter().rev().take(SPAN))));
        }
        if kept.len() < SPAN * 3 {
            continue;
        }
        // The level: the best five seconds kept; now: the last five.
        let windows: Vec<Second> = (0..=kept.len() - SPAN).map(|i| mean(kept.range(i..i + SPAN))).collect();
        let Some(level) = windows.iter().copied().min_by(|a, b| a.frame_ms.total_cmp(&b.frame_ms)) else { continue };
        let recent = mean(kept.iter().rev().take(SPAN));
        let slower = recent.frame_ms >= level.frame_ms * SLOWER && recent.frame_ms - level.frame_ms >= SLOWER_MS;
        slow_for = if slower { slow_for + 1 } else { 0 };
        match reported {
            None if slow_for >= SPAN => {
                reported = Some(level.frame_ms);
                tracing::warn!(
                    "slowdown watch: the frame went from {:.1} ms to {:.1} ms (+{:.0} %); likely: {}. Then: {}. Now: {}",
                    level.frame_ms,
                    recent.frame_ms,
                    (recent.frame_ms / level.frame_ms - 1.0) * 100.0,
                    verdict(&level, &recent),
                    line(&level),
                    line(&recent)
                );
            }
            Some(was) if recent.frame_ms <= was * 1.05 => {
                reported = None;
                tracing::info!("slowdown watch: the frame is back at {:.1} ms (it was {:.1}). Now: {}", recent.frame_ms, was, line(&recent));
            }
            _ => {}
        }
    }
}

/// The mean of some seconds (the flags: any of them).
fn mean<'a>(seconds: impl Iterator<Item = &'a Second>) -> Second {
    let all: Vec<&Second> = seconds.collect();
    let avg = |f: fn(&Second) -> f32| {
        let known: Vec<f32> = all.iter().map(|s| f(*s)).filter(|v| v.is_finite()).collect();
        if known.is_empty() { f32::NAN } else { known.iter().sum::<f32>() / known.len() as f32 }
    };
    Second {
        frame_ms: avg(|s| s.frame_ms),
        update_ms: avg(|s| s.update_ms),
        render_ms: avg(|s| s.render_ms),
        card_ms: avg(|s| s.card_ms),
        card_busy: avg(|s| s.card_busy),
        speed: avg(|s| s.speed),
        limit: avg(|s| s.limit),
        mhz: avg(|s| s.mhz),
        free_mb: avg(|s| s.free_mb),
        page_reads: avg(|s| s.page_reads),
        vram_mb: avg(|s| s.vram_mb),
        vram_budget_mb: avg(|s| s.vram_budget_mb),
        cpu_ms: avg(|s| s.cpu_ms),
        on_battery: all.iter().any(|s| s.on_battery),
        saver: all.iter().any(|s| s.saver),
        front: all.iter().all(|s| s.front),
    }
}

/// A second's (or a span's) figures, short.
fn line(s: &Second) -> String {
    let f = |v: f32, d: usize| if v.is_finite() { format!("{v:.d$}") } else { "-".to_owned() };
    format!(
        "frame {} ms (update {}, render {}, card {} ms, card busy {} %); processors at {} % of base clock ({} MHz), limit {} %; \
         process {} ms/s; free memory {} MB, paged-in reads {}/s; video memory {} of {} MB; {}{}{}",
        f(s.frame_ms, 1),
        f(s.update_ms, 1),
        f(s.render_ms, 1),
        f(s.card_ms, 1),
        f(s.card_busy, 0),
        f(s.speed, 0),
        f(s.mhz, 0),
        f(s.limit, 0),
        f(s.cpu_ms, 0),
        f(s.free_mb, 0),
        f(s.page_reads, 0),
        f(s.vram_mb, 0),
        f(s.vram_budget_mb, 0),
        if s.on_battery { "on battery" } else { "on mains" },
        if s.saver { ", battery saver on" } else { "" },
        if s.front { "" } else { ", window not in front" },
    )
}

/// What moved between the level's seconds and now that would make the frame slower, most telling first.
fn verdict(then: &Second, now: &Second) -> String {
    let mut why: Vec<String> = Vec::new();
    let fell = |a: f32, b: f32, by: f32| a.is_finite() && b.is_finite() && b < a * (1.0 - by);
    let rose = |a: f32, b: f32, by: f32| a.is_finite() && b.is_finite() && b > a * (1.0 + by);
    if now.on_battery && !then.on_battery {
        why.push("the PC went on battery".into());
    }
    if now.saver && !then.saver {
        why.push("the battery saver came on".into());
    }
    if fell(then.speed, now.speed, 0.08) {
        let mut t = format!("the processors slowed from {:.0} % to {:.0} % of their base clock", then.speed, now.speed);
        if now.limit.is_finite() && now.limit > then.limit.max(0.0) + 3.0 {
            t.push_str(&format!(" (Windows reports a {:.0} % power or heat limit)", now.limit));
        } else {
            t.push_str(" (power or heat limit of the processor)");
        }
        why.push(t);
    } else if now.limit.is_finite() && now.limit > then.limit.max(0.0) + 10.0 {
        why.push(format!("Windows reports a {:.0} % power or heat limit on the processors", now.limit));
    }
    if (now.free_mb.is_finite() && now.free_mb < 600.0 && !(then.free_mb < 600.0)) || rose(then.page_reads.max(20.0), now.page_reads, 2.0) {
        why.push(format!(
            "the PC is short of memory ({:.0} MB free, {:.0} paged-in reads a second, was {:.0} MB and {:.0})",
            now.free_mb, now.page_reads, then.free_mb, then.page_reads
        ));
    }
    if now.vram_mb.is_finite() && now.vram_budget_mb.is_finite() && now.vram_mb > now.vram_budget_mb && !(then.vram_mb > then.vram_budget_mb) {
        why.push(format!("video memory past its budget ({:.0} of {:.0} MB)", now.vram_mb, now.vram_budget_mb));
    }
    if !now.front && then.front {
        why.push("the game's window is not in front".into());
    }
    if rose(then.card_ms, now.card_ms, 0.15) {
        why.push(format!("the card's part rose from {:.1} to {:.1} ms (more to draw, or the card slowed)", then.card_ms, now.card_ms));
    }
    if why.is_empty() {
        if rose(then.update_ms, now.update_ms, 0.15) {
            why.push(format!(
                "the title's update tick rose from {:.1} to {:.1} ms with the processors' speed unchanged (more for the game to do here)",
                then.update_ms, now.update_ms
            ));
        } else if rose(then.cpu_ms, now.cpu_ms, 0.15) {
            why.push(format!("the process takes more processor time ({:.0} to {:.0} ms a second)", then.cpu_ms, now.cpu_ms));
        } else {
            why.push("nothing watched moved; another program, or the scene".into());
        }
    }
    why.join("; ")
}

/// The process's processor time so far, 100 ns.
fn process_cpu_100ns() -> u64 {
    let mut t = [0u64; 4];
    // SAFETY: this process's pseudo handle and four places for the times.
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), &mut t[0], &mut t[1], &mut t[2], &mut t[3]) == 0 {
            return 0;
        }
    }
    t[2] + t[3]
}

/// (On battery, the battery saver on.)
fn power() -> (bool, bool) {
    let mut st = [0u8; 12];
    // SAFETY: a SYSTEM_POWER_STATUS of 12 bytes.
    if unsafe { GetSystemPowerStatus(st.as_mut_ptr()) } == 0 {
        return (false, false);
    }
    (st[0] == 0, st[3] & 1 == 1)
}

fn in_front() -> bool {
    let mut pid = 0u32;
    // SAFETY: plain queries.
    unsafe {
        let w = GetForegroundWindow();
        w != 0 && GetWindowThreadProcessId(w, &mut pid) != 0 && pid == std::process::id()
    }
}

/// The performance counters read (PDH): the processors' speed and limit and frequency, the free memory, the reads
/// of paged-out memory.
pub(super) struct Pdh {
    query: isize,
    counters: [isize; 5],
}

impl Pdh {
    pub(super) fn open() -> Option<Pdh> {
        const PATHS: [&str; 5] = [
            "\\Processor Information(_Total)\\% Processor Performance",
            "\\Processor Information(_Total)\\% Performance Limit",
            "\\Processor Information(_Total)\\Processor Frequency",
            "\\Memory\\Available MBytes",
            "\\Memory\\Page Reads/sec",
        ];
        let mut query = 0isize;
        // SAFETY: a query of our own; each counter added to it by its English path.
        unsafe {
            if PdhOpenQueryW(std::ptr::null(), 0, &mut query) != 0 {
                tracing::info!("slowdown watch: the performance counters could not be opened; frame and memory only");
                return None;
            }
            let mut counters = [0isize; 5];
            for (c, path) in counters.iter_mut().zip(PATHS) {
                let wide: Vec<u16> = path.encode_utf16().chain([0]).collect();
                if PdhAddEnglishCounterW(query, wide.as_ptr(), 0, c) != 0 {
                    *c = 0;
                }
            }
            PdhCollectQueryData(query);
            Some(Pdh { query, counters })
        }
    }

    pub(super) fn read(&mut self) -> [f32; 5] {
        let mut out = [f32::NAN; 5];
        // SAFETY: the query and counters opened above; a 16-byte formatted value each.
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return out;
            }
            for (o, &c) in out.iter_mut().zip(&self.counters) {
                if c == 0 {
                    continue;
                }
                let mut value = [0u64; 2];
                // PDH_FMT_DOUBLE | PDH_FMT_NOCAP100: the speed passes 100 with turbo.
                if PdhGetFormattedCounterValue(c, 0x0000_0200 | 0x0000_8000, std::ptr::null_mut(), value.as_mut_ptr().cast()) == 0
                    && value[0] as u32 == 0
                {
                    *o = f64::from_bits(value[1]) as f32;
                }
            }
        }
        out
    }
}

#[link(name = "pdh")]
unsafe extern "system" {
    fn PdhOpenQueryW(source: *const u16, user: usize, query: *mut isize) -> u32;
    fn PdhAddEnglishCounterW(query: isize, path: *const u16, user: usize, counter: *mut isize) -> u32;
    fn PdhCollectQueryData(query: isize) -> u32;
    fn PdhGetFormattedCounterValue(counter: isize, format: u32, kind: *mut u32, value: *mut u8) -> u32;
}

#[allow(clashing_extern_declarations)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetProcessTimes(process: isize, creation: *mut u64, exit: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    fn GetCurrentProcess() -> isize;
    fn GetSystemPowerStatus(status: *mut u8) -> i32;
}

#[allow(clashing_extern_declarations)]
#[link(name = "user32")]
unsafe extern "system" {
    fn GetForegroundWindow() -> isize;
    fn GetWindowThreadProcessId(window: isize, pid: *mut u32) -> u32;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn second(frame_ms: f32, speed: f32) -> Second {
        Second {
            frame_ms,
            update_ms: frame_ms - 1.0,
            render_ms: 14.0,
            card_ms: 20.0,
            card_busy: 90.0,
            speed,
            limit: 0.0,
            mhz: 3000.0,
            free_mb: 2000.0,
            page_reads: 5.0,
            vram_mb: 6000.0,
            vram_budget_mb: 7000.0,
            cpu_ms: 3000.0,
            on_battery: false,
            saver: false,
            front: true,
        }
    }

    #[test]
    fn a_slower_clock_is_named() {
        let (then, mut now) = (second(22.0, 120.0), second(29.0, 85.0));
        now.limit = 30.0;
        let why = verdict(&then, &now);
        assert!(why.contains("processors slowed from 120 % to 85 %"), "{why}");
        assert!(why.contains("30 % power or heat limit"), "{why}");
    }

    #[test]
    fn an_unchanged_machine_names_the_update() {
        let why = verdict(&second(22.0, 110.0), &second(29.0, 110.0));
        assert!(why.contains("update tick rose"), "{why}");
    }
}
