//! The F10 menu's one-minute benchmarks. The flight is a separate plugin's (not part of this source): it flies a
//! minute's route when asked: downtown (slow), a fast drive (the camera at some 170 km/h: streaming), the city loop, a pan (the camera swept left and right on one
//! spot), or all four one after another (with a summary, `bench-set-<date>-<time>.txt`). This side asks
//! (the button, [`start`]), measures every frame while the plugin says the zone is timed, and writes the result:
//! a file of its own in `benchmarks\` beside `bin\` (`bench-<date>-<time>.txt`, with every setting of the run) and
//! a line in `benchmarks\benchmarks.csv`, and shows it at the top of the screen and in the menu.
//!
//! The two speak through three named events of the process (`Local\bandaid-bench-<name>-<process id>`): `ready`
//! (the plugin runs), `go` (the button) and `fly` (set while the zone is timed).
//!
//! What it measures, the performance panel's own figures: each frame's time (the average, the 1 % and 0.1 % lows,
//! the median, the 99th percentile, the worst); four times a second the title's update tick ("Game") and its render
//! side ("Render") a frame and the part of each its threads stood ready with no free processor, the busiest of our
//! submitting threads ("Submit"), the card's time a frame and how busy it was, the process's processor time a frame
//! (all its threads together) and each owner's share of it (the F8 window's owners), and the processors' speed and
//! the limit Windows says power or heat takes off it.
//!
//! A test build's tool, not the release's: nothing here runs and the menu has no button without `LARP_BENCH=1`
//! (the release ships no plugin).
//!
//! `LARP_BENCH_AUTO=<seconds>` (off by default; with `LARP_BENCH=1`; for runs by command): the button is pressed by itself that long
//! after the first frame, and again every 10 s until the flight begins (the plugin flies only in the world);
//! `LARP_BENCH_AUTO_ZONE` names what (a route's key, or `all`, the default).

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[allow(clashing_extern_declarations)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(attributes: *const core::ffi::c_void, manual: i32, initial: i32, name: *const u16) -> isize;
    fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> isize;
    fn SetEvent(event: isize) -> i32;
    fn WaitForSingleObject(handle: isize, ms: u32) -> u32;
    fn CloseHandle(handle: isize) -> i32;
}

/// The run's state: 0 none yet, 1 waiting for the flight (the world streaming in), 2 timed, 3 done.
static STATE: AtomicU8 = AtomicU8::new(0);
/// When the state last changed, ms of [`clock`].
static SINCE: AtomicU64 = AtomicU64::new(0);
/// Whether frames are recorded now, and their times (ms).
static RECORDING: AtomicBool = AtomicBool::new(false);
static FRAMES: Mutex<Vec<f32>> = Mutex::new(Vec::new());
static LAST_FRAME: Mutex<Option<Instant>> = Mutex::new(None);
/// The last run's result, a few lines, for the menu.
static LAST: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// What the menu says the settings are (the layer's live switches and the Threads page), told by `larp_hle`.
static SETTINGS: OnceLock<fn() -> Vec<(String, String)>> = OnceLock::new();

/// The routes (the plugin's keys, their names), each timed for [`ZONE_SECONDS`].
pub const BENCH_ZONES: [(&str, &str); 5] =
    [("downtown", "Downtown"), ("fast", "Fast drive"), ("loop", "City loop"), ("pan", "Pan"), ("downpan", "Downtown panning")];
const ZONE_SECONDS: f32 = 60.0;
/// The route flown now (its name), for the state's text.
static ZONE: Mutex<String> = Mutex::new(String::new());
/// How long the plugin may take from the button to the timed part (a route's streaming time and some; the city
/// loop holds 30 s).
const LOAD_WAIT: Duration = Duration::from_secs(50);

fn clock() -> u64 {
    static FIRST: OnceLock<Instant> = OnceLock::new();
    FIRST.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

fn event_name(name: &str) -> Vec<u16> {
    format!("Local\\bandaid-bench-{name}-{}", std::process::id()).encode_utf16().chain([0]).collect()
}

/// An event of the plugin's, made or opened (the plugin makes them as it starts; one made here first is the same).
fn event(name: &str, manual: bool) -> isize {
    let wide = event_name(name);
    // SAFETY: a name ending in 0; no security attributes.
    unsafe { CreateEventW(std::ptr::null(), i32::from(manual), 0, wide.as_ptr()) }
}

fn fly_event() -> isize {
    static H: OnceLock<isize> = OnceLock::new();
    *H.get_or_init(|| event("fly", true))
}

/// `LARP_BENCH=1`: the benchmark is on in this run (a test build's; off by default).
pub fn bench_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_BENCH").is_ok_and(|v| v.trim() == "1"))
}

