// The oplite F9 performance panel. (Port: the figures are read from the layer's counters; the glue is marked "port",
// and what the layer does not count is left out of the panel.)
//! The performance panel, in the output's corner: two columns,
//! in the colours of the F10 menu (background, accent and
//! opacity: `super::set_theme`).
//!
//! Left: the frame rate and frame time, whether the card or the processor
//! holds the frame back, the card's busy time, a graph of the last frames'
//! times with spikes marked, the frame-time statistics of the last minute,
//! the frame's stages as the layer times them; the processor (model, the
//! process's and the system's load, each processor's, cores, threads, L3);
//! the card (load, clock, temperature, power, fan from NVML on NVIDIA;
//! memory, driver, render and output size, upscaler, frame generation).
//! Right: memory (RAM, VRAM, the card's memory by the layer's pools),
//! loading and the runtime's counts. Compact: the top block only. F9 steps
//! hidden, whole, compact (`larp_hle`'s gameinput, through
//! `crate::overlay::perf`); `LARP_PERF_OVERLAY` shows it from the start
//! (`mini` the compact one).
//!
//! Hidden, a present reads one atomic here and the panel's thread sleeps
//! (parked, no wake-ups). Shown, each present notes its frame time in a
//! ring of atomics ([`frame`]) and the panel's own thread, four times a
//! second, reads the ring, the system's counters and the layer's, draws the
//! panel and hands it to the overlay, which it then also puts into an
//! upload buffer (`super::prepare`): the present only blends it. No lock of
//! the submission path is taken by the panel's thread.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use super::draw::{Canvas, Face, Rgb, fmt, mix};
use super::{NAME, accent, shade, tone};
use crate::overlay::perf::Size;
use crate::overlay::{Painter, Tone};

mod telemetry;

/// Toggles of the panel so far ([`STATES`] apart is one step); [`UNREAD`]
/// until the environment was read.
static TOGGLES: AtomicU32 = AtomicU32::new(UNREAD);
const UNREAD: u32 = u32::MAX;

/// [`TOGGLES`] modulo this says what shows: 0 nothing, 1 the whole panel,
/// 2 the compact one.
const STATES: u32 = 3;
const HIDDEN: u32 = 0;
const WHOLE: u32 = 1;
const COMPACT: u32 = 2;

/// [`TOGGLES`], read from the environment the first time. (Port: `LARP_PERF_OVERLAY` as the layer reads it: `0`
/// or `off` none, `mini`, `small` or `compact` the compact panel, anything else the whole one.)
fn toggles() -> u32 {
    let t = TOGGLES.load(Ordering::Acquire);
    if t != UNREAD {
        return t;
    }
    let start = match std::env::var("LARP_PERF_OVERLAY").unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "" | "0" | "off" => HIDDEN,
        "mini" | "small" | "compact" => COMPACT,
        _ => WHOLE,
    };
    let _ = TOGGLES.compare_exchange(UNREAD, start, Ordering::AcqRel, Ordering::Acquire);
    TOGGLES.load(Ordering::Acquire)
}

/// Held while the panel's thread hands a panel over, and while F9 hides
/// it: a panel made as it is hidden is not shown after.
static HANDING: Mutex<()> = Mutex::new(());

fn handing() -> MutexGuard<'static, ()> {
    HANDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Steps the panel: hidden, whole, compact, hidden.
pub(crate) fn toggle() {
    toggles();
    let _handing = handing();
    let now = TOGGLES.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    LAST_NS.store(0, Ordering::Relaxed);
    if now % STATES == HIDDEN {
        crate::overlay::hide_corner();
    } else {
        wake();
    }
}

/// Port: what shows, here's sizes (for its settings menu, `crate::overlay::perf::size`): the compact panel
/// is the small one, the whole panel the medium one.
pub(crate) fn size() -> Size {
    match toggles() % STATES {
        HIDDEN => Size::Off,
        COMPACT => Size::Small,
        _ => Size::Medium,
    }
}

/// Port: shows the panel at `size` from now on (the layer's settings menu, `crate::overlay::perf::set_size`), as F9
/// would after enough presses.
pub(crate) fn set_size(size: Size) {
    let t = toggles();
    let want = match size {
        Size::Off => HIDDEN,
        Size::Medium => WHOLE,
        Size::Small => COMPACT,
    };
    let _handing = handing();
    let ahead = (want + STATES - t % STATES) % STATES;
    if ahead == 0 {
        return;
    }
    TOGGLES.store(t + ahead, Ordering::Release);
    LAST_NS.store(0, Ordering::Relaxed);
    if want == HIDDEN {
        crate::overlay::hide_corner();
    } else {
        drop(_handing);
        wake();
    }
}

/// The frame line's figures of its last second, as f32 bits (NaN before the first): the card's busy share in
/// percent, the megabytes of title memory a frame copied, and, per frame, the frame's milliseconds, the card's idle
/// ones and the submitting thread's wait for the card ([`host_second`]).
static SECOND: [AtomicU32; 5] = [const { AtomicU32::new(u32::MAX) }; 5];

/// Port: the frame line's figures the layer gives its own panel (`crate::overlay::perf::second`).
pub(crate) fn second(busy_percent: Option<f64>, copied_mb: f64) {
    SECOND[0].store((busy_percent.unwrap_or(f64::NAN) as f32).to_bits(), Ordering::Relaxed);
    SECOND[1].store((copied_mb as f32).to_bits(), Ordering::Relaxed);
}

/// Port: the frame line's clock of the card, per frame of its last second: the frame's time, the card's idle time
/// (nothing of ours queued) and the submitting thread's wait for the card. Called by the host's meter next to
/// [`second`] (the line to add is not yet added: `host.rs` was not to be changed by it); until it is, the
/// card's time is the busy share of the frame and the panel judges the bound by the busy share alone.
#[allow(dead_code)]
pub(crate) fn host_second(frame_ms: f64, idle_ms: f64, stood_ms: f64) {
    for (slot, v) in SECOND[2..].iter().zip([frame_ms, idle_ms, stood_ms]) {
        slot.store((v as f32).to_bits(), Ordering::Relaxed);
    }
}

