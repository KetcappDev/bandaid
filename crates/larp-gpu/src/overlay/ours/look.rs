// The F9 panel's figures for the oplite look drawn with egui.
//! `LARP_MENU_LOOK=oplite` (with `LARP_OVERLAY_OURS=1` and `LARP_MENU=egui`): the figures of the oplite F9 panel as
//! this look draws it ([`larp_egui::look::PerfView`]: the frame block; the frame's stages, Game, Render and Submit,
//! and the card's time, a ring each; RAM and VRAM), from what the layer's panel (`super`) counts; and the F8 window of
//! the logical processors ([`cores_frame`], [`larp_egui::look::CoresView`]). Left out as the layer does not count
//! them: the card's load from its driver (the card's ring says the layer's busy share).
//!
//! The F9 figures are made with the panel ([`super::sampler`], four times a second); the F8 window's four times a
//! second while it shows, at a present; both kept for the present ([`super::menu`]).

use std::collections::VecDeque;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use larp_egui::look::{self, CoresView, GpuView, PerfView};

/// Frames in the graphs.
const GRAPH: usize = 240;
/// The frames the rate and the frame time are of: the last second's.
const RATE_OVER_MS: f32 = 1000.0;
/// The compact counter's rate and frame time: the mean of the last 60 frames, steadier than a second's at a high
/// rate and quicker at a low one.
const COMPACT_FRAMES: u32 = 60;

/// The panel's figures: `minute` the last minute's frame times (ms, oldest first), `presents` the presents' count
/// sampled over the last second; the top block only when `compact`.
pub(super) fn view(minute: &VecDeque<f32>, presents: &VecDeque<(Instant, u64)>, compact: bool) -> PerfView {
    let times: Vec<f32> = minute.iter().copied().collect();
    let enough = |n: u32, sum: f32| if compact { n >= COMPACT_FRAMES } else { sum >= RATE_OVER_MS };
    let (mut n, mut sum) = (0u32, 0.0f32);
    for &ms in times.iter().rev() {
        if enough(n, sum) {
            break;
        }
        (n, sum) = (n + 1, sum + ms);
    }
    let frame_ms = (n > 0).then(|| sum / n as f32);
    let fps = frame_ms.map(|ms| 1000.0 / ms.max(0.001));
    // The rate shown with frame generation: Streamline presents the generated frames itself, so its rate is the
    // title's times the frames it shows; else the presents' rate.
    let (each, _, _, streamline) = crate::overlay::perf::generation();
    let shown_fps = if streamline {
        fps.filter(|_| each > 1).map(|f| f * each as f32)
    } else {
        match (presents.front(), presents.back()) {
            (Some(&(t0, c0)), Some(&(t1, c1))) if each > 0 && t1 > t0 => {
                Some(c1.saturating_sub(c0) as f32 / t1.duration_since(t0).as_secs_f32())
            }
            _ => None,
        }
    };
    // The card's time a frame from the host's clock when it is given, else its busy share of the frame.
    let [busy, gpu, stood] = [&super::BUSY, &super::GPU_MS, &super::STOOD_MS].map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
    let gpu_ms = if gpu.is_finite() { Some(gpu) } else { frame_ms.filter(|_| busy.is_finite()).map(|ms| ms * busy / 100.0) };
    let waited = if stood.is_finite() { stood } else { 0.0 };
    let bound = frame_ms.filter(|_| !busy.is_nan()).map(|ms| look::bound(busy, waited, ms));
    let mut view = PerfView {
        compact,
        fps,
        frame_ms,
        shown_fps,
        bound,
        gpu_ms,
        graph: times[times.len().saturating_sub(GRAPH)..].to_vec(),
        stats: look::stats(&times),
        stages: [("GPU", gpu_ms.unwrap_or(f32::NAN)), ("Waited for GPU", stood)]
            .into_iter()
            .filter(|(_, ms)| ms.is_finite() && *ms > 0.0)
            .map(|(name, ms)| (name.to_owned(), ms))
            .collect(),
        ..PerfView::default()
    };
    // The card: its name (DXGI's) over its ring, its busy share by the layer's clock.
    let card = card();
    view.gpu = GpuView {
        name: card.map_or_else(String::new, |c| c.0.clone()),
        load: busy.is_finite().then(|| (busy, "Busy".to_owned())),
        memory: card.map_or(0, |c| c.1),
        ..GpuView::default()
    };
    // The frame's stages as our own panel shows them (`super::sampler`'s lanes), a ring each: the title's update tick
    // ("Game") and the render side ("Render"), each a frame (the frame line's, over its last second), red the part of
    // it their threads stood ready with no free processor (`super::sides::shares`, as our panel's "no free core").
    // "Submit": our recording and submitting side's processor time a frame, all its threads together
    // (`super::sides::owners`, its last half second: the builders, `larp-xlate-#`, and our submitting threads, those
    // that told the render side's and `larp-behind`), no red (its wait for the card is no want of a processor). The
    // rings' scale: the frame's time or the longest of Game, Render and the card's, as our panel's bars (Submit, all
    // its threads' time together, can pass it: its ring is then full).
    let [update, render] = [&super::UPDATE_MS, &super::RENDER_MS].map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
    let shares = super::sides::shares();
    let held = |side: usize| {
        shares
            .and_then(|s| {
                let (running, ready) = (s[side][0], s[side][1]);
                (running + ready > 0.05).then(|| ready / (running + ready))
            })
            .unwrap_or(0.0)
    };
    view.game = update.is_finite().then(|| (update, update * held(super::sides::UPDATE)));
    view.render = render.is_finite().then(|| (render, render * held(super::sides::RENDER)));
    // All the builders' threads together passed the frame (67.8 ms of a 34 ms frame); as Game and Render are one lane
    // each, Submit is now the busiest one of our recording and submitting threads, a frame.
    let submit = frame_ms.and_then(|ms| {
        super::sides::owners()
            .map(|o| (o.busiest[super::sides::BUILDERS].max(o.busiest[super::sides::SUBMIT]) * ms / 1000.0).min(ms))
    });
    view.submit = submit.filter(|w| w.is_finite()).map(|work| (work, 0.0));
    view.ring_scale = [update, render, gpu_ms.unwrap_or(f32::NAN)].into_iter().fold(frame_ms.unwrap_or(0.0), f32::max).max(1.0);
    // The process's processor time a frame, all its threads together (the same half second's figures as Submit's).
    view.cpu_total = frame_ms.and_then(|ms| super::sides::owners().map(|o| o.process * ms / 1000.0)).filter(|w| w.is_finite());
    // The process's share of all the logical processors (its processor time a second over theirs), and what a power
    // or heat limit takes off them (the slowdown watch's reading).
    view.cpu_share = super::sides::owners()
        .map(|o| o.process / (10.0 * o.core_busy.len().max(1) as f32))
        .filter(|s| s.is_finite())
        .map(|s| s.clamp(0.0, 100.0));
    view.cpu_limit = super::slow::limit();
    // The compact panel: the rate's line and the rings, nothing more.
    if compact {
        return view;
    }
    // RAM and VRAM (in use, budget, all of the card's).
    view.ram = ram();
    if let Some(groups) = crate::host::host().and_then(|h| h.video_memory_groups()) {
        let [budget, used] = [groups[0][0], groups[0][1]];
        view.vram = Some((used, budget, view.gpu.memory.max(budget)));
    }
    view
}