/// `larp_hle`'s menu tells how to list its settings for a result.
pub fn bench_settings_from(list: fn() -> Vec<(String, String)>) {
    let _ = SETTINGS.set(list);
}

/// Whether the plugin runs (its `ready` event set): the button can work.
pub fn bench_available() -> bool {
    if !bench_on() {
        return false;
    }
    let wide = event_name("ready");
    // SAFETY: a name ending in 0; SYNCHRONIZE (0x0010_0000) only.
    let h = unsafe { OpenEventW(0x0010_0000, 0, wide.as_ptr()) };
    if h == 0 {
        return false;
    }
    // SAFETY: the event just opened; no wait.
    let set = unsafe { WaitForSingleObject(h, 0) } == 0;
    // SAFETY: as above.
    unsafe { CloseHandle(h) };
    set
}

/// Whether a run is going.
pub fn bench_running() -> bool {
    matches!(STATE.load(Relaxed), 1 | 2)
}

/// The state for the menu's row: what it shows as the button's value.
pub fn bench_state_text() -> String {
    let secs = clock().saturating_sub(SINCE.load(Relaxed)) as f32 / 1000.0;
    let zone = ZONE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    match STATE.load(Relaxed) {
        1 => format!("Loading {zone} ({secs:.0} s)"),
        2 => format!("{zone}: {:.0} / {ZONE_SECONDS:.0} s", secs.min(ZONE_SECONDS)),
        _ if !bench_available() => "Not available (no plugin)".to_owned(),
        _ => "Start".to_owned(),
    }
}

/// The last run's result for the menu (empty before the first), then the earlier ones of `benchmarks.csv`, newest
/// first, a short line each.
pub fn bench_results() -> Vec<String> {
    let mut out = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(csv) = folder().map(|d| d.join("benchmarks.csv"))
        && let Ok(text) = std::fs::read_to_string(csv)
    {
        let rows: Vec<&str> = text.lines().skip(1).filter(|l| !l.trim().is_empty()).collect();
        if !rows.is_empty() {
            out.push(String::new());
            out.push("Earlier runs (benchmarks\\benchmarks.csv):".to_owned());
            for row in rows.iter().rev().take(8) {
                out.push(short(row));
            }
        }
    }
    out
}

/// One row of `benchmarks.csv`, short: when, fps, 1 % low, game, render, card, processor total, and the places.
fn short(row: &str) -> String {
    let c: Vec<&str> = row.split(',').collect();
    let at = |i: usize| c.get(i).copied().unwrap_or("-");
    format!(
        "{} {}: {} fps, 1% {}, game {} ms, render {} ms, GPU {} ms, CPU {} ms; {}",
        at(0),
        at(1),
        at(3),
        at(4),
        at(9),
        at(11),
        at(14),
        at(16),
        c.get(CSV_HEAD.split(',').count()..).map_or(String::new(), |s| s.join(",")).trim_matches('"')
    )
}

/// A button: `which` is a route's key or `all` (the four one after another); the plugin is asked to fly and the
/// measuring waits for it. An answer for the menu's note.
pub fn bench_start(which: &str) -> String {
    if bench_running() {
        return "A benchmark is running.".to_owned();
    }
    if !bench_available() {
        return "The benchmark needs its plugin: bin\\mods\\vise_loader.dll and bin\\vise\\plugins\\bandaid-bench.asi.".to_owned();
    }
    let zones: Vec<(&'static str, &'static str)> = if which == "all" {
        BENCH_ZONES[..4].to_vec()
    } else {
        // One key, or several with commas.
        let keys: Vec<&str> = which.split(',').map(str::trim).collect();
        BENCH_ZONES.iter().copied().filter(|z| keys.contains(&z.0)).collect()
    };
    if zones.is_empty() {
        return format!("No benchmark route {which}.");
    }
    let _ = fly_event();
    STATE.store(1, Relaxed);
    SINCE.store(clock(), Relaxed);
    LAST.lock().unwrap_or_else(|e| e.into_inner()).clear();
    tracing::info!(which, "benchmark: started: {} route(s), {ZONE_SECONDS:.0} s measured each after the world streams in", zones.len());
    let first = zones[0].1;
    let several = zones.len() > 1;
    let _ = std::thread::Builder::new().name("larp-bench".into()).spawn(move || run(zones));
    if several {
        "Benchmark: several routes, a minute each (about 5 minutes). Leave the mouse and keys alone.".to_owned()
    } else {
        format!("Benchmark: {first}, {ZONE_SECONDS:.0} s measured. Leave the mouse and keys alone.")
    }
}