/// [`SECOND`] as it stands.
fn second_now() -> [f32; 5] {
    SECOND.each_ref().map(|v| f32::from_bits(v.load(Ordering::Relaxed)))
}

/// The last frames' times (ms, f32 bits), written by the present at
/// [`WRITTEN`] modulo the length, read by the panel's thread.
const RING: usize = 4096;
static RING_MS: [AtomicU32; RING] = [const { AtomicU32::new(0) }; RING];
static WRITTEN: AtomicU64 = AtomicU64::new(0);
/// The last frame's moment (ns since [`epoch`] plus one; 0 none).
static LAST_NS: AtomicU64 = AtomicU64::new(0);

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// One of the title's frames reached the host's present (on either path;
/// one thread at a time: the presenter's lock). (Port: also where the mouse is looked at for the panels' dragging,
/// `super::poll_mouse`.)
pub(crate) fn frame() {
    super::poll_mouse();
    if toggles() % STATES == HIDDEN {
        return;
    }
    start();
    let now = epoch().elapsed().as_nanos() as u64 + 1;
    let before = LAST_NS.swap(now, Ordering::Relaxed);
    if before != 0 && now > before {
        let n = WRITTEN.load(Ordering::Relaxed);
        RING_MS[n as usize % RING].store(((now - before) as f32 / 1e6).to_bits(), Ordering::Relaxed);
        WRITTEN.store(n + 1, Ordering::Release);
    }
}

/// The panel's thread, started the first time the panel shows.
static THREAD: OnceLock<std::thread::Thread> = OnceLock::new();

fn start() {
    THREAD.get_or_init(|| {
        let spawned = std::thread::Builder::new().name("larp-oplite-perf".into()).spawn(run);
        match spawned {
            Ok(handle) => handle.thread().clone(),
            Err(_) => std::thread::current(),
        }
    });
}

fn wake() {
    start();
    if let Some(t) = THREAD.get() {
        t.unpark();
    }
}

/// How often the panel is drawn anew.
const REFRESH: Duration = Duration::from_millis(250);

fn run() {
    // Below the game's threads: the panel waits, the game does not.
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    let mut state: Option<State> = None;
    loop {
        let t = toggles();
        if t % STATES == HIDDEN {
            std::thread::park();
            continue;
        }
        let began = Instant::now();
        let s = state.get_or_insert_with(State::new);
        s.sample(t);
        // Port: drawn here for the back buffer the present last had (`super::output`); for another one, or before
        // the first, drawn by the overlay's painter where it is asked for (`crate::overlay::copy`).
        let known = super::output();
        let compact = t % STATES == COMPACT;
        let view = Arc::new(s.view(known.map_or((0, 0), |(w, h, _)| (w, h)), compact));
        let ready = known.map(|(w, h, _)| ((w, h), Arc::new(draw_rgba(&view, w, h))));
        let painter = corner_painter(view, ready);
        let shown = {
            let _handing = handing();
            let current = TOGGLES.load(Ordering::Acquire) == t;
            if current {
                crate::overlay::show_painted_in_corner(painter);
            }
            current
        };
        if shown && known.is_some() {
            super::prepare(crate::overlay::Place::Corner);
        }
        std::thread::park_timeout(REFRESH.saturating_sub(began.elapsed()));
    }
}

/// Port: the panel as the overlay asks for it ([`crate::overlay::Painter`]): the one drawn for the back buffer of
/// `ready`, else drawn for the one asked for.
fn corner_painter(view: Arc<View>, ready: Option<((u32, u32), Arc<(u32, u32, Vec<[u8; 4]>)>)>) -> Painter {
    Arc::new(move |w, h| match &ready {
        Some((at, p)) if *at == (w, h) => Some((p.0, p.1, p.2.clone())),
        _ => Some(draw_rgba(&view, w, h)),
    })
}

/// Port: [`draw`] with each pixel as solid as the panels are (`super::with_alpha`).
fn draw_rgba(view: &View, width: u32, height: u32) -> (u32, u32, Vec<[u8; 4]>) {
    super::with_alpha(draw(view, width, height).0)
}

/// Between the panel and the output's edges, units.
const CORNER_INSET: f32 = 16.0;

/// The frames the rate and the frame time are of: the last second's.
const RATE_OVER_MS: f32 = 1000.0;
/// The frames the statistics are of: the last minute's.
const STATS_OVER_MS: f32 = 60_000.0;
/// The lows have a figure from this many frames on.
const LOWS_LEAST: usize = 100;
/// Frames in the graph.
const GRAPH: usize = 240;
/// Samples of the presents' count the shown rate is over (a second's).
const PRESENT_SAMPLES: usize = 5;

/// What the panel's thread keeps while it runs.
struct State {
    toggles: u32,
    read: u64,
    minute: VecDeque<f32>,
    minute_ms: f32,
    presents: VecDeque<(Instant, u64)>,
    cpu_info: telemetry::CpuInfo,
    cpu: telemetry::CpuLoad,
    cpu_now: telemetry::CpuNow,
    /// Port: the host's card (`telemetry::card`): its name and its own memory.
    card: Option<(String, u64)>,
    nvml: Option<telemetry::Nvml>,
    gpu_now: telemetry::GpuNow,
}

impl State {
    fn new() -> State {
        let card = telemetry::card();
        let name = card.as_ref().map_or("", |c| c.1.as_str());
        let nvml = card.as_ref().is_some_and(|c| c.0 == 0x10DE).then(|| telemetry::Nvml::open(name)).flatten();
        State {
            toggles: UNREAD,
            read: 0,
            minute: VecDeque::new(),
            minute_ms: 0.0,
            presents: VecDeque::new(),
            cpu_info: telemetry::cpu_info(),
            cpu: telemetry::CpuLoad::new(),
            cpu_now: telemetry::CpuNow::default(),
            card: card.map(|(_, name, memory)| (name, memory)),
            nvml,
            gpu_now: telemetry::GpuNow::default(),
        }
    }

