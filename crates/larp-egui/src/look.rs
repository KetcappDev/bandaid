//! `LARP_MENU_LOOK=oplite`: the F9 performance panel ([`PerfView`], kept as [`Perf`]), the F8 window of the logical
//! processors ([`CoresView`], kept as [`Cores`]), the pipelines' pill at the top ([`Top`]) and the strips' places
//! ([`set_strips`], [`strip_rect`]), drawn in the in-game demo's look (`crate::scene`). Each is made where its figures
//! change and kept; a frame ([`crate::Ui::frame_look`]) only points at them, and draws anew only when one of them
//! changed (or something still moves).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Where the menu and the panels go, and how large: the menu's scale (the output's: 1 on a 2560 x 1440 output), the
/// F9 panel's before it is made smaller to fit (the output's scale times the panel size picked), the panel's margin
/// from the output's edges in pixels and its corner, the F8 window's corner, and the panels' ground: its colour and
/// its strength (0..1, the panel opacity picked).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Place {
    pub menu_scale: f32,
    pub panel_scale: f32,
    pub margin: f32,
    pub right: i32,
    pub bottom: i32,
    pub cores_right: i32,
    pub cores_bottom: i32,
    /// The panels' ground colour (the demo's for the panel colour picked).
    pub ground: [u8; 3],
    /// The panel opacity picked, 0..1 (the ground is laid at 0.7 + 0.25 of it).
    pub opacity: f32,
}

impl Default for Place {
    fn default() -> Self {
        Place {
            menu_scale: 1.0,
            panel_scale: 1.0,
            margin: 12.0,
            right: 0,
            bottom: 0,
            cores_right: 1,
            cores_bottom: 0,
            ground: DEFAULT_GROUND,
            opacity: 0.5,
        }
    }
}

/// The panels' ground when no colour was picked: the old F9 panel's grey.
pub const DEFAULT_GROUND: [u8; 3] = [48, 51, 54];

/// The ground for a panel colour by its key in the menu's file (`None`: the default), as the demo maps them.
pub fn ground_of(key: Option<&str>) -> [u8; 3] {
    match key.unwrap_or("") {
        "black" => [15, 16, 21],
        "plum" => [42, 24, 38],
        "graphite" => [34, 34, 36],
        "navy" => [18, 24, 44],
        "petrol" => [14, 36, 40],
        "forest" => [18, 36, 24],
        "wine" => [44, 16, 24],
        "violet" => [32, 22, 50],
        "brown" => [38, 28, 20],
        "midnight" => [14, 16, 32],
        _ => DEFAULT_GROUND,
    }
}

/// The pipelines' progress at the top, drawn as a pill: its words, the count and the part done (0..1).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Top {
    pub title: String,
    pub count: String,
    pub part: f32,
}

static SERIAL: AtomicU64 = AtomicU64::new(1);

/// A number no other kept view has, so that a frame tells a new one from the one it drew.
pub(crate) fn serial() -> u64 {
    SERIAL.fetch_add(1, Ordering::Relaxed)
}

// ---- the F8 window ----------------------------------------------------------------------------

/// The F8 window's figures: the logical processors and the processor side of the last frames.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CoresView {
    /// Each logical processor's load now, percent.
    pub busy: Vec<f32>,
    /// Each logical processor's load by owner: per processor, each owner's share of its time (0..1), in the order of
    /// `owner_names` (empty: not known).
    pub owners: Vec<Vec<f32>>,
    /// The owners' names and colours.
    pub owner_names: Vec<String>,
    pub owner_colours: Vec<[u8; 3]>,
    /// Each logical processor is of the slower class.
    pub slow: Vec<bool>,
    /// The PC has two classes of processor.
    pub classes: bool,
    /// The processor side's ms of each of the last frames, oldest first, and the half second each fell in (an index
    /// into `samples`; `None`: not measured yet).
    pub graph: Vec<(f32, Option<usize>)>,
    /// Half-second samples of each logical processor's load, percent, oldest first; each as long as `busy`.
    pub samples: Vec<Vec<f32>>,
    /// The biggest threads counted as the layer's other, biggest first: (name, a pool's threads together with their
    /// number as `#`, and what it does where known; ms a second over all of them, smoothed; how many threads).
    pub layer_top: Vec<(String, f32, u32)>,
}

/// A [`CoresView`] kept for the drawing. Made where the figures change.
#[derive(Clone, Debug)]
pub struct Cores {
    pub(crate) view: CoresView,
    pub(crate) serial: u64,
}