/// One of the title's frames (each present): its time kept while recording; `LARP_BENCH_AUTO` started at the first.
pub(crate) fn frame() {
    if !bench_on() {
        return;
    }
    static AUTO: OnceLock<()> = OnceLock::new();
    AUTO.get_or_init(|| {
        if let Some(secs) = std::env::var("LARP_BENCH_AUTO").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
            tracing::info!(secs, "benchmark: LARP_BENCH_AUTO: the button is pressed by itself after the first frame");
            let _ = std::thread::Builder::new().name("larp-bench-auto".into()).spawn(move || auto(secs));
        }
    });
    if !RECORDING.load(Relaxed) {
        return;
    }
    let now = Instant::now();
    let mut last = LAST_FRAME.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(before) = last.replace(now) {
        FRAMES.lock().unwrap_or_else(|e| e.into_inner()).push(now.duration_since(before).as_secs_f32() * 1000.0);
    }
}

/// `LARP_BENCH_AUTO`: the button pressed by itself; with `LARP_BENCH_PLAN=<file>` a list of Threads page settings,
/// each benchmarked in turn in the same game (no restart): a line a setting, `name | update=fast render=fast
/// builders=shared rest=shared | routes` (`off`, `slow`, `shared`, `fast`; a group not named is Off; routes as for
/// `LARP_BENCH_AUTO_ZONE`, which is the default); `#` comments. `bench-plan-done-<time>.txt` when the list is done.
fn auto(secs: u64) {
    std::thread::sleep(Duration::from_secs(secs));
    let default = std::env::var("LARP_BENCH_AUTO_ZONE").unwrap_or_else(|_| "all".to_owned());
    let plan = std::env::var("LARP_BENCH_PLAN").ok().and_then(|f| std::fs::read_to_string(f.trim()).ok());
    let Some(plan) = plan else {
        press_until_done(default.trim());
        return;
    };
    let mut done = Vec::new();
    for line in plan.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let mut parts = line.split('|').map(str::trim);
        let name = parts.next().unwrap_or("").to_owned();
        let places = parts.next().unwrap_or("");
        let routes = parts.next().filter(|r| !r.is_empty()).unwrap_or(default.trim()).to_owned();
        let mut set = [crate::front::PLACE_OFF; 4];
        for kv in places.split_whitespace() {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            let group = match k {
                "update" => 0,
                "render" => 1,
                "bplace" => 2,
                "rest" => 3,
                _ => {
                    // A live switch of the Performance page.
                    let ok = LIVE_SETTER.get().is_some_and(|f| f(k, v == "on"));
                    tracing::info!(k, v, ok, "benchmark: LARP_BENCH_PLAN: a live switch");
                    continue;
                }
            };
            set[group] = match v {
                "slow" => crate::front::PLACE_SLOW,
                "shared" => crate::front::PLACE_SHARED,
                "fast" => crate::front::PLACE_FAST,
                _ => crate::front::PLACE_OFF,
            };
        }
        // Everything else first (it sets the process default the others are measured against).
        let applied = [3usize, 0, 1, 2].iter().all(|&g| crate::front::set_place(g, set[g]));
        *CONFIG.lock().unwrap_or_else(|e| e.into_inner()) = name.clone();
        tracing::info!(name, places, routes, applied, "benchmark: LARP_BENCH_PLAN: the next setting");
        std::thread::sleep(Duration::from_secs(8));
        let ok = press_until_done(&routes);
        done.push(format!("{name}: {}", if ok { "measured" } else { "NOT measured" }));
        if !ok {
            break;
        }
    }
    if let Some(dir) = folder() {
        let (_, _, stamp) = now_local();
        let _ = std::fs::write(dir.join(format!("bench-plan-done-{stamp}.txt")), done.join("\n") + "\n");
    }
}