    /// Takes the frames the ring has, and samples the system.
    fn sample(&mut self, toggles: u32) {
        let written = WRITTEN.load(Ordering::Acquire);
        if self.toggles != toggles {
            // Shown anew: the statistics start over.
            (self.toggles, self.read, self.minute_ms) = (toggles, written, 0.0);
            self.minute.clear();
            self.presents.clear();
        }
        let from = self.read.max(written.saturating_sub(RING as u64));
        for n in from..written {
            let ms = f32::from_bits(RING_MS[n as usize % RING].load(Ordering::Relaxed));
            self.minute.push_back(ms);
            self.minute_ms += ms;
        }
        self.read = written;
        while self.minute.len() > 1 && self.minute_ms - self.minute[0] >= STATS_OVER_MS {
            self.minute_ms -= self.minute.pop_front().unwrap_or(0.0);
        }
        self.presents.push_back((Instant::now(), crate::overlay::perf::presents()));
        if self.presents.len() > PRESENT_SAMPLES {
            self.presents.pop_front();
        }
        self.cpu_now = self.cpu.sample();
        if let Some(nvml) = &self.nvml {
            self.gpu_now = nvml.sample();
        }
    }

    /// The figures to draw, for a back buffer of `output`.
    fn view(&self, output: (u32, u32), compact: bool) -> View {
        let times: Vec<f32> = self.minute.iter().copied().collect();
        let (mut n, mut sum) = (0u32, 0.0f32);
        for &ms in times.iter().rev() {
            if sum >= RATE_OVER_MS {
                break;
            }
            (n, sum) = (n + 1, sum + ms);
        }
        let frame_ms = (n > 0).then(|| sum / n as f32);
        let fps = frame_ms.map(|ms| 1000.0 / ms.max(0.001));
        // Port: the rate shown with frame generation as the layer's panel has it (`crate::overlay::perf::generation`):
        // Streamline presents the generated frames itself, so its rate is the title's times the frames it shows.
        let (each, generator, _, streamline) = crate::overlay::perf::generation();
        let shown_fps = if streamline {
            fps.filter(|_| each > 1).map(|f| f * each as f32)
        } else {
            match (self.presents.front(), self.presents.back()) {
                (Some(&(t0, c0)), Some(&(t1, c1))) if each > 0 && t1 > t0 => {
                    Some((c1 - c0) as f32 / t1.duration_since(t0).as_secs_f32())
                }
                _ => None,
            }
        };
        // Port: the card's time per frame from the host's clock when it is given (`host_second`), else its busy
        // share of the frame.
        let [busy, copied, line_ms, idle, stood] = second_now();
        let gpu_ms = if line_ms.is_finite() && idle.is_finite() {
            Some((line_ms - idle).max(0.0))
        } else {
            frame_ms.filter(|_| busy.is_finite()).map(|ms| ms * busy / 100.0)
        };
        let waited = if stood.is_finite() { stood } else { 0.0 };
        let bound = frame_ms.filter(|_| !busy.is_nan()).map(|ms| bound(busy, waited, ms));
        let graph = times[times.len().saturating_sub(GRAPH)..].to_vec();
        let mut view = View {
            fps,
            frame_ms,
            shown_fps,
            bound,
            gpu_ms,
            graph,
            stats: stats(&times),
            stages: [("GPU", gpu_ms.unwrap_or(f32::NAN)), ("Waited for GPU", stood)]
                .into_iter()
                .filter(|(_, ms)| ms.is_finite() && *ms > 0.0)
                .collect(),
            compact,
            ..View::default()
        };
        if compact {
            return view;
        }
        // The processor.
        view.cpu = CpuView {
            name: self.cpu_info.name.clone(),
            cores: self.cpu_info.cores,
            threads: self.cpu_info.threads,
            l3: self.cpu_info.l3,
            process: self.cpu_now.process,
            system: self.cpu_now.system,
            each: self.cpu_now.each.clone(),
            // Port: the layer's thread placement is not told to the panel.
            placement: None,
        };
        // The card.
        let host = crate::host::host();
        let nvml = self.nvml.as_ref();
        let card = self.card.as_ref();
        let g = &self.gpu_now;
        let upscaling = crate::dlss::upscaler() != crate::dlss::OWN && output.0 > 0 && output.1 > 0;
        let render = upscaling.then(|| {
            let (w, h) = crate::dlss::render_size(output.0 as i32, output.1 as i32);
            (w.max(0) as u32, h.max(0) as u32)
        });
        view.gpu = GpuView {
            name: nvml.map(|n| n.name.clone()).or_else(|| card.map(|c| c.0.clone())).unwrap_or_default(),
            load: g.load.map(|l| (l as f32, "Load")).or_else(|| (!busy.is_nan()).then_some((busy, "Busy"))),
            rows: [
                g.clock_mhz.map(|c| ("Clock", format!("{} MHz", fmt::thousands(u64::from(c))))),
                g.temp_c.map(|t| ("Temperature", format!("{t} \u{B0}C"))),
                g.power_w.map(|(w, limit)| match limit {
                    Some(limit) => ("Power", format!("{w:.0} / {limit:.0} W")),
                    None => ("Power", format!("{w:.0} W")),
                }),
                g.fan.map(|f| ("Fan", fmt::fan(f, g.fan_rpm))),
            ]
            .into_iter()
            .flatten()
            .collect(),
            memory: nvml.map(|n| n.memory).filter(|&m| m > 0).or_else(|| card.map(|c| c.1)).unwrap_or(0),
            driver: nvml.map(|n| n.driver.clone()).unwrap_or_default(),
            render,
            output,
            upscaler: upscaler_text(render, output),
            frame_gen: if each > 1 { format!("FG {generator} {each}x") } else { "FG off".into() },
            // Port: the layer does not tell which Reflex mode the driver was given.
            reflex: String::new(),
        };
        // Memory.
        view.ram = telemetry::ram();
        if let Some(groups) = host.and_then(|h| h.video_memory_groups()) {
            let [budget, used] = [groups[0][0], groups[0][1]];
            let total = view.gpu.memory.max(budget);
            view.vram = Some((used, budget, total));
            view.pools = pools(used);
        }
        // Loading.
        if let Some([heaps, taken]) = crate::texheap::bytes() {
            view.loading.push(("Texture heaps".into(), format!("{} / {}", fmt::size(taken), fmt::size(heaps)), Shade::Text));
        }
        if copied.is_finite() {
            view.loading.push(("Title copies".into(), format!("{copied:.0} MB / frame"), Shade::Text));
        }
        // Runtime.
        let [made, loaded, making, waiting] = crate::pipeline::host_counts();
        let busy_tone = if waiting > 0 { Shade::Warn } else { Shade::Text };
        let queued = waiting.saturating_sub(making);
        let pipelines = if queued > 0 {
            format!("{making} making, {queued} queued \u{B7} {} made", fmt::thousands(made + loaded))
        } else {
            format!("{making} making \u{B7} {} made", fmt::thousands(made + loaded))
        };
        view.runtime.push(("Pipelines".into(), pipelines, busy_tone));
        let (hits, misses) = crate::shader_cache::counts();
        view.runtime.push((
            "Translations".into(),
            format!("{} cached \u{B7} {} misses", fmt::thousands(hits), fmt::thousands(misses)),
            Shade::Text,
        ));
        let [replaced, ..] = crate::shader_replace::counts();
        view.runtime.push(("Native shaders".into(), format!("{} in use", fmt::thousands(replaced)), Shade::Text));
        view.footer = format!(
            "{NAME} \u{B7} larp {} \u{B7} {} \u{B7} frame {}",
            env!("CARGO_PKG_VERSION"),
            fmt::clock(telemetry::session_seconds()),
            fmt::thousands(crate::frame::current())
        );
        view
    }
}