impl Cores {
    pub fn new(v: &CoresView) -> Cores {
        Cores { view: v.clone(), serial: serial() }
    }
}

// ---- the F9 panel ------------------------------------------------------------------------------------------------

/// Which side holds the frame back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bound {
    Gpu,
    Cpu,
}

/// The card is the bound when it is busy nearly all the frame by the layer's clock, or the submitting thread waits for
/// it a good part of the frame; else the processor is.
pub fn bound(busy_percent: f32, waited_ms: f32, frame_ms: f32) -> Bound {
    if busy_percent >= 90.0 || waited_ms >= 0.15 * frame_ms { Bound::Gpu } else { Bound::Cpu }
}

/// The frame-time statistics of a window of frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stats {
    pub avg_ms: f32,
    /// The rates of the slowest hundredth and thousandth (each as the mean of those frames' times), once there are
    /// 100 frames.
    pub low_1: Option<f32>,
    pub low_01: Option<f32>,
    pub min_ms: f32,
    pub max_ms: f32,
    pub p99_ms: f32,
}

pub fn stats(times: &[f32]) -> Option<Stats> {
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
    let enough = n >= 100;
    Some(Stats {
        avg_ms: sorted.iter().sum::<f32>() / n as f32,
        low_1: enough.then(|| low(0.01)),
        low_01: enough.then(|| low(0.001)),
        min_ms: sorted[0],
        max_ms: sorted[n - 1],
        p99_ms: sorted[((n as f32 * 0.99).ceil() as usize).clamp(1, n) - 1],
    })
}

/// Number formatting the panel's figures share.
pub mod fmt {
    /// `n` with a comma between each three digits.
    pub fn thousands(n: u64) -> String {
        let digits = n.to_string();
        let mut out = String::with_capacity(digits.len() + digits.len() / 3);
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(c);
        }
        out
    }

    /// Bytes as GB with a decimal from 1 GB on, else as MB.
    pub fn size(bytes: u64) -> String {
        if bytes >= 1 << 30 { format!("{:.1} GB", bytes as f64 / f64::from(1u32 << 30)) } else { format!("{} MB", bytes >> 20) }
    }

    /// Seconds as `hh:mm:ss`.
    pub fn clock(seconds: u64) -> String {
        format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
    }

    /// The quality mode an upscaler's render scale (render side over output side) is named by; a scale that is none
    /// of them as its percent.
    pub fn upscale_mode(scale: f32) -> String {
        const MODES: [(f32, &str); 5] =
            [(1.0, "AA"), (2.0 / 3.0, "Quality"), (0.58, "Balanced"), (0.5, "Performance"), (1.0 / 3.0, "Ultra Performance")];
        MODES
            .iter()
            .find(|(s, _)| (s - scale).abs() < 0.01)
            .map_or_else(|| format!("{:.0}%", scale * 100.0), |(_, name)| (*name).to_string())
    }

    /// A time in ms: a decimal under 100.
    pub fn ms(v: f32) -> String {
        if !v.is_finite() {
            "-".to_owned()
        } else if v < 99.95 {
            format!("{v:.1}")
        } else {
            format!("{v:.0}")
        }
    }

    /// Bytes as GB with a decimal, no unit.
    pub fn gb(bytes: u64) -> String {
        format!("{:.1}", bytes as f64 / f64::from(1u32 << 30))
    }
}

/// The processor's part of the panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CpuView {
    pub name: String,
    pub cores: u32,
    pub threads: u32,
    pub l3: u64,
    /// The process's and the system's load, percent.
    pub process: f32,
    pub system: f32,
    /// Each logical processor's load, percent.
    pub each: Vec<f32>,
    /// The frame threads' processors and the slow cores' (bit masks), where placement is told.
    pub placement: Option<(u64, u64)>,
}

/// The card's part of the panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GpuView {
    pub name: String,
    /// Percent, and what it is ("Load" from the driver, "Busy" by the layer's own clock).
    pub load: Option<(f32, String)>,
    pub rows: Vec<(String, String)>,
    pub memory: u64,
    pub driver: String,
    pub render: Option<(u32, u32)>,
    pub output: (u32, u32),
    pub upscaler: String,
    pub frame_gen: String,
    /// None (left out) where the mode is not known.
    pub reflex: String,
}