// ---- the F8 window ------------------------------------------------------------------

/// Whether the F8 window shows; F8 as last seen; when F8 was last read and the window last made (ms of [`clock_ms`]).
static CORES_SHOWN: AtomicBool = AtomicBool::new(false);
static F8_HELD: AtomicBool = AtomicBool::new(false);
static F8_READ: AtomicU64 = AtomicU64::new(0);
static CORES_MADE: AtomicU64 = AtomicU64::new(0);

/// F8 is read at most this often (as F9 is, `crate::overlay::perf`), and the window made anew this often.
const READ_EVERY_MS: u64 = 50;
const MAKE_EVERY_MS: u64 = 250;

fn clock_ms() -> u64 {
    static FIRST: OnceLock<Instant> = OnceLock::new();
    FIRST.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// At each of the title's frames (`super::sampler::frame`), with the oplite look: F8, read while the game's window
/// has the focus, shows or hides the window of the logical processors; while it shows, its figures are made anew four
/// times a second. (F8 is read as F9 is, and not taken from the title: in a diagnostics build with the pass recorder
/// on it also starts or stops its recording, and with the vehicle camera's hook it also steps its auto-centre.)
pub(super) fn cores_frame() {
    let now = clock_ms();
    if now.saturating_sub(F8_READ.load(Ordering::Relaxed)) >= READ_EVERY_MS {
        F8_READ.store(now, Ordering::Relaxed);
        use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
        let mut pid = 0u32;
        // SAFETY: plain queries of the foreground window and the key's state.
        let ours = unsafe {
            let window = GetForegroundWindow();
            !window.is_invalid() && GetWindowThreadProcessId(window, Some(&mut pid)) != 0 && pid == std::process::id()
        };
        // SAFETY: as above.
        let held = ours && unsafe { GetAsyncKeyState(0x77) } as u16 & 0x8000 != 0;
        if F8_HELD.swap(held, Ordering::Relaxed) != held && held {
            let shown = !CORES_SHOWN.fetch_xor(true, Ordering::AcqRel);
            tracing::info!(shown, "overlay: F8, the window of the logical processors (the oplite look)");
            if shown {
                CORES_MADE.store(0, Ordering::Relaxed);
            } else {
                super::menu::set_look_cores(None);
            }
        }
    }
    if !CORES_SHOWN.load(Ordering::Acquire) || now.saturating_sub(CORES_MADE.load(Ordering::Relaxed)) < MAKE_EVERY_MS {
        return;
    }
    CORES_MADE.store(now, Ordering::Relaxed);
    let view = cores_view();
    if CORES_SHOWN.load(Ordering::Acquire) {
        super::menu::set_look_cores(Some(larp_egui::look::Cores::new(&view)));
    }
}

/// The F8 window's figures: each logical processor's load (the last half-second measurement, `super::core_loads`), split
/// by owner (`super::sides::owners`: each thread's time laid over the processors it may run on), its class (`crate::front::lower_class`), the processor side of the last frames
/// (`super::CPU_FRAMES`) and the measurements they fell in (`super::CORE_HISTORY`).
fn cores_view() -> CoresView {
    let busy = super::core_loads();
    let n = busy.len();
    let history: Vec<(u32, Vec<f32>)> = super::CORE_HISTORY.lock().unwrap_or_else(|e| e.into_inner()).iter().cloned().collect();
    // A frame that ended while measurement `seq + 1` was under way falls in that one's half second.
    let written = super::CPU_WRITTEN.load(Ordering::Acquire);
    let graph = (written.saturating_sub(GRAPH as u64)..written)
        .map(|k| {
            let v = super::CPU_FRAMES[k as usize % super::CPU_RING].load(Ordering::Relaxed);
            let seq = (v >> 32) as u32;
            (f32::from_bits(v as u32), history.iter().position(|(s, _)| *s == seq.wrapping_add(1)))
        })
        .collect();
    // Each processor's load split by what ran on it, as our own cores window splits it (`super::menu`'s cores window:
    // `super::sides::owners`, each owner's ms a second on the processor), each owner's share of the processor's time;
    // and the processor's whole load from the same count where it is there, so the bar and its percent agree.
    let owned = super::sides::owners().filter(|o| o.per_core.len() == n && o.core_busy.len() == n);
    let owners: Vec<Vec<f32>> = owned
        .as_ref()
        .map(|o| o.per_core.iter().map(|row| row.iter().map(|ms| (ms / 1000.0).clamp(0.0, 1.0)).collect()).collect())
        .unwrap_or_default();
    let busy = owned.as_ref().map_or(busy, |o| o.core_busy.iter().map(|ms| (ms / 10.0).clamp(0.0, 100.0)).collect());
    let slow: Vec<bool> = (0..n).map(crate::front::lower_class).collect();
    CoresView {
        classes: slow.iter().any(|&s| s),
        busy,
        owners,
        owner_names: super::sides::OWNER_NAMES.iter().map(|n| (*n).to_owned()).collect(),
        owner_colours: super::menu::OWNER_COLOURS.to_vec(),
        slow,
        graph,
        samples: history.into_iter().map(|(_, loads)| loads).collect(),
        layer_top: owned.map(|o| o.layer_top).unwrap_or_default(),
    }
}

/// The PC's memory: the process's working set and commit, the memory in use and all of it (bytes).
fn ram() -> [u64; 4] {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: sized structures, our own process.
    unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb);
        GlobalMemoryStatusEx(&mut m);
    }
    [c.WorkingSetSize as u64, crate::host::private_bytes(), m.ullTotalPhys.saturating_sub(m.ullAvailPhys), m.ullTotalPhys]
}

/// The host's card: its name and its own memory (DXGI's adapter of the host's vendor and memory), read once.
fn card() -> Option<&'static (String, u64)> {
    static CARD: OnceLock<Option<(String, u64)>> = OnceLock::new();
    CARD.get_or_init(|| {
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
        let (vendor, memory) = crate::host::adapter_info()?;
        // SAFETY: plain DXGI factory enumeration and descriptor queries.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
            let mut found: Option<String> = None;
            let mut i = 0;
            while let Ok(adapter) = factory.EnumAdapters1(i) {
                i += 1;
                let Ok(desc) = adapter.GetDesc1() else { continue };
                if desc.VendorId != vendor {
                    continue;
                }
                let n = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
                let name = String::from_utf16_lossy(&desc.Description[..n]).trim().to_owned();
                let exact = desc.DedicatedVideoMemory as u64 == memory;
                if found.is_none() || exact {
                    found = Some(name);
                }
                if exact {
                    break;
                }
            }
            Some((found.unwrap_or_default(), memory))
        }
    })
    .as_ref()
}