/// The upscaler and its mode, as the settings menu names them. (Port: the mode from the layer's render size,
/// `crate::dlss::render_size`, over the output's.)
fn upscaler_text(render: Option<(u32, u32)>, output: (u32, u32)) -> String {
    let u = crate::dlss::upscaler();
    let base = match u {
        crate::dlss::DLSS => "DLSS",
        crate::dlss::FSR => "FSR",
        crate::dlss::DLSS_RR => "DLSS RR",
        crate::dlss::XESS => "XeSS",
        crate::dlss::DITTO => "DittoSR",
        _ => return "Title's own TAA".into(),
    };
    let mode = render.filter(|_| output.0 > 0).map(|(w, _)| fmt::upscale_mode(w as f32 / output.0 as f32));
    match mode {
        Some(m) if m == "AA" && u == crate::dlss::DLSS => "DLAA".into(),
        Some(m) if m == "AA" => format!("{base} Native AA"),
        Some(m) => format!("{base} {m}"),
        None => base.into(),
    }
}

/// The card's memory by the layer's pools, largest first: each pool, the
/// free room of the layer's heaps, and what of `used` no pool names (the
/// driver's and everything else's).
fn pools(used: u64) -> Vec<(String, u64, Rgb)> {
    use crate::hostmem::Place;
    let a = crate::hostmem::now();
    let mut parts: Vec<(String, u64, Rgb)> =
        a.largest(Place::Card).into_iter().map(|(p, bytes)| (pool_name(p).to_string(), bytes, pool_colour(p))).collect();
    let free = a.free[Place::Card as usize];
    if free > 0 {
        parts.push(("Unused heap room".into(), free, FREE));
    }
    let unnamed = used.saturating_sub(a.total(Place::Card));
    if unnamed > 0 {
        parts.push(("Driver & other".into(), unnamed, UNNAMED));
    }
    parts.retain(|p| p.1 >= 1 << 20);
    parts.sort_by_key(|p| std::cmp::Reverse(p.1));
    parts
}

/// A pool's name on the panel (the log's, capitalised and shorter).
fn pool_name(pool: crate::hostmem::Pool) -> &'static str {
    use crate::hostmem::Pool;
    match pool {
        Pool::Streamed => "Streamed textures",
        Pool::Textures => "Texture objects",
        Pool::Copies => "Title mem copies",
        Pool::FedHeap => "Fed gfx heap",
        Pool::Geometry => "Geometry pieces",
        Pool::RayTracing => "Ray tracing",
        Pool::Bind => "Bind scratch",
        Pool::FrameGen => "Frame generation",
        Pool::Sharpen => "Sharpen, RR",
        Pool::Upload => "Upload, staging",
        Pool::ReadBack => "Read-backs",
        Pool::Diagnostics => "Diagnostics",
        Pool::AliasPool => "Alias pool",
    }
}

/// A pool's colour, distinct from the others' on the panel's dark ground.
fn pool_colour(pool: crate::hostmem::Pool) -> Rgb {
    use crate::hostmem::Pool;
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

const FREE: Rgb = [112, 132, 162];
const UNNAMED: Rgb = [96, 104, 122];
/// The rate frame generation shows at.
const GENERATED: Rgb = [132, 204, 148];
/// Spikes, and figures that are too high.
const BAD: Rgb = [255, 98, 124];

/// Which side holds the frame back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bound {
    Gpu,
    Cpu,
}

/// The card is the bound when it is busy nearly all the frame by the
/// layer's clock, or the submitting thread waits for it a good part of the
/// frame; else the processor (the title's threads and the layer's) is.
fn bound(busy_percent: f32, waited_ms: f32, frame_ms: f32) -> Bound {
    if busy_percent >= 90.0 || waited_ms >= 0.15 * frame_ms { Bound::Gpu } else { Bound::Cpu }
}

/// The frame-time statistics of a window of frames.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Stats {
    avg_ms: f32,
    /// The rates of the slowest hundredth and thousandth (each as the mean
    /// of those frames' times), once there are [`LOWS_LEAST`] frames.
    low_1: Option<f32>,
    low_01: Option<f32>,
    min_ms: f32,
    max_ms: f32,
    p99_ms: f32,
}