/// The button pressed (again while the plugin is not flying yet) until a run of `which` is done. Whether it was.
fn press_until_done(which: &str) -> bool {
    STATE.store(0, Relaxed);
    for _ in 0..60 {
        if STATE.load(Relaxed) == 3 {
            return true;
        }
        if !bench_running() {
            if bench_available() {
                tracing::info!("benchmark: LARP_BENCH_AUTO: {}", bench_start(which));
            } else {
                tracing::info!("benchmark: LARP_BENCH_AUTO: the plugin is not ready yet");
            }
        }
        std::thread::sleep(Duration::from_secs(10));
        // Pressed outside the world: the plugin did not fly; the run is given up and pressed again.
        if STATE.load(Relaxed) == 1 && clock().saturating_sub(SINCE.load(Relaxed)) > LOAD_WAIT.as_millis() as u64 {
            continue;
        }
        while bench_running() {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
    STATE.load(Relaxed) == 3
}

/// How `larp_hle`'s menu sets one of its live switches by a short key (`builders`, `placement`, `pcorder`, `wake`,
/// `lockraise`, `bprio`, `audio`) and `on`/`off`: whether it did.
static LIVE_SETTER: OnceLock<fn(&str, bool) -> bool> = OnceLock::new();

/// `larp_hle`'s menu tells how to set its live switches for `LARP_BENCH_PLAN`.
pub fn bench_live_from(set: fn(&str, bool) -> bool) {
    let _ = LIVE_SETTER.set(set);
}

/// The plan's setting being measured now (`LARP_BENCH_PLAN`), for the files.
static CONFIG: Mutex<String> = Mutex::new(String::new());

/// The plan's setting's name for a file name: `-name`, or nothing.
fn config_tag() -> String {
    let c = CONFIG.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if c.is_empty() { String::new() } else { format!("-{}", c.replace(|ch: char| !ch.is_ascii_alphanumeric() && ch != '-', "_")) }
}

/// Four times a second's figures while the zone is timed. NaN: not known.
#[derive(Clone, Copy, Default)]
struct Sample {
    update_ms: f32,
    render_ms: f32,
    /// The part of each its threads stood ready with no free processor (0 to 1).
    update_held: f32,
    render_held: f32,
    card_ms: f32,
    card_busy: f32,
    /// The busiest of the builders' and our submitting threads, ms a second.
    submit_busiest: f32,
    /// The process's processor time and each owner's, ms a second.
    process: f32,
    owners: [f32; super::sides::OWNERS],
    speed: f32,
    limit: f32,
}

fn sample(pdh: &mut Option<super::slow::Pdh>) -> Sample {
    let read = |v: &std::sync::atomic::AtomicU32| f32::from_bits(v.load(Relaxed));
    let shares = super::sides::shares();
    let held = |side: usize| {
        shares
            .and_then(|s| {
                let (running, ready) = (s[side][0], s[side][1]);
                (running + ready > 0.05).then(|| ready / (running + ready))
            })
            .unwrap_or(f32::NAN)
    };
    let owners = super::sides::owners();
    let pdh = pdh.as_mut().map(super::slow::Pdh::read).unwrap_or([f32::NAN; 5]);
    Sample {
        update_ms: read(&super::UPDATE_MS),
        render_ms: read(&super::RENDER_MS),
        update_held: held(super::sides::UPDATE),
        render_held: held(super::sides::RENDER),
        card_ms: read(&super::GPU_MS),
        card_busy: read(&super::BUSY),
        submit_busiest: owners.as_ref().map_or(f32::NAN, |o| o.busiest[super::sides::BUILDERS].max(o.busiest[super::sides::SUBMIT])),
        process: owners.as_ref().map_or(f32::NAN, |o| o.process),
        owners: owners.as_ref().map_or([f32::NAN; super::sides::OWNERS], |o| o.total),
        speed: pdh[0],
        limit: pdh[1],
    }
}

/// The mean of the known values.
fn mean(v: impl Iterator<Item = f32>) -> f32 {
    let (mut sum, mut n) = (0.0f64, 0u32);
    for x in v.filter(|x| x.is_finite()) {
        sum += f64::from(x);
        n += 1;
    }
    if n == 0 { f32::NAN } else { (sum / f64::from(n)) as f32 }
}

fn run(zones: Vec<(&'static str, &'static str)>) {
    // The looking thread of the panel's sides, and the counters, started before the timed part.
    let _ = (super::sides::shares(), super::sides::owners());
    let mut pdh = super::slow::Pdh::open();
    let mut set: Vec<(String, Result)> = Vec::new();
    for (k, &(key, name)) in zones.iter().enumerate() {
        *ZONE.lock().unwrap_or_else(|e| e.into_inner()) = name.to_owned();
        STATE.store(1, Relaxed);
        SINCE.store(clock(), Relaxed);
        top(&format!("Benchmark: loading {name}"), &format!("{} / {}", k + 1, zones.len()), 0.0);
        match fly(key, name, &mut pdh) {
            Some(r) => set.push((name.to_owned(), r)),
            None => break,
        }
    }
    // Done only when something was measured (a press outside the world is not a run: the list presses again).
    STATE.store(if set.is_empty() { 0 } else { 3 }, Relaxed);
    SINCE.store(clock(), Relaxed);
    if set.len() > 1 {
        write_set(&set);
    }
    if let Some((_, r)) = set.last() {
        let title = if set.len() > 1 {
            let fps = mean(set.iter().map(|s| s.1.fps));
            let low = mean(set.iter().map(|s| s.1.low1));
            format!("Benchmark, {} routes: {fps:.1} fps, 1% low {low:.1}", set.len())
        } else {
            format!("Benchmark: {:.1} fps, 1% low {:.1}", r.fps, r.low1)
        };
        top(&title, "saved", 1.0);
    }
    std::thread::sleep(Duration::from_secs(12));
    if STATE.load(Relaxed) == 3 {
        crate::overlay::hide_top();
    }
}

/// One route: the plugin asked, its timed minute measured and written. `None`: it did not fly.
fn fly(key: &str, name: &str, pdh: &mut Option<super::slow::Pdh>) -> Option<Result> {
    // The route asked for, in this process's environment, which the plugin reads at the button.
    // SAFETY: one variable, set while no other thread of ours reads or writes the environment.
    unsafe { std::env::set_var("BANDAID_BENCH_ZONE", key) };
    let go = event("go", false);
    // SAFETY: an event of ours.
    if go == 0 || unsafe { SetEvent(go) } == 0 {
        STATE.store(0, Relaxed);
        return None;
    }
    let fly = fly_event();
    // SAFETY: an event of ours; a bounded wait.
    let flew = fly != 0 && unsafe { WaitForSingleObject(fly, LOAD_WAIT.as_millis() as u32) } == 0;
    if !flew {
        STATE.store(0, Relaxed);
        let say = format!("Benchmark: {name} did not begin (only in the world, not in a menu or a cutscene). Nothing measured.");
        tracing::info!("benchmark: {say}");
        LAST.lock().unwrap_or_else(|e| e.into_inner()).push(say);
        crate::overlay::hide_top();
        return None;
    }
    // Timed.
    FRAMES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    *LAST_FRAME.lock().unwrap_or_else(|e| e.into_inner()) = None;
    RECORDING.store(true, Relaxed);
    STATE.store(2, Relaxed);
    SINCE.store(clock(), Relaxed);
    let began = Instant::now();
    let mut samples: Vec<Sample> = Vec::new();
    let mut shown_at = Instant::now() - Duration::from_secs(1);
    // While the plugin's event is set (and no longer than the zone and some).
    // SAFETY: an event of ours; no wait.
    while unsafe { WaitForSingleObject(fly, 0) } == 0 && began.elapsed().as_secs_f32() < ZONE_SECONDS + 15.0 {
        std::thread::sleep(Duration::from_millis(250));
        samples.push(sample(pdh));
        if shown_at.elapsed() >= Duration::from_millis(500) {
            shown_at = Instant::now();
            let t = began.elapsed().as_secs_f32();
            top(&format!("Benchmark: {name}"), &format!("{:.0} / {ZONE_SECONDS:.0} s", t.min(ZONE_SECONDS)), t / ZONE_SECONDS);
        }
    }
    RECORDING.store(false, Relaxed);
    let seconds = began.elapsed().as_secs_f32();
    let frames = std::mem::take(&mut *FRAMES.lock().unwrap_or_else(|e| e.into_inner()));
    let result = result(&frames, &samples, seconds);
    let (lines, file) = write(name, &result, &frames);
    tracing::info!("benchmark: {name}: {}", lines.join(" | "));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    last.push(format!("{name}:"));
    last.extend(lines.iter().map(|l| format!("  {l}")));
    if file.is_none() {
        last.push("  Not saved: the benchmarks folder could not be written.".to_owned());
    }
    Some(result)
}

/// All four routes' summary: `bench-set-<date>-<time>.txt` (a line a route and their mean; the last file a set
/// writes, so a script may wait for it).
fn write_set(set: &[(String, Result)]) {
    let Some(dir) = folder() else { return };
    let (date, time, stamp) = now_local();
    let f = |v: f32, d: usize| if v.is_finite() { format!("{v:.d$}") } else { "-".to_owned() };
    let mut text = format!("Bandaid benchmark set, {date} {time}: {} routes, a minute each\n\n", set.len());
    text.push_str("route        fps   1%low  0.1%low  p99ms  game_ms (no core)  render_ms (no core)  gpu_ms  busy  cpu_total_ms\n");
    let row = |name: &str, r: &Result| {
        format!(
            "{name:<11} {:>5} {:>6} {:>7} {:>6} {:>8} ({:>4}) {:>10} ({:>4}) {:>8} {:>5} {:>8}\n",
            f(r.fps, 1),
            f(r.low1, 1),
            f(r.low01, 1),
            f(r.p99, 1),
            f(r.update_ms, 1),
            f(r.update_held_ms, 1),
            f(r.render_ms, 1),
            f(r.render_held_ms, 1),
            f(r.card_ms, 1),
            f(r.card_busy, 0),
            f(r.cpu_total_ms, 0)
        )
    };
    for (name, r) in set {
        text.push_str(&row(name, r));
    }
    let m = |g: fn(&Result) -> f32| mean(set.iter().map(|s| g(&s.1)));
    text.push_str(&format!(
        "\nmean        {:>5} {:>6} {:>7} {:>6} {:>8} ({:>4}) {:>10} ({:>4}) {:>8} {:>5} {:>8}\n",
        f(m(|r| r.fps), 1),
        f(m(|r| r.low1), 1),
        f(m(|r| r.low01), 1),
        f(m(|r| r.p99), 1),
        f(m(|r| r.update_ms), 1),
        f(m(|r| r.update_held_ms), 1),
        f(m(|r| r.render_ms), 1),
        f(m(|r| r.render_held_ms), 1),
        f(m(|r| r.card_ms), 1),
        f(m(|r| r.card_busy), 0),
        f(m(|r| r.cpu_total_ms), 0)
    ));
    let settings: Vec<(String, String)> = SETTINGS.get().map(|l| l()).unwrap_or_default();
    text.push_str("\nThe menu's settings of the set:\n");
    for (k, v) in &settings {
        text.push_str(&format!("  {k}: {v}\n"));
    }
    let _ = std::fs::write(dir.join(format!("bench-set-{stamp}{}.txt", config_tag())), text);
}

/// The panel at the top of the screen (the pipelines' pill): a title, a count and a part done.
fn top(title: &str, count: &str, part: f32) {
    use crate::overlay::{Band, Panel, Row, Span, Tone};
    const COLUMNS: u16 = 48;
    let count_w = larp_core::i18n::display_width(count) as u16;
    crate::overlay::show_at_top(Panel {
        columns: COLUMNS,
        rows: vec![
            Row {
                band: Band::Plain,
                spans: vec![
                    Span { column: 0, text: title.to_owned(), tone: Tone::Text },
                    Span { column: COLUMNS.saturating_sub(count_w), text: count.to_owned(), tone: Tone::Value },
                ],
            },
            Row {
                band: Band::Meter { parts: vec![((part.clamp(0.0, 1.0) * f32::from(u16::MAX)) as u16, [120, 170, 255])], mark: None, thick: 4 },
                spans: Vec::new(),
            },
        ],
    });
}

/// A run's figures.
struct Result {
    frames: usize,
    seconds: f32,
    fps: f32,
    low1: f32,
    low01: f32,
    median: f32,
    p99: f32,
    worst: f32,
    frame_ms: f32,
    update_ms: f32,
    update_held_ms: f32,
    render_ms: f32,
    render_held_ms: f32,
    submit_ms: f32,
    card_ms: f32,
    card_busy: f32,
    cpu_total_ms: f32,
    owners_ms: [f32; super::sides::OWNERS],
    speed: f32,
    limit: f32,
}

fn result(frames: &[f32], samples: &[Sample], seconds: f32) -> Result {
    let n = frames.len();
    let total: f32 = frames.iter().sum();
    let mut sorted = frames.to_vec();
    sorted.sort_by(|a, b| b.total_cmp(a));
    // The lows: the frames a second of the slowest hundredth (thousandth) of the frames together.
    let low = |part: usize| {
        if n == 0 {
            return f32::NAN;
        }
        let k = n.div_ceil(part);
        k as f32 * 1000.0 / sorted[..k].iter().sum::<f32>().max(0.001)
    };
    let pick = |i: usize| if n == 0 { f32::NAN } else { sorted[i.min(n - 1)] };
    let frame_ms = if n == 0 { f32::NAN } else { total / n as f32 };
    let m = |f: fn(&Sample) -> f32| mean(samples.iter().map(f));
    let a_frame = |ms_a_second: f32| ms_a_second * frame_ms / 1000.0;
    let mut owners_ms = [f32::NAN; super::sides::OWNERS];
    for (k, o) in owners_ms.iter_mut().enumerate() {
        *o = a_frame(mean(samples.iter().map(|s| s.owners[k])));
    }
    let update_ms = m(|s| s.update_ms);
    let render_ms = m(|s| s.render_ms);
    Result {
        frames: n,
        seconds,
        fps: if total > 0.0 { n as f32 * 1000.0 / total } else { f32::NAN },
        low1: low(100),
        low01: low(1000),
        median: pick(n / 2),
        p99: pick(n / 100),
        worst: pick(0),
        frame_ms,
        update_ms,
        update_held_ms: update_ms * m(|s| s.update_held),
        render_ms,
        render_held_ms: render_ms * m(|s| s.render_held),
        submit_ms: a_frame(m(|s| s.submit_busiest)),
        card_ms: m(|s| s.card_ms),
        card_busy: m(|s| s.card_busy),
        cpu_total_ms: a_frame(m(|s| s.process)),
        owners_ms,
        speed: m(|s| s.speed),
        limit: m(|s| s.limit),
    }
}

/// `benchmarks\` beside `bin\` (the release's own folder), made where it is not.
fn folder() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?;
    let root = if bin.file_name().is_some_and(|n| n.eq_ignore_ascii_case("bin")) { bin.parent()? } else { bin };
    let dir = root.join("benchmarks");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

const CSV_HEAD: &str = "date,time,zone,fps,low1_fps,low01_fps,median_ms,p99_ms,worst_ms,game_ms,game_no_free_core_ms,render_ms,render_no_free_core_ms,submit_ms,gpu_ms,gpu_busy_pct,cpu_total_ms,cpu_game_update_ms,cpu_game_render_ms,cpu_builders_ms,cpu_submit_ms,cpu_audio_ms,cpu_layer_other_ms,cpu_driver_system_ms,other_programs_ms,clock_pct,limit_pct,frames,seconds,settings";

/// The local date and time: (`2026-12-17`, `19:05:09`, `20261217-190509`).
fn now_local() -> (String, String, String) {
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        year: u16,
        month: u16,
        weekday: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        ms: u16,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocalTime(time: *mut SystemTime);
    }
    let mut t = SystemTime::default();
    // SAFETY: a SYSTEMTIME to fill.
    unsafe { GetLocalTime(&mut t) };
    (
        format!("{:04}-{:02}-{:02}", t.year, t.month, t.day),
        format!("{:02}:{:02}:{:02}", t.hour, t.minute, t.second),
        format!("{:04}{:02}{:02}-{:02}{:02}{:02}", t.year, t.month, t.day, t.hour, t.minute, t.second),
    )
}

/// The result's lines for the menu and the log, and the run's file where it was written.
fn write(zone: &str, r: &Result, frames: &[f32]) -> (Vec<String>, Option<std::path::PathBuf>) {
    let f = |v: f32, d: usize| if v.is_finite() { format!("{v:.d$}") } else { "-".to_owned() };
    let bound = if r.card_busy.is_finite() && r.card_busy >= 95.0 { "GPU-bound" } else { "CPU-bound" };
    let settings: Vec<(String, String)> = SETTINGS.get().map(|l| l()).unwrap_or_default();
    let mut places: String = settings.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; ");
    let config = CONFIG.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if !config.is_empty() {
        places = format!("Plan={config}; {places}");
    }
    let lines = vec![
        format!(
            "{} fps, 1% low {} fps, 0.1% low {} fps; median {} ms, 99th {} ms, worst {} ms ({bound})",
            f(r.fps, 1),
            f(r.low1, 1),
            f(r.low01, 1),
            f(r.median, 1),
            f(r.p99, 1),
            f(r.worst, 0)
        ),
        format!(
            "Game update {} ms (no free core {} ms), render {} ms (no free core {} ms), submit {} ms",
            f(r.update_ms, 1),
            f(r.update_held_ms, 1),
            f(r.render_ms, 1),
            f(r.render_held_ms, 1),
            f(r.submit_ms, 1)
        ),
        format!(
            "GPU {} ms ({} % busy); CPU total {} ms a frame across all threads; clock {} % of base, limit {} %",
            f(r.card_ms, 1),
            f(r.card_busy, 0),
            f(r.cpu_total_ms, 0),
            f(r.speed, 0),
            f(r.limit, 0)
        ),
    ];
    let Some(dir) = folder() else { return (lines, None) };
    let (date, time, stamp) = now_local();
    let mut text = format!("Bandaid one-minute benchmark, {date} {time}, route {zone} ({:.1} s measured, {} frames)\n\n", r.seconds, r.frames);
    for l in &lines {
        text.push_str(l);
        text.push('\n');
    }
    text.push_str("\nProcessor time a frame by owner (ms):\n");
    for (name, ms) in super::sides::OWNER_NAMES.iter().zip(r.owners_ms) {
        text.push_str(&format!("  {name:<16} {}\n", f(ms, 1)));
    }
    text.push_str(&format!("  {:<16} {}\n", "all of the game", f(r.cpu_total_ms, 1)));
    text.push_str("\nThe menu's settings of the run:\n");
    for (k, v) in &settings {
        text.push_str(&format!("  {k}: {v}\n"));
    }
    text.push_str("\nThe run's LARP_ switches:\n");
    let mut vars: Vec<(String, String)> =
        std::env::vars().filter(|(k, _)| k.starts_with("LARP_")).collect();
    vars.sort();
    for (k, v) in &vars {
        text.push_str(&format!("  {k}={v}\n"));
    }
    if let Ok(exe) = std::env::current_exe() {
        let bytes = std::fs::metadata(&exe).map_or(0, |m| m.len());
        text.push_str(&format!("\nProgram: {} ({bytes} bytes)\n", exe.display()));
    }
    text.push_str("\nFrame times (ms), in order:\n");
    for chunk in frames.chunks(20) {
        text.push_str(&chunk.iter().map(|ms| format!("{ms:.1}")).collect::<Vec<_>>().join(" "));
        text.push('\n');
    }
    let key = BENCH_ZONES.iter().find(|z| z.1 == zone).map_or("route", |z| z.0);
    let file = dir.join(format!("bench-{stamp}-{key}{}.txt", config_tag()));
    let written = std::fs::write(&file, text).is_ok();
    // The table of every run.
    let csv = dir.join("benchmarks.csv");
    let new = !csv.is_file();
    let o = |k: usize| f(r.owners_ms[k], 1);
    let row = format!(
        "{date},{time},{key},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{:.1},\"{}\"\n",
        f(r.fps, 1),
        f(r.low1, 1),
        f(r.low01, 1),
        f(r.median, 2),
        f(r.p99, 2),
        f(r.worst, 1),
        f(r.update_ms, 2),
        f(r.update_held_ms, 2),
        f(r.render_ms, 2),
        f(r.render_held_ms, 2),
        f(r.submit_ms, 2),
        f(r.card_ms, 2),
        f(r.card_busy, 0),
        f(r.cpu_total_ms, 1),
        o(0),
        o(1),
        o(2),
        o(3),
        o(4),
        o(5),
        o(6),
        o(7),
        f(r.speed, 0),
        f(r.limit, 0),
        r.frames,
        r.seconds,
        places.replace('"', "'")
    );
    if let Ok(mut out) = std::fs::OpenOptions::new().create(true).append(true).open(&csv) {
        use std::io::Write;
        if new {
            let _ = writeln!(out, "{CSV_HEAD}");
        }
        let _ = out.write_all(row.as_bytes());
    }
    (lines, written.then_some(file))
}