/// Everything the panel shows, gathered before drawing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PerfView {
    /// The top block only (F9's compact step).
    pub compact: bool,
    pub fps: Option<f32>,
    pub frame_ms: Option<f32>,
    pub shown_fps: Option<f32>,
    pub bound: Option<Bound>,
    pub gpu_ms: Option<f32>,
    /// The last frames' times, ms, oldest first.
    pub graph: Vec<f32>,
    pub stats: Option<Stats>,
    /// The frame's stages as the layer times them.
    pub stages: Vec<(String, f32)>,
    pub cpu: CpuView,
    pub gpu: GpuView,
    /// Working set, commit, the PC's memory in use and all of it.
    pub ram: [u64; 4],
    /// The card's memory in use, budget and all of it.
    pub vram: Option<(u64, u64, u64)>,
    /// The card's memory by pool: name, bytes, colour; largest first.
    pub pools: Vec<(String, u64, [u8; 3])>,
    /// Label, value, and whether the value warns.
    pub loading: Vec<(String, String, bool)>,
    pub runtime: Vec<(String, String, bool)>,
    pub footer: String,
    /// The frame's stages a frame, ms, each with the part of it it stood held, ms: the title's update ("Game"), the
    /// render side ("Render") and our submitting ("Submit"); and the rings' scale (the frame's time or the longest of
    /// the stages and the card's).
    pub game: Option<(f32, f32)>,
    pub render: Option<(f32, f32)>,
    pub submit: Option<(f32, f32)>,
    pub ring_scale: f32,
    /// The process's processor time a frame, all its threads together, ms.
    pub cpu_total: Option<f32>,
    /// The process's share of all the logical processors, percent.
    pub cpu_share: Option<f32>,
    /// What Windows says a power or heat limit takes off the processors, percent (none: not known).
    pub cpu_limit: Option<f32>,
}

/// A [`PerfView`] kept for the drawing. Made where the figures change.
#[derive(Clone, Debug)]
pub struct Perf {
    pub(crate) view: PerfView,
    pub(crate) serial: u64,
}

impl Perf {
    pub fn new(v: &PerfView) -> Perf {
        Perf { view: v.clone(), serial: serial() }
    }
}

// ---- the strips ---------------------------------------------------------------------------------------------------

/// The strips: 0 F9's compact step (the rate and the rings, near its corner), 1 the pipelines' progress at the top
/// edge.
pub const STRIP_RATE: usize = 0;
pub const STRIP_PIPELINES: usize = 1;

pub(crate) struct Strips {
    /// Where each was put by dragging: x as a share of the screen's width, and whether at the bottom edge.
    pub kept: [Option<(f32, bool)>; 2],
    pub dragging: Option<usize>,
    /// Each one's box in the last frame drawn (pixels: x, y, width, height).
    pub drawn: [Option<[f32; 4]>; 2],
}

pub(crate) static STRIPS: Mutex<Strips> = Mutex::new(Strips { kept: [None, None], dragging: None, drawn: [None, None] });

pub(crate) fn strips() -> std::sync::MutexGuard<'static, Strips> {
    STRIPS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Where the strips were put by dragging (each: its x as a share of the screen's width, at the bottom edge or the top;
/// `None` its default place) and the one being dragged; for the next frame of the look.
pub fn set_strips(kept: [Option<(f32, bool)>; 2], dragging: Option<usize>) {
    let mut s = strips();
    s.kept = kept;
    s.dragging = dragging;
}

/// Strip `which`'s box in the last frame drawn (x, y, width, height in the frame's pixels), if it was drawn.
pub fn strip_rect(which: usize) -> Option<[f32; 4]> {
    strips().drawn.get(which).copied().flatten()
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
        assert_eq!(bound(95.0, 0.0, 16.0), Bound::Gpu);
        assert_eq!(bound(60.0, 4.0, 16.0), Bound::Gpu);
        assert_eq!(bound(60.0, 0.5, 16.0), Bound::Cpu);
        assert_eq!(fmt::thousands(1_234_567), "1,234,567");
        assert_eq!(fmt::upscale_mode(0.75), "75%");
        assert_eq!(fmt::ms(12.34), "12.3");
        assert_eq!(fmt::ms(123.4), "123");
    }

    #[test]
    fn each_kept_view_is_told_apart() {
        let a = Perf::new(&PerfView::default());
        let b = Perf::new(&PerfView::default());
        assert_ne!(a.serial, b.serial);
        assert_eq!(ground_of(None), DEFAULT_GROUND);
        assert_eq!(ground_of(Some("black")), [15, 16, 21]);
    }
}