fn stats(times: &[f32]) -> Option<Stats> {
    if times.is_empty() {
        return None;
    }
    let mut sorted = times.to_vec();
    sorted.sort_by(f32::total_cmp);
    let n = sorted.len();
    let low = |share: f32| {
        let k = ((n as f32 * share).ceil() as usize).max(1);
        1000.0 / (sorted[n - k..].iter().sum::<f32>() / k as f32).max(0.001)
    };
    let enough = n >= LOWS_LEAST;
    Some(Stats {
        avg_ms: sorted.iter().sum::<f32>() / n as f32,
        low_1: enough.then(|| low(0.01)),
        low_01: enough.then(|| low(0.001)),
        min_ms: sorted[0],
        max_ms: sorted[n - 1],
        p99_ms: sorted[((n as f32 * 0.99).ceil() as usize).clamp(1, n) - 1],
    })
}

/// A row's value colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shade {
    Text,
    Warn,
}

#[derive(Default)]
struct CpuView {
    name: String,
    cores: u32,
    threads: u32,
    l3: u64,
    process: f32,
    system: f32,
    each: Vec<f32>,
    /// The frame threads' processors and the slow cores (0: none).
    placement: Option<(u64, u64)>,
}

#[derive(Default)]
struct GpuView {
    name: String,
    /// Percent, and what it is ("Load" from the driver, "Busy" by the
    /// layer's own clock).
    load: Option<(f32, &'static str)>,
    rows: Vec<(&'static str, String)>,
    memory: u64,
    driver: String,
    render: Option<(u32, u32)>,
    output: (u32, u32),
    upscaler: String,
    frame_gen: String,
    /// Port: none (left out) where the mode is not known.
    reflex: String,
}

/// Everything the panel shows, gathered before drawing.
#[derive(Default)]
struct View {
    compact: bool,
    fps: Option<f32>,
    frame_ms: Option<f32>,
    shown_fps: Option<f32>,
    bound: Option<Bound>,
    gpu_ms: Option<f32>,
    graph: Vec<f32>,
    stats: Option<Stats>,
    stages: Vec<(&'static str, f32)>,
    cpu: CpuView,
    gpu: GpuView,
    /// Working set, commit, the PC's memory in use and all of it.
    ram: [u64; 4],
    /// The card's memory in use, budget and all of it.
    vram: Option<(u64, u64, u64)>,
    pools: Vec<(String, u64, Rgb)>,
    loading: Vec<(String, String, Shade)>,
    runtime: Vec<(String, String, Shade)>,
    footer: String,
}

/// The panel's colours, from the menu's theme.
struct Theme {
    ground: Rgb,
    card: Rgb,
    track: Rgb,
    rule: Rgb,
    head: Rgb,
    text: Rgb,
    dim: Rgb,
    value: Rgb,
    accent: Rgb,
    warn: Rgb,
}

impl Theme {
    fn now() -> Theme {
        Theme {
            ground: shade(0),
            card: shade(9),
            track: shade(24),
            rule: shade(20),
            head: tone(Tone::Heading),
            text: tone(Tone::Text),
            // Labels a little brighter than the menu's dim tone: they are
            // read across the room on a dark ground.
            dim: [172, 180, 194],
            value: tone(Tone::Value),
            accent: accent(),
            warn: tone(Tone::Fixed),
        }
    }

    fn shade(&self, s: Shade) -> Rgb {
        match s {
            Shade::Text => self.text,
            Shade::Warn => self.warn,
        }
    }
}

/// Layout, in units (a unit is `scale` pixels).
const PAD: f32 = 18.0;
const COLUMN: f32 = 470.0;
const ROW: f32 = 25.0;
/// Text sizes: values, labels, small print, section titles.
const VALUE: f32 = 0.95;
const LABEL: f32 = 0.85;
const SMALL: f32 = 0.75;

/// Draws `view` for a back buffer `width` x `height`: the picture and the
/// scale it is drawn at.
fn draw(view: &View, width: u32, height: u32) -> (super::Painted, f32) {
    let theme = Theme::now();
    let w = if view.compact { 2.0 * PAD + COLUMN } else { 4.0 * PAD + 2.0 * COLUMN + 1.0 };
    let h = lay_out(&mut Canvas::measure(), &theme, view);
    let scale = panel_scale(super::panel_size_factor(), (w, h), (width, height));
    let mut c = Canvas::new(w, h, scale, theme.ground);
    // Our own plate as the ground (`super::plate_under`).
    super::plate_under(&mut c.pixels, c.width, c.height);
    super::picture_under(&mut c.pixels, c.width, c.height);
    lay_out(&mut c, &theme, view);
    (c.picture(), scale)
}

/// The scale the panel is drawn at: a unit a pixel for each 1440 rows of
/// the output (text as large on any output as on a 1440p screen), times the
/// size picked in the menu (`factor`), in eighths; smaller until the panel
/// and its inset fit the output.
fn panel_scale(factor: f32, size: (f32, f32), output: (u32, u32)) -> f32 {
    // By the screen's scale, `super::screen_scale`.
    let mut s = super::screen_scale(output.0, output.1, factor);
    let fits = |s: f32| (size.0 + 2.0 * CORNER_INSET) * s <= output.0 as f32 && (size.1 + 2.0 * CORNER_INSET) * s <= output.1 as f32;
    while s > 0.25 && !fits(s) {
        s -= 0.125;
    }
    s
}

/// Draws the panel's parts; returns its height.
fn lay_out(c: &mut Canvas, t: &Theme, v: &View) -> f32 {
    let (w, h) = (c.width as f32 / c.scale, c.height as f32 / c.scale);
    // No square line around the panel: its corners are rounded, `super::with_alpha`.
    let x = PAD;
    let mut left = top_block(c, t, v, x, PAD);
    if v.compact {
        c.text(x, left, SMALL, NAME, t.dim);
        return left + ROW + PAD - 6.0;
    }
    left = cpu_block(c, t, v, x, left + 10.0);
    left = gpu_block(c, t, v, x, left + 10.0);
    let right_x = 3.0 * PAD + COLUMN + 1.0;
    let right = memory_block(c, t, v, right_x, PAD);
    let right = rows_block(c, t, "Loading", &v.loading, right_x, right + 10.0);
    let mut right = rows_block(c, t, "Runtime", &v.runtime, right_x, right + 10.0);
    c.text(right_x, right + 2.0, SMALL, &v.footer, t.dim);
    right += ROW;
    let bottom = left.max(right) + PAD - 6.0;
    if c.width > 0 {
        c.rect(2.0 * PAD + COLUMN, PAD, 1.0, bottom - 2.0 * PAD, t.rule);
    }
    bottom
}

/// A section's title: a short bar in the accent, the title, and `right`
/// at the column's right edge. Returns the next row's top.
fn header(c: &mut Canvas, t: &Theme, x: f32, y: f32, title: &str, right: &str) -> f32 {
    c.round_rect(x, y + 3.0, 3.0, 14.0, 1.5, t.accent);
    let w = c.write(Face::Strong, x + 10.0, y + 1.0, VALUE, title, t.head);
    if !right.is_empty() {
        let right = c.fit(Face::Text, LABEL, right, COLUMN - w - 24.0);
        c.text_right(x + COLUMN, y + 2.5, LABEL, &right, t.text);
    }
    y + 28.0
}

/// A label at the left and its value at the right of the column.
fn row(c: &mut Canvas, t: &Theme, x: f32, y: f32, label: &str, value: &str, colour: Rgb) -> f32 {
    c.text(x, y + 2.0, LABEL, label, t.dim);
    c.text_right(x + COLUMN, y + 2.0, LABEL, value, colour);
    y + ROW
}

fn top_block(c: &mut Canvas, t: &Theme, v: &View, x: f32, y: f32) -> f32 {
    // The rate, large; after it FPS, and the rate shown with frame generation.
    const BIG: f32 = 2.4;
    let fps = v.fps.map_or("-".to_string(), |f| format!("{f:.0}"));
    let after = x + c.write(Face::Strong, x, y - 4.0, BIG, &fps, t.head) + 6.0;
    c.text(after, y + 6.0, LABEL, "FPS", t.value);
    if let Some(shown) = v.shown_fps {
        c.text(after, y + 24.0, SMALL, &format!("{shown:.0} shown"), GENERATED);
    }
    let ms = v.frame_ms.map_or("- ms".to_string(), |ms| format!("{} ms", fmt::ms(ms)));
    c.write_right(Face::Strong, x + COLUMN, y, 1.3, &ms, t.head);
    // The bound, as a pill, and the card's busy time per frame.
    let mut right = x + COLUMN;
    if let Some(gpu) = v.gpu_ms {
        right = c.text_right(right, y + 29.0, LABEL, &format!("GPU {} ms", fmt::ms(gpu)), t.text) - 8.0;
    }
    if let Some(bound) = v.bound {
        let tag = match bound {
            Bound::Gpu => "GPU-bound",
            Bound::Cpu => "CPU-bound",
        };
        let tw = c.width(Face::Text, SMALL, tag);
        c.round_rect(right - tw - 14.0, y + 27.0, tw + 14.0, 19.0, 9.5, mix(t.accent, t.ground, 0.65));
        c.text(right - tw - 7.0, y + 30.0, SMALL, tag, t.value);
    }
    let mut y = y + 52.0;
    // The graph: the last frames' times, a spike (half again the median and
    // more) in its own colour; the top a round 10 ms above the longest.
    const GH: f32 = 72.0;
    c.round_rect(x, y, COLUMN, GH, 6.0, t.card);
    let mut sorted = v.graph.clone();
    sorted.sort_by(f32::total_cmp);
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let longest = sorted.last().copied().unwrap_or(0.0);
    let top = ((longest.max(1000.0 / 30.0) * 1.1) / 10.0).ceil() * 10.0;
    let (gx, gy, gw, gh) = (x + 4.0, y + 6.0, COLUMN - 8.0, GH - 10.0);
    c.rect(gx, gy + gh / 2.0, gw, 0.75, mix(t.card, t.dim, 0.25));
    c.graph(gx, gy, gw, gh, &v.graph, top, t.value, (t.accent, 0.18), |ms| ms > 1.5 * median && ms > 4.0, BAD);
    c.text(x + 8.0, y + 4.0, SMALL, &format!("{top:.0} ms"), t.dim);
    c.text(x + 8.0, gy + gh / 2.0 + 2.0, SMALL, &format!("{:.0}", top / 2.0), t.dim);
    c.text_right(x + COLUMN - 8.0, y + GH - 16.0, SMALL, &format!("{} frames", v.graph.len()), t.dim);
    y += GH + 10.0;
    // The statistics of the last minute: three to a row, value over label.
    let s = v.stats;
    let dash = || "-".to_string();
    let warn_max = s.is_some_and(|s| s.max_ms > 2.0 * s.avg_ms.max(1.0));
    let cells: [(String, &str, Rgb); 6] = [
        (s.map_or_else(dash, |s| fmt::ms(s.avg_ms)), "Avg ms", t.head),
        (s.and_then(|s| s.low_1).map_or_else(dash, |f| format!("{f:.0}")), "1% low fps", t.head),
        (s.and_then(|s| s.low_01).map_or_else(dash, |f| format!("{f:.0}")), "0.1% low fps", t.head),
        (s.map_or_else(dash, |s| fmt::ms(s.min_ms)), "Min ms", t.head),
        (s.map_or_else(dash, |s| fmt::ms(s.max_ms)), "Max ms", if warn_max { t.warn } else { t.head }),
        (s.map_or_else(dash, |s| fmt::ms(s.p99_ms)), "99th pct ms", t.head),
    ];
    for (i, (value, label, colour)) in cells.iter().enumerate() {
        let (cx, cy) = (x + (i % 3) as f32 * COLUMN / 3.0, y + (i / 3) as f32 * 42.0);
        c.write(Face::Strong, cx, cy, 1.1, value, *colour);
        c.text(cx, cy + 21.0, SMALL, label, t.dim);
    }
    y += 2.0 * 42.0 + 4.0;
    // The frame's stages as the layer times them, laid end to end.
    if !v.stages.is_empty() {
        let total: f32 = v.stages.iter().map(|s| s.1).sum();
        c.text(x, y + 2.0, LABEL, "Latency (layer's stages, est.)", t.text);
        c.text_right(x + COLUMN, y + 2.0, LABEL, &format!("{} ms", fmt::ms(total)), t.head);
        y += ROW;
        let colours = [t.accent, mix(t.accent, [255, 255, 255], 0.45), mix(t.accent, t.ground, 0.45)];
        let parts: Vec<(f32, Rgb)> =
            v.stages.iter().zip(colours).map(|(s, colour)| (s.1 / total.max(0.001), colour)).collect();
        c.segments(x, y, COLUMN, 8.0, &parts, t.track);
        y += 14.0;
        let mut lx = x;
        for ((name, ms), (_, colour)) in v.stages.iter().zip(&parts) {
            c.round_rect(lx, y + 4.5, 9.0, 9.0, 4.5, *colour);
            lx += 11.0 + c.text(lx + 11.0, y + 2.0, SMALL, &format!("{name} {}", fmt::ms(*ms)), t.dim) + 12.0;
        }
        y += ROW;
    }
    y
}

fn cpu_block(c: &mut Canvas, t: &Theme, v: &View, x: f32, y: f32) -> f32 {
    let cpu = &v.cpu;
    let mut y = header(c, t, x, y, "CPU", &cpu.name);
    // Two ring gauges, then a bar per processor.
    let gauge = |c: &mut Canvas, cx: f32, part: f32, label: &str, colour: Rgb| {
        c.ring(cx, y + 28.0, 26.0, 6.0, part / 100.0, colour, t.track);
        let p = format!("{part:.0}%");
        let (pw, lw) = (c.width(Face::Strong, LABEL, &p), c.width(Face::Text, SMALL, label));
        c.write(Face::Strong, cx - pw / 2.0, y + 21.0, LABEL, &p, t.head);
        c.text(cx - lw / 2.0, y + 60.0, SMALL, label, t.dim);
    };
    gauge(c, x + 28.0, cpu.process, "Process", t.accent);
    gauge(c, x + 94.0, cpu.system, "System", t.value);
    let bars_x = x + 136.0;
    let n = cpu.each.len().max(1) as f32;
    let gap = if n > 32.0 { 1.0 } else { 3.0 };
    let bw = ((COLUMN - (bars_x - x)) - gap * (n - 1.0)) / n;
    let bound = cpu.placement.map_or(0, |p| p.0);
    for (i, &load) in cpu.each.iter().enumerate() {
        let bx = bars_x + i as f32 * (bw + gap);
        let (top, bh) = (y + 2.0, 70.0);
        c.round_rect(bx, top, bw, bh, 1.5, t.track);
        let colour = if load >= 90.0 {
            t.warn
        } else if bound >> i & 1 != 0 {
            t.accent
        } else {
            t.value
        };
        let fill = bh * load / 100.0;
        c.rect(bx, top + bh - fill, bw, fill, colour);
    }
    y += 78.0;
    let mut facts = Vec::new();
    if cpu.cores > 0 {
        facts.push(format!("{} cores", cpu.cores));
    }
    if cpu.threads > 0 {
        facts.push(format!("{} threads", cpu.threads));
    }
    if cpu.l3 > 0 {
        facts.push(format!("L3 {}", fmt::size(cpu.l3)));
    }
    c.text(x, y + 2.0, LABEL, &facts.join(" \u{B7} "), t.dim);
    y += ROW;
    match cpu.placement {
        Some((frame, slow)) if frame != 0 => {
            let w = c.text(x, y + 2.0, LABEL, "Placement on", t.value);
            let line = c.fit(Face::Text, LABEL, &format!("Frame {}", fmt::processors(frame)), COLUMN - w - 12.0);
            c.text(x + w + 12.0, y + 2.0, LABEL, &line, t.text);
            y += ROW;
            if slow != 0 {
                let line = c.fit(Face::Text, LABEL, &format!("Pipeline workers {}", fmt::processors(slow)), COLUMN);
                c.text(x, y + 2.0, LABEL, &line, t.dim);
                y += ROW;
            }
        }
        Some(_) => {
            c.text(x, y + 2.0, LABEL, "Placement off \u{B7} all cores", t.dim);
            y += ROW;
        }
        None => {}
    }
    y
}

fn gpu_block(c: &mut Canvas, t: &Theme, v: &View, x: f32, y: f32) -> f32 {
    let g = &v.gpu;
    let mut y = header(c, t, x, y, "GPU", &g.name);
    let rows_x = x + 80.0;
    let rows_h = g.rows.len() as f32 * ROW;
    if let Some((load, label)) = g.load {
        c.ring(x + 28.0, y + 28.0, 26.0, 6.0, load / 100.0, t.accent, t.track);
        let p = format!("{load:.0}%");
        let (pw, lw) = (c.width(Face::Strong, LABEL, &p), c.width(Face::Text, SMALL, label));
        c.write(Face::Strong, x + 28.0 - pw / 2.0, y + 21.0, LABEL, &p, t.head);
        c.text(x + 28.0 - lw / 2.0, y + 60.0, SMALL, label, t.dim);
    }
    for (i, (label, value)) in g.rows.iter().enumerate() {
        let ry = y + i as f32 * ROW;
        c.text(rows_x, ry + 2.0, LABEL, label, t.dim);
        c.text_right(x + COLUMN, ry + 2.0, LABEL, value, t.text);
    }
    if g.load.is_some() || !g.rows.is_empty() {
        y += rows_h.max(78.0);
    }
    let mut facts = Vec::new();
    if g.memory > 0 {
        facts.push(format!("{:.0} GB", fmt::gb(g.memory)));
    }
    if !g.driver.is_empty() {
        facts.push(format!("driver {}", g.driver));
    }
    if !facts.is_empty() {
        c.text(x, y + 2.0, LABEL, &facts.join(" \u{B7} "), t.dim);
        y += ROW;
    }
    let size = match g.render {
        Some((rw, rh)) => format!("{rw}x{rh} -> {}x{}", g.output.0, g.output.1),
        None => format!("{}x{}", g.output.0, g.output.1),
    };
    c.text(x, y + 2.0, LABEL, &size, t.text);
    c.text_right(x + COLUMN, y + 2.0, LABEL, &g.upscaler, t.value);
    y += ROW + 2.0;
    let mut px = x;
    for pill in [g.reflex.as_str(), g.frame_gen.as_str()].into_iter().filter(|p| !p.is_empty()) {
        let on = !pill.ends_with("off");
        let tw = c.width(Face::Text, SMALL, pill);
        c.round_rect(px, y, tw + 14.0, 19.0, 9.5, if on { mix(t.accent, t.ground, 0.65) } else { t.track });
        c.text(px + 7.0, y + 3.0, SMALL, pill, if on { t.value } else { t.dim });
        px += tw + 22.0;
    }
    y + 24.0
}

fn memory_block(c: &mut Canvas, t: &Theme, v: &View, x: f32, y: f32) -> f32 {
    let mut y = header(c, t, x, y, "Memory", "");
    // RAM: the process's working set, its commit, the PC's in use of all.
    let [ws, commit, used, total] = v.ram;
    c.write(Face::Strong, x, y + 1.0, VALUE, "RAM", t.head);
    let figures = format!(
        "{:.1} GB \u{B7} commit {:.1} \u{B7} system {:.1} / {:.1} GB",
        fmt::gb(ws),
        fmt::gb(commit),
        fmt::gb(used),
        fmt::gb(total)
    );
    c.text_right(x + COLUMN, y + 3.0, SMALL, &figures, t.dim);
    y += ROW;
    let of = |b: u64| if total > 0 { b as f32 / total as f32 } else { 0.0 };
    c.segments(x, y, COLUMN, 8.0, &[(of(ws), t.accent), (of(used.saturating_sub(ws)), mix(t.accent, t.track, 0.6))], t.track);
    y += 18.0;
    // VRAM: in use, the budget (a mark) and all of it.
    if let Some((used, budget, total)) = v.vram {
        c.write(Face::Strong, x, y + 1.0, VALUE, "VRAM", t.head);
        let figures =
            format!("{:.1} GB \u{B7} budget {:.1} \u{B7} total {:.1} GB", fmt::gb(used), fmt::gb(budget), fmt::gb(total));
        c.text_right(x + COLUMN, y + 3.0, SMALL, &figures, if used > budget { t.warn } else { t.dim });
        y += ROW;
        let scale = total.max(used).max(1) as f32;
        c.bar(x, y, COLUMN, 8.0, used as f32 / scale, t.value, t.track);
        c.rect(x + COLUMN * (budget as f32 / scale).min(1.0) - 1.0, y - 3.0, 2.0, 14.0, t.head);
        y += 18.0;
        // The pools: a bar of them laid end to end, then two columns of them.
        let named: u64 = v.pools.iter().map(|p| p.1).sum();
        c.write(Face::Strong, x, y + 1.0, VALUE, "VRAM pools", t.head);
        c.text_right(x + COLUMN, y + 3.0, SMALL, &format!("{:.1} / {:.1} GB", fmt::gb(named), fmt::gb(total)), t.dim);
        y += ROW;
        let parts: Vec<(f32, Rgb)> = v.pools.iter().map(|p| (p.1 as f32 / scale, p.2)).collect();
        c.segments(x, y, COLUMN, 10.0, &parts, t.track);
        y += 18.0;
        let half = (COLUMN - 16.0) / 2.0;
        for (i, (name, bytes, colour)) in v.pools.iter().enumerate() {
            let (lx, ly) = (x + (i % 2) as f32 * (half + 16.0), y + (i / 2) as f32 * 19.0);
            c.round_rect(lx, ly + 4.5, 9.0, 9.0, 4.5, *colour);
            let left = c.text_right(lx + half, ly + 2.0, SMALL, &fmt::size(*bytes), t.text);
            let name = c.fit(Face::Text, SMALL, name, left - lx - 18.0);
            c.text(lx + 12.0, ly + 2.0, SMALL, &name, t.dim);
        }
        y += v.pools.len().div_ceil(2) as f32 * 19.0 + 4.0;
    }
    y
}

fn rows_block(c: &mut Canvas, t: &Theme, title: &str, rows: &[(String, String, Shade)], x: f32, y: f32) -> f32 {
    if rows.is_empty() {
        return y - 10.0;
    }
    let mut y = header(c, t, x, y, title, "");
    for (label, value, shade) in rows {
        y = row(c, t, x, y, label, value, t.shade(*shade));
    }
    y
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_statistics_of_a_window() {
        let mut times = vec![10.0f32; 990];
        times.extend([50.0f32; 10]);
        let s = stats(&times).unwrap();
        assert!((s.avg_ms - 10.4).abs() < 1e-3);
        assert_eq!(s.min_ms, 10.0);
        assert_eq!(s.max_ms, 50.0);
        assert!((s.low_1.unwrap() - 20.0).abs() < 1e-3);
        assert_eq!(s.p99_ms, 10.0);
        assert_eq!(stats(&[16.0, 17.0]).unwrap().low_1, None);
        assert_eq!(stats(&[]), None);
    }

    #[test]
    fn the_bound_follows_the_cards_busy_share_and_the_waits() {
        assert_eq!(bound(95.0, 0.0, 16.0), Bound::Gpu);
        assert_eq!(bound(60.0, 4.0, 16.0), Bound::Gpu);
        assert_eq!(bound(60.0, 0.5, 16.0), Bound::Cpu);
    }

    #[test]
    fn the_scale_grows_with_the_output_and_the_panel_fits() {
        let size = (1013.0, 800.0);
        assert_eq!(panel_scale(1.0, size, (2560, 1440)), 1.0);
        assert_eq!(panel_scale(1.0, size, (3840, 2160)), 1.5);
        let s = panel_scale(1.0, size, (1280, 720));
        assert!((size.1 + 32.0) * s <= 720.0, "{s}");
    }
}
