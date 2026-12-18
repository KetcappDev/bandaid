//! Skodar: NVIDIA DLSS frame generation through NVIDIA Streamline, as its
//! own frame generator beside the layer's others ([`crate::dlssfg`]). The layer's own
//! Streamline path ([`crate::slfg`]) stays unloaded while this one is
//! chosen (only one of them loads Streamline).
//!
//! The difference to the layer's own DLSS frame generation is who shows the
//! frames: here Streamline's swap chain does, at the driver's pace (with the
//! Reflex markers it needs), instead of the layer's pacer. Everything else
//! stays the layer's: the upscaler (DLSS through NGX, or FSR) gives the
//! frame's depth and motion vectors, whose copies [`crate::dlssfg`] already
//! makes, and the host presents as it always does, through Streamline's
//! proxy of its swap chain.
//!
//! Chosen at the start (`frame_generator = skodar` in the settings, or
//! `LARP_FRAME_GENERATOR=skodar`): Streamline has to be in before the
//! host device is made, the host's graphics queue is made through its proxy
//! of the device, and the swap chain through its proxy of the factory. With
//! anything missing (the folder, a signature, the feature on this card, a
//! proxy) the layer runs as it does without it, with a line in the log that
//! says why. The folder is `LARP_SKODAR_PATH`, else `LARP_STREAMLINE_PATH`,
//! else `LARP_STREAMLINE_DIR`, else `streamline` beside the program:
//! `sl.interposer.dll`, `sl.common.dll`, `sl.dlss_g.dll`, `sl.reflex.dll`,
//! `sl.pcl.dll` and `nvngx_dlssg.dll`, NVIDIA's own files. `LARP_DLSS_PATH`
//! is Streamline's second plugin folder, so that NGX, which Streamline sets
//! up with its plugin folders as model folders, still finds DLSS's model.
//!
//! Streamline is used with manual hooking: nothing of D3D12 or DXGI is hooked
//! globally; only the objects handed to `slUpgradeInterface` are proxies.

#![allow(clippy::not_unsafe_ptr_arg_deref)]

use crate::dlssfg::{View, single};
use crate::pacing::transitions::{Cause, Record};
use crate::slfg::abi;

use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, ID3D12CommandQueue, ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::IDXGIFactory2;
use windows::core::Interface;

const INTERPOSER: &str = "sl.interposer.dll";
const ENGINE_VERSION: &CStr = c"1.0";
/// Frame generation's viewport.
const VIEWPORT: u32 = 0;

/// The state the copies of depth and motion vectors are in at the present
/// (`crate::dlssfg`'s `INPUT_REST`, non-pixel shader resource).
pub(crate) const INPUT_STATE: u32 = 0x40;

/// Skodar is the frame generator chosen at the start (`frame_generator =
/// skodar`), and 1.2.2's own Streamline backend is not asked for.
pub(crate) fn wanted() -> bool {
    crate::dlssfg::skodar_asked()
}

/// The folder of Streamline's files.
fn folder() -> PathBuf {
    for name in ["LARP_SKODAR_PATH", "LARP_STREAMLINE_PATH"] {
        if let Some(dir) = std::env::var_os(name).filter(|v| !v.is_empty()) {
            return PathBuf::from(dir);
        }
    }
    crate::slfg::dir().unwrap_or_else(|| PathBuf::from("streamline"))
}

/// The library's exports.
struct Sl {
    init: abi::SlInit,
    is_feature_supported: abi::SlIsFeatureSupported,
    set_tag_for_frame: abi::SlSetTagForFrame,
    get_feature_requirements: abi::SlGetFeatureRequirements,
    get_feature_version: abi::SlGetFeatureVersion,
    upgrade_interface: abi::SlUpgradeInterface,
    set_constants: abi::SlSetConstants,
    get_native_interface: abi::SlGetNativeInterface,
    get_feature_function: abi::SlGetFeatureFunction,
    get_new_frame_token: abi::SlGetNewFrameToken,
    set_d3d_device: abi::SlSetD3DDevice,
}

static SL: OnceLock<Sl> = OnceLock::new();

/// The per-feature functions, once the device is set.
struct Functions {
    dlssg_set_options: abi::SlDlssgSetOptions,
    dlssg_get_state: abi::SlDlssgGetState,
    reflex_set_options: abi::SlReflexSetOptions,
    reflex_sleep: abi::SlReflexSleep,
    pcl_set_marker: abi::SlPclSetMarker,
}

static FUNCTIONS: OnceLock<Functions> = OnceLock::new();

/// Streamline's proxies, kept for the run: the device the graphics queue
/// was made with, and that queue, which the swap chain is made on.
struct Proxies {
    _device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Proxies {}
// SAFETY: as above.
unsafe impl Sync for Proxies {}

static PROXIES: OnceLock<Proxies> = OnceLock::new();

/// Why Streamline's frame generation is not there (empty before the start
/// looked); set once.
static MISSING: OnceLock<String> = OnceLock::new();
/// The host's swap chain is Streamline's proxy.
static SWAP_CHAIN_PROXIED: AtomicBool = AtomicBool::new(false);
/// The most frames the card generates to each of the title's, as the driver
/// last said (1 until it says).
static MOST: AtomicU32 = AtomicU32::new(1);

type OptionsRequest = ([u32; 2], u32, u32);

/// What the options last given say: on, and frames generated to each of the
/// title's (0 off). One caller at a time.
struct Given {
    on: bool,
    count: u32,
    asked: u32,
    untagged_streak: u32,
    force_reset: bool,
    history_sizes: Option<([u32; 2], [u32; 2])>,
    failed_options: Option<(OptionsRequest, std::time::Instant)>,
    recent: crate::pacing::transitions::Recent,
    presents: u64,
}

impl Given {
    fn history_reset(&self, render: [u32; 2], output: [u32; 2]) -> bool {
        self.history_sizes != Some((render, output))
    }

    fn retry_options(&self, request: OptionsRequest) -> bool {
        self.failed_options.is_none_or(|(failed, retry_at)| {
            failed != request || std::time::Instant::now() >= retry_at
        })
    }

    fn reject_options(&mut self, request: OptionsRequest) -> bool {
        let new = self.failed_options.is_none_or(|(failed, _)| failed != request);
        self.failed_options = Some((request, std::time::Instant::now() + std::time::Duration::from_secs(1)));
        new
    }

    fn record(&mut self, r: Record) {
        if crate::pacing::active() {
            crate::pacing::transitions::RING.push(&r, &mut self.recent, self.presents);
        }
    }

    const fn idle() -> Self {
        Self {
            on: false,
            count: 0,
            asked: 0,
            untagged_streak: 0,
            force_reset: false,
            history_sizes: None,
            failed_options: None,
            recent: crate::pacing::transitions::Recent::new(),
            presents: 0,
        }
    }
}

fn narrow(n: u32) -> u8 {
    u8::try_from(n).unwrap_or(u8::MAX)
}

fn transition_cause(on: bool, was_on: bool, outcome: TagOutcome, readback: bool) -> Cause {
    match (on, was_on, outcome) {
        (true, true, _) => Cause::Multiplier,
        (true, false, _) => Cause::Enabled,
        (false, _, TagOutcome::Disabled) if readback => Cause::Readback,
        (false, _, TagOutcome::Disabled) => Cause::Toggle,
        (false, _, TagOutcome::MissingInputs) => Cause::TagGap,
        (false, _, TagOutcome::ApiRejected) => Cause::ApiRejected,
        (false, _, TagOutcome::Tagged) => Cause::Reset,
    }
}

static GIVEN: Mutex<Given> = Mutex::new(Given::idle());

static SWITCHES_ON: AtomicU64 = AtomicU64::new(0);
static SWITCHES_OFF: AtomicU64 = AtomicU64::new(0);
static TAG_DROPS: AtomicU64 = AtomicU64::new(0);
static GRACE_HELD: AtomicU64 = AtomicU64::new(0);
static SET_OPTIONS_MAX_US: AtomicU64 = AtomicU64::new(0);

/// Skodar driving telemetry counters matching `slfg::driving_counts()`:
/// `[switches_on, switches_off, tag_drops, grace_held, set_options_max_us]`.
pub(crate) fn driving_counts() -> [u64; 5] {
    [
        SWITCHES_ON.load(Relaxed),
        SWITCHES_OFF.load(Relaxed),
        TAG_DROPS.load(Relaxed),
        GRACE_HELD.load(Relaxed),
        SET_OPTIONS_MAX_US.load(Relaxed),
    ]
}

fn parse_tag_drop_grace(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(2, |n| n.min(8))
}

fn tag_drop_grace() -> u32 {
    static GRACE: OnceLock<u32> = OnceLock::new();
    *GRACE.get_or_init(|| {
        let g = parse_tag_drop_grace(std::env::var("LARP_SL_TAG_DROP_GRACE").ok().as_deref());
        if g > 0 {
            tracing::info!(
                grace_frames = g,
                "Skodar: transient tag-drop grace active (LARP_SL_TAG_DROP_GRACE)"
            );
        }
        g
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TagOutcome {
    /// Valid constants and resource tags accepted by Streamline for this frame.
    Tagged,
    /// Transient missing title inputs while FG is requested (`count > 0`, `frame.is_none()`):
    /// eligible for bounded `TAG_DROP_GRACE`.
    MissingInputs,
    /// API rejected constants/tags or backing texture dimensions failed validation:
    /// tags have been cleared to null and DLSS-G MUST switch OFF immediately (no grace).
    ApiRejected,
    /// User / readback disabled FG (`count == 0`): switch OFF cleanly (not a tag drop).
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GraceDecision {
    target_on: bool,
    next_streak: u32,
    held_by_grace: bool,
    arm_reset: bool,
}

/// Decides whether Skodar should stay `DLSSG_ON` or switch `DLSSG_OFF`.
/// Grace applies ONLY to transient `TagOutcome::MissingInputs`, NEVER to
/// `ApiRejected` (invalid/rejected API tag sets) or `Disabled` (`count == 0`).
fn decide_tag_drop(
    currently_on: bool,
    wanted_count: u32,
    outcome: TagOutcome,
    untagged_streak: u32,
    grace_frames: u32,
) -> GraceDecision {
    if wanted_count == 0 || outcome == TagOutcome::Disabled {
        return GraceDecision {
            target_on: false,
            next_streak: 0,
            held_by_grace: false,
            arm_reset: false,
        };
    }
    match outcome {
        TagOutcome::Tagged => GraceDecision {
            target_on: true,
            next_streak: 0,
            held_by_grace: false,
            arm_reset: false,
        },
        TagOutcome::ApiRejected => GraceDecision {
            target_on: false,
            next_streak: 0,
            held_by_grace: false,
            arm_reset: true,
        },
        TagOutcome::MissingInputs => {
            let next_streak = untagged_streak.saturating_add(1);
            let held_by_grace = currently_on && next_streak <= grace_frames;
            GraceDecision {
                target_on: held_by_grace,
                next_streak,
                held_by_grace,
                arm_reset: true,
            }
        }
        TagOutcome::Disabled => unreachable!(),
    }
}

/// Validates requested Streamline tag extent `[w, h]` against the backing
/// texture's actual D3D12 dimensions instead of silently shrinking mismatched
/// regions (which would disagree with `slSetConstants` dimensions).
fn validate_extent(requested: [u32; 2], actual: [u32; 2], require_exact: bool) -> Option<abi::Extent> {
    if requested[0] == 0 || requested[1] == 0 || actual[0] == 0 || actual[1] == 0 {
        return None;
    }
    let valid = if require_exact {
        actual == requested
    } else {
        requested[0] <= actual[0] && requested[1] <= actual[1]
    };
    valid.then(|| abi::Extent::sized(requested))
}

fn resource_extent(resource: &ID3D12Resource, requested: [u32; 2], require_exact: bool) -> Option<abi::Extent> {
    // SAFETY: live D3D12 texture resource.
    let desc = unsafe { resource.GetDesc() };
    validate_extent(requested, [desc.Width as u32, desc.Height], require_exact)
}

fn given() -> std::sync::MutexGuard<'static, Given> {
    GIVEN.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the driver last said after a present: the frames it showed for it
/// (the title's and the generated), and its status.
static SHOWN: AtomicU32 = AtomicU32::new(0);
static STATUS: AtomicU32 = AtomicU32::new(0);
static VSYNC_SUPPORTED: AtomicBool = AtomicBool::new(false);
/// Presents with frame generation on, since the start.
static PRESENTS_ON: AtomicU64 = AtomicU64::new(0);

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

/// Loads Streamline and asks for frame generation and Reflex, where it was
/// chosen; before the host device is made. Fails soft: what is not there is
/// logged and left off.
pub(crate) fn init() {
    if !crate::dlssfg::skodar_asked() {
        let _ = MISSING.set("not chosen at the start (frame_generator = skodar in the settings, then a restart)".into());
        return;
    }
    if crate::mfg::external_loaded() {
        let _ = MISSING.set("the external MFG Unlocker is loaded; choose DLSS with Streamline or disable the unlocker".into());
        tracing::warn!("Skodar: external MFG Unlocker loaded; Skodar is off");
        return;
    }
    if let Err(why) = load_and_init() {
        tracing::warn!(folder = %folder().display(), "Skodar (Streamline): {why}; its frame generation is off for this run");
        let _ = MISSING.set(why);
    }
}

fn load_and_init() -> Result<(), String> {
    crate::slfg::check_nvidia_adapter(INTERPOSER)?;
    let dir = std::path::absolute(folder()).map_err(|e| e.to_string())?;
    let path = dir.join(INTERPOSER);
    if !path.is_file() {
        return Err(format!("no {INTERPOSER} at {}", path.display()));
    }
    let dir = crate::slfg::check_plugins(dir)
        .map_err(|missing| format!("no {} in {}", missing.file, missing.searched[0].display()))?;
    let verify = !std::env::var("LARP_STREAMLINE_VERIFY").is_ok_and(|v| v.trim() == "0");
    if verify {
        crate::slfg::verify_signature(&path)?;
    } else {
        tracing::warn!("Skodar (Streamline): DLL signatures are not checked (LARP_STREAMLINE_VERIFY=0)");
    }
    let sl = match SL.get() {
        Some(sl) => sl,
        None => {
            let loaded = load(&path)?;
            SL.get_or_init(|| loaded)
        }
    };
    let dir_wide = wide(&dir);
    // Its own folder first, then DLSS's (the module's comment).
    let dlss_wide = std::env::var_os("LARP_DLSS_PATH").filter(|p| !p.is_empty()).map(|p| wide(Path::new(&p)));
    let paths: Vec<*const u16> = std::iter::once(dir_wide.as_ptr())
        .chain(dlss_wide.as_ref().map(|w| w.as_ptr()))
        .collect();
    let log_dir = std::env::var_os("LARP_STREAMLINE_LOG").filter(|v| !v.is_empty() && v != "0").map(PathBuf::from);
    let log_wide = log_dir.as_deref().map(wide);
    let features = [abi::FEATURE_DLSS_G, abi::FEATURE_REFLEX, abi::FEATURE_PCL];
    let preferences = abi::Preferences {
        base: abi::BaseStructure::new(abi::PREFERENCES, 1),
        show_console: false,
        log_level: if log_dir.is_some() { abi::LOG_VERBOSE } else { abi::LOG_DEFAULT },
        paths_to_plugins: paths.as_ptr(),
        num_paths_to_plugins: paths.len() as u32,
        path_to_logs_and_data: log_wide.as_ref().map_or(std::ptr::null(), |w| w.as_ptr()),
        allocate_callback: std::ptr::null(),
        release_callback: std::ptr::null(),
        log_message_callback: Some(log_message),
        // No downloads: only what is in the folder runs.
        flags: abi::DISABLE_CL_STATE_TRACKING
            | abi::DISABLE_DEBUG_TEXT
            | abi::USE_MANUAL_HOOKING
            | abi::USE_DXGI_FACTORY_PROXY
            | abi::USE_FRAME_BASED_RESOURCE_TAGGING,
        features_to_load: features.as_ptr(),
        num_features_to_load: features.len() as u32,
        application_id: 0,
        engine: abi::ENGINE_CUSTOM,
        engine_version: ENGINE_VERSION.as_ptr(),
        project_id: crate::slfg::PROJECT_ID.as_ptr(),
        render_api: abi::RENDER_API_D3D12,
    };
    let mut search_dirs = vec![dir.clone()];
    if let Some(dlss_dir) = std::env::var_os("LARP_DLSS_PATH").filter(|p| !p.is_empty()).map(PathBuf::from) {
        search_dirs.push(dlss_dir);
    }
    crate::slfg::prepare_ada_provider(&search_dirs, verify);
    // SAFETY: a filled preferences structure; the library copies what it keeps.
    let code = unsafe { (sl.init)(&preferences, abi::SDK_VERSION) };
    if code != abi::RESULT_OK {
        return Err(format!("slInit failed: {} ({code})", abi::result_name(code)));
    }
    let luid = crate::slfg::streamline_adapter().ok_or("no graphics adapter")?.luid;
    let supported = |feature: u32, name: &str| -> Result<(), String> {
        let info = abi::AdapterInfo {
            base: abi::BaseStructure::new(abi::ADAPTER_INFO, 1),
            device_luid: std::ptr::from_ref(&luid).cast(),
            device_luid_size: size_of_val(&luid) as u32,
            vk_physical_device: std::ptr::null_mut(),
        };
        // SAFETY: an adapter description that lives through the call.
        let code = unsafe { (sl.is_feature_supported)(feature, &info) };
        let needs = requirements(sl, feature);
        if code == abi::RESULT_OK {
            tracing::info!(requirements = needs, "Streamline: {name} is supported on this card");
            Ok(())
        } else {
            let hint = crate::slfg::unsupported_hint(code, Some(luid));
            Err(format!("{name} is not supported here: {} ({code}){hint}; {needs}", abi::result_name(code)))
        }
    };
    supported(abi::FEATURE_DLSS_G, "DLSS frame generation")?;
    supported(abi::FEATURE_REFLEX, "Reflex")?;

    tracing::info!(library = %path.display(), sdk = "2.14.16", "Streamline loaded (manual hooking, no downloads)");
    Ok(())
}

fn requirements(sl: &Sl, feature: u32) -> String {
    // SAFETY: plain data; pointers null, counts zero.
    let mut r: abi::FeatureRequirements = unsafe { std::mem::zeroed() };
    r.base = abi::BaseStructure::new(abi::FEATURE_REQUIREMENTS, 2);
    // SAFETY: a structure to fill.
    if unsafe { (sl.get_feature_requirements)(feature, &mut r) } != abi::RESULT_OK {
        return "requirements not known".into();
    }
    format!(
        "OS {} (needs {}), driver {} (needs {}){}{}",
        r.os_version_detected,
        r.os_version_required,
        r.driver_version_detected,
        r.driver_version_required,
        if r.flags & abi::REQUIRES_HARDWARE_SCHEDULING != 0 { ", hardware GPU scheduling" } else { "" },
        if r.flags & abi::REQUIRES_VSYNC_OFF != 0 { ", v-sync off" } else { "" },
    )
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

fn load(path: &Path) -> Result<Sl, String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a terminated full path.
    let module =
        unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(format!("{INTERPOSER} did not load ({})", std::io::Error::last_os_error()));
    }
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a terminated name.
        unsafe { GetProcAddress(module, name.as_ptr().cast()) }
            .map(|f| f as *const c_void)
            .ok_or_else(|| format!("{INTERPOSER} has no {}", name.to_string_lossy()))
    };
    macro_rules! get {
        ($name:literal, $t:ty) => {
            // SAFETY: the export of that name has the header's signature.
            unsafe { std::mem::transmute::<*const c_void, $t>(find($name)?) }
        };
    }
    // The module stays loaded for the run.
    Ok(Sl {
        init: get!(c"slInit", abi::SlInit),
        is_feature_supported: get!(c"slIsFeatureSupported", abi::SlIsFeatureSupported),
        set_tag_for_frame: get!(c"slSetTagForFrame", abi::SlSetTagForFrame),
        get_feature_requirements: get!(c"slGetFeatureRequirements", abi::SlGetFeatureRequirements),
        get_feature_version: get!(c"slGetFeatureVersion", abi::SlGetFeatureVersion),
        upgrade_interface: get!(c"slUpgradeInterface", abi::SlUpgradeInterface),
        set_constants: get!(c"slSetConstants", abi::SlSetConstants),
        get_native_interface: get!(c"slGetNativeInterface", abi::SlGetNativeInterface),
        get_feature_function: get!(c"slGetFeatureFunction", abi::SlGetFeatureFunction),
        get_new_frame_token: get!(c"slGetNewFrameToken", abi::SlGetNewFrameToken),
        set_d3d_device: get!(c"slSetD3DDevice", abi::SlSetD3DDevice),
    })
}

/// Streamline's own log lines: errors and warnings in the log (each the
/// first time and then every thousandth), the rest at debug.
unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: a terminated message for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    if text.contains("was not requested by the host") {
        return;
    }
    match kind {
        abi::LOG_ERROR | abi::LOG_WARN => {
            static SEEN: Mutex<Option<std::collections::HashMap<String, u64>>> = Mutex::new(None);
            // Without its leading `[time][thread]` marks, which change.
            let key = text.rsplit(']').next().unwrap_or(text).trim().to_owned();
            let times = {
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                let seen = seen.get_or_insert_with(Default::default);
                if seen.len() >= 4096 && !seen.contains_key(&key) {
                    1
                } else {
                    let n = seen.entry(key).or_insert(0);
                    *n += 1;
                    *n
                }
            };
            let paced = crate::pacing::active();
            static SAID_PACED: AtomicU64 = AtomicU64::new(0);
            let first = times == 1 && (!paced || SAID_PACED.fetch_add(1, Relaxed) < 200);
            if first || (times.is_multiple_of(1000) && !paced) {
                if kind == abi::LOG_ERROR {
                    tracing::error!(target: "skodar", times, "{text}");
                } else {
                    tracing::warn!(target: "skodar", times, "{text}");
                }
            }
        }
        _ => crate::pacing::unpaced!(debug, target: "skodar", "{text}"),
    }
}

/// The host device is made: Streamline is given it, its feature functions
/// are fetched, and the graphics queue is made through its proxy of the
/// device. The native queue behind that proxy, for all the host's graphics
/// work; `None` to make the queue as before.
pub(crate) fn device_made(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let sl = SL.get()?;
    if MISSING.get().is_some() {
        return None;
    }
    let fail = |why: String| {
        tracing::warn!("Streamline: {why}; its frame generation is off for this run");
        let _ = MISSING.set(why);
        None
    };
    // Streamline's maximum is cached by the plug-in start: lifted first where
    // the RTX 40 unlock is on (`crate::mfg`).
    crate::mfg::try_unlock_loaded_providers();
    // SAFETY: the native device.
    let code = unsafe { (sl.set_d3d_device)(device.as_raw()) };
    crate::mfg::try_unlock_loaded_providers();
    if code != abi::RESULT_OK {
        return fail(format!("slSetD3DDevice failed: {} ({code})", abi::result_name(code)));
    }
    let function = |feature: u32, name: &CStr| -> Result<*mut c_void, String> {
        let mut f = std::ptr::null_mut();
        // SAFETY: a terminated name and an out pointer.
        let code = unsafe { (sl.get_feature_function)(feature, name.as_ptr(), &mut f) };
        if code != abi::RESULT_OK || f.is_null() {
            return Err(format!("no {} ({}, {code})", name.to_string_lossy(), abi::result_name(code)));
        }
        Ok(f)
    };
    macro_rules! f {
        ($feature:expr, $name:literal, $t:ty) => {
            // SAFETY: the function of that name has the header's signature.
            match function($feature, $name) {
                Ok(f) => unsafe { std::mem::transmute::<*mut c_void, $t>(f) },
                Err(why) => return fail(why),
            }
        };
    }
    let functions = Functions {
        dlssg_set_options: f!(abi::FEATURE_DLSS_G, c"slDLSSGSetOptions", abi::SlDlssgSetOptions),
        dlssg_get_state: f!(abi::FEATURE_DLSS_G, c"slDLSSGGetState", abi::SlDlssgGetState),
        reflex_set_options: f!(abi::FEATURE_REFLEX, c"slReflexSetOptions", abi::SlReflexSetOptions),
        reflex_sleep: f!(abi::FEATURE_REFLEX, c"slReflexSleep", abi::SlReflexSleep),
        pcl_set_marker: f!(abi::FEATURE_PCL, c"slPCLSetMarker", abi::SlPclSetMarker),

    };
    for (feature, name) in [(abi::FEATURE_DLSS_G, "DLSS frame generation"), (abi::FEATURE_REFLEX, "Reflex")] {
        let mut version = abi::FeatureVersion {
            base: abi::BaseStructure::new(abi::FEATURE_VERSION, 1),
            version_sl: abi::Version::default(),
            version_ngx: abi::Version::default(),
        };
        // SAFETY: a structure to fill.
        if unsafe { (sl.get_feature_version)(feature, &mut version) } == abi::RESULT_OK {
            tracing::info!(streamline = %version.version_sl, ngx = %version.version_ngx, "Streamline: {name} loaded");
        }
    }
    // The graphics queue through the device's proxy.
    let mut raw = device.as_raw();
    // SAFETY: an owned reference of ours; on success `raw` is a new proxy
    // that holds its own reference to the device.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != abi::RESULT_OK || raw.is_null() || raw == device.as_raw() {
        return fail(format!("the device was not upgraded: {} ({code})", abi::result_name(code)));
    }
    // SAFETY: the proxy's one reference, now ours.
    let proxy_device = unsafe { ID3D12Device::from_raw(raw) };
    let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
    // SAFETY: plain queue creation through the proxy.
    let proxy_queue: ID3D12CommandQueue = match unsafe { proxy_device.CreateCommandQueue(&desc) } {
        Ok(q) => q,
        Err(e) => return fail(format!("no queue from the device's proxy ({e})")),
    };
    let mut native = std::ptr::null_mut();
    // SAFETY: a proxy queue; the native one comes back with a reference.
    let code = unsafe { (sl.get_native_interface)(proxy_queue.as_raw(), &mut native) };
    if code != abi::RESULT_OK || native.is_null() {
        return fail(format!("no native queue behind the proxy: {} ({code})", abi::result_name(code)));
    }
    // SAFETY: the reference slGetNativeInterface added.
    let native = unsafe { ID3D12CommandQueue::from_raw(native) };
    let _ = FUNCTIONS.set(functions);
    let _ = PROXIES.set(Proxies { _device: proxy_device, queue: proxy_queue });
    tracing::info!("Streamline: the host's graphics queue was made through its proxy of the device");
    Some(native)
}

/// For the swap chain: Streamline's proxy of `factory` and the queue proxy
/// to make it on; `None` to make it as before.
pub(crate) fn swap_chain_factory(factory: &IDXGIFactory2) -> Option<(IDXGIFactory2, ID3D12CommandQueue)> {
    let sl = SL.get()?;
    FUNCTIONS.get()?;
    let queue = PROXIES.get()?.queue.clone();
    let mut raw = factory.as_raw();
    // SAFETY: as for the device: a new proxy with its own reference.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != abi::RESULT_OK || raw.is_null() || raw == factory.as_raw() {
        let why = format!("the DXGI factory was not upgraded: {} ({code})", abi::result_name(code));
        tracing::warn!("Streamline: {why}; its frame generation is off");
        let _ = MISSING.set(why);
        return None;
    }
    // SAFETY: the proxy's reference, now ours.
    Some((unsafe { IDXGIFactory2::from_raw(raw) }, queue))
}

/// The swap chain was made through the proxy, or could not be (`error`):
/// then it was made as before and Streamline's frame generation stays off.
fn query_initial_state() {
    let Some(functions) = FUNCTIONS.get() else { return };
    let viewport = abi::ViewportHandle::new(VIEWPORT);
    let mut state = abi::DlssgState::default();
    let mut options = abi::DlssgOptions::new(abi::DLSSG_ON);
    options.flags = abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF;
    options.num_back_buffers = crate::dlssfg::SKODAR_BUFFERS;
    options.num_frames_to_generate = 1;
    // SAFETY: state query on live Streamline viewport right after swap chain creation.
    let mut code = unsafe { (functions.dlssg_get_state)(&viewport, &mut state, &options) };
    if code != abi::RESULT_OK || state.num_frames_to_generate_max == 0 {
        state = abi::DlssgState::default();
        // SAFETY: fallback query without options.
        code = unsafe { (functions.dlssg_get_state)(&viewport, &mut state, std::ptr::null()) };
    }
    if code == abi::RESULT_OK {
        if state.num_frames_to_generate_max > 0 {
            MOST.store(state.num_frames_to_generate_max, Relaxed);
        }
        VSYNC_SUPPORTED.store(state.is_vsync_support_available == abi::TRUE, Relaxed);
        tracing::info!(
            max_generated = MOST.load(Relaxed),
            vsync_supported = VSYNC_SUPPORTED.load(Relaxed),
            "Skodar: queried initial DLSS-G capabilities after swap chain creation"
        );
    }
}

pub(crate) fn swap_chain_made(proxied: bool, error: Option<&windows::core::Error>) {
    SWAP_CHAIN_PROXIED.store(proxied, Release);
    if proxied {
        query_initial_state();
        tracing::info!("Streamline: the swap chain is Streamline's proxy; its frame generation can run on the host's presents");
    } else {
        let why = format!("the swap chain could not be made through the proxy ({})", error.map(|e| e.to_string()).unwrap_or_default());
        tracing::warn!("Streamline: {why}; made as before, its frame generation off");
        let _ = MISSING.set(why);
    }
}

/// Streamline's frame generation can run: loaded, the device handed over,
/// and the swap chain its proxy.
pub(crate) fn ready() -> bool {
    #[cfg(test)]
    if testing::READY.get() {
        return true;
    }
    FUNCTIONS.get().is_some() && SWAP_CHAIN_PROXIED.load(Acquire)
}

/// The most frames Streamline's frame generation makes to each of the
/// title's, or why it is not there. Before the swap chain is made, what the
/// start found.
/// Whether Skodar Streamline DLSS-G reports VSync support on this adapter.
pub(crate) fn vsync_supported() -> bool {
    VSYNC_SUPPORTED.load(Relaxed)
}

pub fn offered() -> Result<u32, String> {
    if let Some(why) = MISSING.get() {
        return Err(why.clone());
    }
    if FUNCTIONS.get().is_none() {
        return Err("Skodar needs to be selected before the device starts. Restart after selecting it.".into());
    }
    Ok(crate::mfg::effective_max_generated(MOST.load(Relaxed).max(1)).clamp(1, 5))
}

// Reflex, for `crate::reflex` while Streamline is in: Streamline's
// frame generation needs its sleep and markers to come through Streamline.

/// Streamline's Reflex can take the layer's sleep and markers.
pub(crate) fn reflex_ready() -> bool {
    FUNCTIONS.get().is_some()
}

/// The driver's low latency mode through Streamline: 0 off, 1 on, 2 on with
/// boost. Streamline's result.
pub(crate) fn reflex_mode(mode: u32, interval_us: u32) -> i32 {
    #[cfg(test)]
    if let Some(set) = testing::REFLEX_SET.get() {
        return crate::slfg::reflex_options(set, mode, interval_us);
    }
    let Some(f) = FUNCTIONS.get() else { return -1 };
    crate::slfg::reflex_options(f.reflex_set_options, mode, interval_us)
}

#[cfg(test)]
pub(crate) mod testing {
    thread_local! {
        pub(crate) static REFLEX_SET: std::cell::Cell<Option<crate::slfg::abi::SlReflexSetOptions>> = const { std::cell::Cell::new(None) };
        pub(crate) static REFLEX_SLEEP: std::cell::Cell<Option<crate::slfg::testing::SleepParts>> = const { std::cell::Cell::new(None) };
        pub(crate) static READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(crate) fn in_resize_off_backoff<T>(body: impl FnOnce() -> T) -> T {
        let off_refused = super::Given {
            on: true,
            failed_options: Some((([0, 0], 0, 0), std::time::Instant::now() + std::time::Duration::from_secs(60))),
            ..super::Given::idle()
        };
        let saved = std::mem::replace(&mut *super::given(), off_refused);
        READY.set(true);
        let out = body();
        READY.set(false);
        *super::given() = saved;
        out
    }
}

fn token(frame: u64) -> Option<*mut abi::FrameToken> {
    let sl = SL.get()?;
    let index = (frame as u32).max(1);
    let mut token = std::ptr::null_mut();
    // SAFETY: an out pointer and an index.
    let code = unsafe { (sl.get_new_frame_token)(&mut token, &index) };
    (code == abi::RESULT_OK && !token.is_null()).then_some(token)
}

/// Reflex's sleep before the simulation of `frame`.
pub(crate) fn reflex_sleep(frame: u64) -> Option<i32> {
    let (Some(sleep), Some(token)) = sleep_and_token(frame) else { return Some(-1) };
    if crate::reflex::sleep_yields_to_floor() {
        return None;
    }
    // SAFETY: thread-safe per `sl_reflex.h` for a live frame token.
    Some(unsafe { sleep(token) })
}

fn sleep_and_token(frame: u64) -> (Option<abi::SlReflexSleep>, Option<*mut abi::FrameToken>) {
    #[cfg(test)]
    if let Some((sleep, token)) = testing::REFLEX_SLEEP.get() {
        return (Some(sleep), token(frame));
    }
    (FUNCTIONS.get().map(|f| f.reflex_sleep), token(frame))
}

/// A latency marker (`NV_LATENCY_MARKER_TYPE`, the same numbers as
/// Streamline's `PCLMarker`) for `frame`.
pub(crate) fn reflex_marker(kind: u32, frame: u64) -> i32 {
    let (Some(f), Some(token)) = (FUNCTIONS.get(), token(frame)) else { return -1 };
    // SAFETY: thread-safe per `sl_pcl.h` for a live frame token.
    unsafe { (f.pcl_set_marker)(kind, token) }
}

/// What a frame gives frame generation: our copies of its depth and motion
/// vectors (in [`INPUT_STATE`]) and what its upscaler dispatch said.
pub(crate) struct Frame<'a> {
    pub depth: &'a ID3D12Resource,
    pub vectors: &'a ID3D12Resource,
    pub render: [u32; 2],
    pub vectors_size: [u32; 2],
    /// FidelityFX's: multiplies the motion vectors into render pixels.
    pub vectors_scale: [f32; 2],
    /// In render pixels.
    pub jitter: [f32; 2],
    pub reset: bool,
    pub planes: [f32; 2],
    /// Vertical, radians.
    pub fov: f32,
    pub depth_inverted: bool,
    pub vectors_jittered: bool,
    /// The title's camera for this frame and how it moved since the frame
    /// before ([`Camera`]). Falls back to the dispatch's projection.
    pub camera: Option<Camera>,
    /// The frame's colour without the interface, at the back buffer's size,
    /// in the state given; tagged where there is one.
    pub hudless: Option<(&'a ID3D12Resource, u32)>,
}

impl Frame<'_> {
    fn valid_inputs(&self) -> Option<(abi::Extent, abi::Extent)> {
        resource_extent(self.depth, self.render, false)
            .zip(resource_extent(self.vectors, self.vectors_size, false))
    }
}

/// The title's camera as Streamline takes it (row vectors, its layout):
/// camera space to clip space and back, without jitter; this frame's clip
/// space to the frame before's and back; the camera's place and axes in the
/// world; and its projection.
#[derive(Clone, Copy)]
pub(crate) struct Camera {
    pub view_to_clip: abi::Float4x4,
    pub clip_to_view: abi::Float4x4,
    pub clip_to_prev_clip: abi::Float4x4,
    pub prev_clip_to_clip: abi::Float4x4,
    pub position: [f32; 3],
    pub up: [f32; 3],
    pub right: [f32; 3],
    pub forward: [f32; 3],
    pub near: f32,
    pub far: f32,
    /// Vertical, radians.
    pub fov: f32,
    pub aspect: f32,
}

const IDENTITY: abi::Float4x4 = [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 0.0], [0.0, 0.0, 1.0, 0.0], [0.0, 0.0, 0.0, 1.0]];

/// Without a title camera, only the motion vectors carry camera motion.
fn constants(f: &Frame, reset: bool) -> Option<abi::Constants> {
    let c = match f.camera {
        Some(camera) => camera,
        None => {
            let view = View::projection_only(f.planes, f.fov, f.render, f.depth_inverted)?;
            let [right, up, forward, position] = view.axes();
            Camera {
                view_to_clip: single(&view.to_clip),
                clip_to_view: single(&view.from_clip),
                clip_to_prev_clip: IDENTITY,
                prev_clip_to_clip: IDENTITY,
                position,
                up,
                right,
                forward,
                near: view.near,
                far: view.far,
                fov: view.fov,
                aspect: view.aspect,
            }
        }
    };
    let scale = |i: usize| {
        let s = if f.vectors_scale[i] == 0.0 { f.vectors_size[i] as f32 } else { f.vectors_scale[i] };
        s / f.vectors_size[i].max(1) as f32
    };
    Some(abi::Constants {
        base: abi::BaseStructure::new(abi::CONSTANTS, 2),
        camera_view_to_clip: c.view_to_clip,
        clip_to_camera_view: c.clip_to_view,
        clip_to_lens_clip: IDENTITY,
        clip_to_prev_clip: c.clip_to_prev_clip,
        prev_clip_to_clip: c.prev_clip_to_clip,
        jitter_offset: f.jitter,
        mvec_scale: [scale(0), scale(1)],
        camera_pinhole_offset: [0.0, 0.0],
        camera_pos: c.position,
        camera_up: c.up,
        camera_right: c.right,
        camera_fwd: c.forward,
        camera_near: c.near,
        camera_far: c.far,
        camera_fov: c.fov,
        camera_aspect_ratio: c.aspect,
        motion_vectors_invalid_value: f32::MAX, // Streamline's INVALID_FLOAT.
        depth_inverted: abi::boolean(f.depth_inverted),
        camera_motion_included: abi::TRUE,
        motion_vectors_3d: abi::FALSE,
        reset: abi::boolean(reset),
        orthographic_projection: abi::FALSE,
        motion_vectors_dilated: abi::FALSE,
        motion_vectors_jittered: abi::boolean(f.vectors_jittered),
        min_relative_linear_depth_object_separation: 40.0,
    })
}

/// Before the host presents a title frame of `size` through Streamline's
/// swap chain: the frame's constants and tags (with `frame`, the inputs of
/// its upscaler dispatch; without, tags emptied: a menu or a load), and the
/// options for `count` frames generated to it (0 off), given when they
/// change. `number` is the frame's number in Reflex's markers. True if
/// frames are generated to it.
pub(crate) fn present(number: u64, frame: Option<&Frame>, size: [u32; 2], buffers: u32, (pending, count): (u32, u32), readback: bool) -> bool {
    if number == 0 {
        crate::pacing::note_requested(0);
        return !resizing();
    }
    if !ready() {
        return false;
    }
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else { return false };
    let Some(token) = token(number) else {
        crate::pacing::note_requested(0);
        let still_on = !resizing();
        once!(warn, number, still_on, "Streamline: no frame token; frames are presented as they are");
        return still_on;
    };
    let viewport = abi::ViewportHandle::new(VIEWPORT);
    let mut given = given();
    let picture_changed = given.history_sizes.is_some_and(|(_, output)| output != size);
    let clear_null_tags = || {
        let tags = [abi::BUFFER_DEPTH, abi::BUFFER_MOTION_VECTORS, abi::BUFFER_HUDLESS_COLOR]
            .map(|kind| abi::ResourceTag::new(std::ptr::null_mut(), kind, abi::VALID_UNTIL_PRESENT, abi::Extent::sized([0, 0])));
        // SAFETY: explicit null tags with zero extent clear stale/partial Streamline inputs.
        unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
    };
    let outcome = if pending == 0 {
        if given.on {
            clear_null_tags();
        }
        TagOutcome::Disabled
    } else if let Some(f) = frame {
        let valid_inputs = f.valid_inputs();
        let prepared = valid_inputs.and_then(|extents| {
            let reset = f.reset || given.force_reset || given.history_reset(f.render, size);
            constants(f, reset).map(|constants| (extents, constants))
        });
        if let Some(((depth_ext, vectors_ext), constants)) = prepared {
            // SAFETY: constants for this frame and viewport.
            let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
            if code != abi::RESULT_OK {
                once!(warn, "Streamline frame generation: slSetConstants: {} ({code})", abi::result_name(code));
            }
            let mut depth = abi::Resource::texture(f.depth.as_raw(), INPUT_STATE);
            let mut vectors = abi::Resource::texture(f.vectors.as_raw(), INPUT_STATE);
            let valid_hudless = f
                .hudless
                .and_then(|(t, state)| resource_extent(t, size, true).map(|ext| (t, state, ext)));
            let mut hudless = valid_hudless.map(|(t, state, ext)| (abi::Resource::texture(t.as_raw(), state), ext));
            let hudless_tag = match hudless.as_mut() {
                Some((r, ext)) => abi::ResourceTag::new(r, abi::BUFFER_HUDLESS_COLOR, abi::VALID_UNTIL_PRESENT, *ext),
                None => abi::ResourceTag::new(std::ptr::null_mut(), abi::BUFFER_HUDLESS_COLOR, abi::VALID_UNTIL_PRESENT, abi::Extent::sized([0, 0])),
            };
            let tags = [
                abi::ResourceTag::new(&mut depth, abi::BUFFER_DEPTH, abi::VALID_UNTIL_PRESENT, depth_ext),
                abi::ResourceTag::new(&mut vectors, abi::BUFFER_MOTION_VECTORS, abi::VALID_UNTIL_PRESENT, vectors_ext),
                hudless_tag,
            ];
            let tagged = if code == abi::RESULT_OK {
                // SAFETY: tags of live textures in the state they are in at present.
                let res = unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
                if res != abi::RESULT_OK {
                    once!(warn, "Streamline frame generation: slSetTagForFrame: {} ({res})", abi::result_name(res));
                }
                res
            } else {
                code
            };
            if code == abi::RESULT_OK && tagged == abi::RESULT_OK {
                given.force_reset = false;
                given.history_sizes = Some((f.render, size));
                once!(
                    info,
                    render = ?f.render,
                    motion_vectors = ?f.vectors_size,
                    picture = ?size,
                    near = constants.camera_near,
                    far = constants.camera_far,
                    fov = constants.camera_fov,
                    depth_inverted = f.depth_inverted,
                    jitter = ?constants.jitter_offset,
                    mvec_scale = ?constants.mvec_scale,
                    camera = f.camera.is_some(),
                    hudless = valid_hudless.is_some(),
                    "Streamline frame generation: the first frame with depth and motion vectors tagged"
                );
                say_inputs(f.camera.is_some(), valid_hudless.is_some());
                TagOutcome::Tagged
            } else {
                clear_null_tags();
                if given.on {
                    TAG_DROPS.fetch_add(1, Relaxed);
                }
                TagOutcome::ApiRejected
            }
        } else {
            once!(
                warn,
                render = ?f.render,
                vectors = ?f.vectors_size,
                valid_extents = valid_inputs.is_some(),
                "Streamline frame generation: invalid projection or input extent; clearing tags"
            );
            clear_null_tags();
            if given.on {
                TAG_DROPS.fetch_add(1, Relaxed);
            }
            TagOutcome::ApiRejected
        }
    } else {
        if given.on {
            TAG_DROPS.fetch_add(1, Relaxed);
            clear_null_tags();
        }
        TagOutcome::MissingInputs
    };
    if outcome != TagOutcome::Tagged {
        given.history_sizes = None;
    }
    let prior_streak = given.untagged_streak;
    let decision = decide_tag_drop(given.on, count, outcome, given.untagged_streak, tag_drop_grace());
    given.untagged_streak = decision.next_streak;
    if decision.arm_reset {
        given.force_reset = true;
    }
    if decision.held_by_grace {
        GRACE_HELD.fetch_add(1, Relaxed);
    }
    let on = decision.target_on;
    let wanted = if on { count } else { 0 };
    let request = (size, buffers, wanted);
    given.presents += 1;
    let mut switched = None;
    let mut refused = None;
    if given.retry_options(request)
        && (on != given.on || wanted != given.asked || (on && picture_changed) || given.failed_options.is_some())
    {
        let mut options = abi::DlssgOptions::new(if on { abi::DLSSG_ON } else { abi::DLSSG_OFF });
        options.flags = abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF;
        options.num_back_buffers = buffers;
        options.color_width = size[0];
        options.color_height = size[1];
        options.on_error_callback = Some(present_error);
        options.num_frames_to_generate = 1;
        if on {
            let mut state = abi::DlssgState::default();
            // SAFETY: a structure to fill, with the options it reads.
            let code = unsafe { (functions.dlssg_get_state)(&viewport, &mut state, &options) };
            let most = if code == abi::RESULT_OK {
                let m = state.num_frames_to_generate_max.max(1);
                VSYNC_SUPPORTED.store(state.is_vsync_support_available == abi::TRUE, Relaxed);
                MOST.store(m, Relaxed);
                m
            } else {
                MOST.load(Relaxed).max(1)
            };
            options.num_frames_to_generate = count.min(crate::mfg::effective_max_generated(most));
        }
        let started = std::time::Instant::now();
        // SAFETY: filled options for the viewport, on the presenting thread.
        let code = unsafe { (functions.dlssg_set_options)(&viewport, &options) };
        let elapsed_us = started.elapsed().as_micros() as u64;
        SET_OPTIONS_MAX_US.fetch_max(elapsed_us, Relaxed);
        let attempted = if on { options.num_frames_to_generate } else { 0 };
        let prior = if given.on { given.count } else { 0 };
        let ok = matches!(code, abi::RESULT_OK | abi::RESULT_WARN_OUT_OF_VRAM);
        if on != given.on || attempted != prior || !ok {
            let cause = transition_cause(on, given.on, outcome, readback);
            given.record(Record {
                cause,
                ok,
                prior: narrow(prior),
                attempted: narrow(attempted),
                accepted: narrow(if ok { attempted } else { prior }),
                prior_streak: narrow(prior_streak),
                new_streak: narrow(decision.next_streak),
                grace: narrow(tag_drop_grace()),
                frame: number,
                code,
                status: STATUS.load(Relaxed),
            });
        }
        if ok {
            given.failed_options = None;
            if on && !given.on {
                SWITCHES_ON.fetch_add(1, Relaxed);
            } else if !on && given.on {
                SWITCHES_OFF.fetch_add(1, Relaxed);
            }
            given.on = on;
            given.count = attempted;
            given.asked = wanted;
            if !on {
                SHOWN.store(0, Relaxed);
            }
            switched = Some((on, attempted, code, elapsed_us));
        } else if given.reject_options(request) {
            refused = Some((request, code));
        }
    }
    if given.on {
        let presents = PRESENTS_ON.fetch_add(1, Relaxed) + 1;
        if (presents == 1 || presents == 240)
            && let Some(host) = crate::host::host()
        {
            host.log_video_memory(if presents == 1 {
                "right before the first present with Streamline's frame generation on"
            } else {
                "240 presents with Streamline's frame generation on later"
            });
        }
    }
    if !given.on || (on && given.asked != wanted) {
        given.history_sizes = None;
    }
    let shown = given.on;
    crate::pacing::note_requested(still_pending(pending, outcome, decision.held_by_grace));
    crate::pacing::note_accepted(if shown { given.count } else { 0 }, false);
    drop(given);
    say_present(crate::pacing::active(), switched, refused);
    shown
}

type Switched = (bool, u32, i32, u64);

static HAD: AtomicU32 = AtomicU32::new(u32::MAX);

fn say_inputs(camera: bool, hudless: bool) {
    let has = u32::from(camera) | (u32::from(hudless) << 1);
    if HAD.swap(has, Relaxed) != has {
        crate::pacing::unpaced!(
            info,
            camera,
            hudless,
            "Skodar: the title's camera (else a still one at the origin) and the colour without the interface, as given now"
        );
    }
}

fn note_status(status: u32) {
    let before = STATUS.swap(status, Relaxed);
    if status != before {
        crate::pacing::unpaced!(
            warn,
            status = format_args!("{:#x}", status),
            "Streamline frame generation: status changed (0 fine, 1 picture too small, 2 Reflex not seen, 4 HDR format, \
             8 constants not valid, 16 back buffer index not asked)"
        );
    }
}

fn say_present(paced: bool, switched: Option<Switched>, refused: Option<(OptionsRequest, i32)>) {
    if paced {
        return;
    }
    if let Some((on, generated_each, code, elapsed_us)) = switched {
        tracing::info!(on, generated_each, code, elapsed_us, result = abi::result_name(code), "Streamline frame generation switched");
    }
    if let Some((request, code)) = refused {
        tracing::warn!(?request, code, result = abi::result_name(code), "Streamline frame generation options refused");
    }
}

unsafe extern "C" fn present_error(error: *const i32) {
    // SAFETY: the error for the call.
    let code = unsafe { error.as_ref() }.copied().unwrap_or(0);
    once!(warn, hresult = format_args!("{:#x}", code as u32), "Streamline frame generation: a present failed");
}

/// After the host's present through Streamline's swap chain: what the
/// driver showed for it, and a change of its status, for the log.
pub(crate) fn presented() {
    if !ready() || !given().on {
        return;
    }
    let Some(functions) = FUNCTIONS.get() else { return };
    let mut state = abi::DlssgState::default();
    let viewport = abi::ViewportHandle::new(VIEWPORT);
    // SAFETY: a structure to fill, no options.
    let code = unsafe { (functions.dlssg_get_state)(&viewport, &mut state, std::ptr::null()) };
    if code != abi::RESULT_OK {
        return;
    }
    SHOWN.store(state.num_frames_actually_presented, Relaxed);
    if state.num_frames_to_generate_max > 0 {
        MOST.store(state.num_frames_to_generate_max, Relaxed);
    }
    note_status(state.status);
}

/// The host's swap chain buffers are about to be made again: turns Streamline
/// frame generation OFF and verifies the API return code. On failure, retains
/// `given.on = true` and omits any synthetic `SWITCHES_OFF` increment so local
/// state never diverges from the driver.
fn still_pending(pending: u32, outcome: TagOutcome, held_by_grace: bool) -> u32 {
    if outcome == TagOutcome::Tagged || held_by_grace { pending } else { 0 }
}

pub(crate) fn resizing() -> bool {
    if !ready() {
        return true;
    }
    let mut given = given();
    given.history_sizes = None;
    if !given.on {
        given.failed_options = None;
        return true;
    }
    let request = ([0, 0], 0, 0);
    if !given.retry_options(request) {
        return false;
    }
    let Some(functions) = FUNCTIONS.get() else { return true };
    let options = abi::DlssgOptions::new(abi::DLSSG_OFF);
    let viewport = abi::ViewportHandle::new(VIEWPORT);
    let started = std::time::Instant::now();
    // SAFETY: filled options.
    let code = unsafe { (functions.dlssg_set_options)(&viewport, &options) };
    let elapsed_us = started.elapsed().as_micros() as u64;
    SET_OPTIONS_MAX_US.fetch_max(elapsed_us, Relaxed);
    resized_off(&mut given, request, code)
}

fn resized_off(given: &mut Given, request: OptionsRequest, code: i32) -> bool {
    given.force_reset = true;
    let ok = matches!(code, abi::RESULT_OK | abi::RESULT_WARN_OUT_OF_VRAM);
    let prior = given.count;
    let streak = given.untagged_streak;
    given.record(Record {
        cause: Cause::Reset,
        ok,
        prior: narrow(prior),
        attempted: 0,
        accepted: if ok { 0 } else { narrow(prior) },
        prior_streak: narrow(streak),
        new_streak: 0,
        grace: narrow(tag_drop_grace()),
        frame: crate::reflex::presenting(),
        code,
        status: STATUS.load(Relaxed),
    });
    if ok {
        given.failed_options = None;
        given.on = false;
        given.count = 0;
        given.asked = 0;
        given.untagged_streak = 0;
        SWITCHES_OFF.fetch_add(1, Relaxed);
        SHOWN.store(0, Relaxed);
        crate::pacing::note_off();
        true
    } else {
        let refused = given.reject_options(request).then_some((request, code));
        say_present(crate::pacing::active(), None, refused);
        false
    }
}

/// Frames the driver showed for the title's last presented one (its own and
/// the generated), 0 while Streamline's frame generation is off.
pub fn shown_each() -> u32 {
    SHOWN.load(Relaxed)
}

pub(crate) fn requested_generated(asked: u32) -> u32 {
    if asked == 0 { 0 } else { asked.min(crate::mfg::effective_max_generated(MOST.load(Relaxed).max(1)).clamp(1, 5)) }
}

#[inline(never)]
pub(crate) fn gated(asked: u32) -> (u32, u32) {
    let pending = requested_generated(asked);
    (pending, crate::pacing::gate_upshift(generating(), pending))
}

/// Frames generated to each of the title's as last given (0 off).
pub(crate) fn generating() -> u32 {
    let given = given();
    if given.on {
        given.count.min(crate::mfg::effective_max_generated(MOST.load(Relaxed).max(1)).clamp(1, 5))
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn skodar_accepts_valid_extents_without_a_camera_and_uses_lh_projection() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32_FLOAT, DXGI_SAMPLE_DESC};

        let mut device: Option<ID3D12Device> = None;
        let mut texture: Option<ID3D12Resource> = None;
        // SAFETY: the device and resource out-parameters have the expected interface types.
        unsafe {
            D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device).unwrap();
            device.as_ref().unwrap().CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                D3D12_HEAP_FLAG_NONE,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: 16,
                    Height: 9,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R32_FLOAT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut texture,
            ).unwrap();
        }
        let texture = texture.unwrap();
        let mut frame = Frame {
            depth: &texture,
            vectors: &texture,
            render: [16, 9],
            vectors_size: [8, 5],
            vectors_scale: [8.0, 5.0],
            jitter: [0.25, -0.375],
            reset: false,
            planes: [1000.0, 0.25],
            fov: 1.0,
            depth_inverted: true,
            vectors_jittered: false,
            camera: None,
            hudless: None,
        };
        let (depth, vectors) = frame.valid_inputs().expect("valid depth and motion-vector extents");
        assert_eq!([depth.width, depth.height], frame.render);
        assert_eq!([vectors.width, vectors.height], frame.vectors_size);

        let constants = constants(&frame, false).expect("projection-only camera");
        let projection = constants.camera_view_to_clip;
        let inverse = constants.clip_to_camera_view;
        assert!(projection.iter().chain(&inverse).flatten().all(|v| v.is_finite()));
        for (i, row) in projection.iter().enumerate() {
            for j in 0..4 {
                let product: f32 = (0..4).map(|k| row[k] * inverse[k][j]).sum();
                assert!((product - IDENTITY[i][j]).abs() < 1e-6);
            }
        }
        let depth_at = |z| (z * projection[2][2] + projection[3][2]) / (z * projection[2][3]);
        assert_eq!(projection[2][3], 1.0);
        assert!((depth_at(0.25) - 1.0_f32).abs() < 1e-6);
        assert!(depth_at(1000.0).abs() < 1e-6);
        assert_eq!(constants.clip_to_prev_clip, IDENTITY);
        assert_eq!(constants.prev_clip_to_clip, IDENTITY);
        assert_eq!(constants.camera_fwd, [0.0, 0.0, 1.0]);
        assert_eq!(constants.camera_pos, [0.0; 3]);
        assert_eq!(constants.camera_near, 0.25);
        assert_eq!(constants.camera_far, 1000.0);
        assert_eq!(constants.camera_fov, frame.fov);
        assert_eq!(constants.camera_aspect_ratio, 16.0_f32 / 9.0);
        assert_eq!(constants.reset, abi::FALSE);
        assert_eq!(constants.motion_vectors_invalid_value, f32::MAX);

        frame.vectors_size = [17, 9];
        assert!(frame.valid_inputs().is_none());
    }

    #[test]
    fn history_resets_after_losing_inputs_or_changing_either_extent() {
        let render = [1920, 1080];
        let output = [3840, 2160];
        let mut given = Given { on: true, count: 1, history_sizes: Some((render, output)), ..Given::idle() };
        assert!(!given.history_reset(render, output));
        assert!(given.history_reset([2560, 1440], output));
        assert!(given.history_reset(render, [2560, 1440]));
        given.history_sizes = None;
        assert!(given.history_reset(render, output));
    }

    #[test]
    fn a_refused_change_keeps_the_last_mode_and_throttles_retries() {
        let request = ([3840, 2160], 3, 4);
        let mut given = Given { on: true, count: 2, ..Given::idle() };
        assert!(given.reject_options(request));
        assert!(!given.reject_options(request));
        assert!(given.on);
        assert_eq!(given.count, 2);
        assert!(!given.retry_options(request));
        assert!(given.retry_options(([3840, 2160], 3, 0)));
        given.failed_options = Some((request, std::time::Instant::now()));
        assert!(given.retry_options(request));
    }

    #[test]
    fn skodar_tag_drop_grace_holds_two_frames_and_switches_off_on_third() {
        assert_eq!(parse_tag_drop_grace(None), 2);
        assert_eq!(parse_tag_drop_grace(Some("0")), 0);
        assert_eq!(parse_tag_drop_grace(Some("2")), 2);
        assert_eq!(parse_tag_drop_grace(Some("99")), 8);

        let grace = 2;
        let mut on = true;
        let mut streak = 0u32;
        let mut switches_off = 0u64;

        // MissingInputs frame 1 -> stays on, arms reset, 0 set_options(OFF)
        let d1 = decide_tag_drop(on, 2, TagOutcome::MissingInputs, streak, grace);
        assert!(d1.target_on);
        assert!(d1.held_by_grace);
        assert!(d1.arm_reset);
        assert_eq!(d1.next_streak, 1);
        streak = d1.next_streak;
        if !d1.target_on && on {
            switches_off += 1;
        }
        on = d1.target_on;

        // MissingInputs frame 2 -> still stays on, arms reset, 0 set_options(OFF)
        let d2 = decide_tag_drop(on, 2, TagOutcome::MissingInputs, streak, grace);
        assert!(d2.target_on);
        assert!(d2.held_by_grace);
        assert!(d2.arm_reset);
        assert_eq!(d2.next_streak, 2);
        streak = d2.next_streak;
        if !d2.target_on && on {
            switches_off += 1;
        }
        on = d2.target_on;
        assert_eq!(switches_off, 0);

        // MissingInputs frame 3 -> exceeds grace, cleanly switches OFF & bumps sl_switches_off == 1
        let d3 = decide_tag_drop(on, 2, TagOutcome::MissingInputs, streak, grace);
        assert!(!d3.target_on);
        assert!(!d3.held_by_grace);
        assert_eq!(d3.next_streak, 3);
        if !d3.target_on && on {
            switches_off += 1;
        }
        assert_eq!(switches_off, 1);
        assert_eq!(
            [d1, d2, d3].map(|d| still_pending(2, TagOutcome::MissingInputs, d.held_by_grace)),
            [2, 2, 0]
        );
        assert_eq!(still_pending(2, TagOutcome::Tagged, false), 2);

        // ApiRejected (invalid constants/tags/extent) MUST NEVER be held ON by grace!
        let d_rej = decide_tag_drop(true, 2, TagOutcome::ApiRejected, 0, grace);
        assert!(!d_rej.target_on);
        assert!(!d_rej.held_by_grace);
        assert!(d_rej.arm_reset);
        assert_eq!(still_pending(2, TagOutcome::ApiRejected, d_rej.held_by_grace), 0);

        // When count == 0 (user disables FG), always switches off immediately regardless of grace
        let d_off = decide_tag_drop(true, 0, TagOutcome::Disabled, 0, grace);
        assert!(!d_off.target_on);
        assert!(!d_off.held_by_grace);
    }

    #[test]
    fn transitions_name_why_the_count_moved() {
        let grace = 2;
        let d3 = decide_tag_drop(true, 1, TagOutcome::MissingInputs, 2, grace);
        assert!(!d3.target_on);
        assert_eq!(transition_cause(d3.target_on, true, TagOutcome::MissingInputs, false), Cause::TagGap);
        assert_eq!(transition_cause(true, false, TagOutcome::Tagged, false), Cause::Enabled);
        assert_eq!(transition_cause(true, true, TagOutcome::Tagged, false), Cause::Multiplier);
        assert_eq!(transition_cause(false, true, TagOutcome::Disabled, false), Cause::Toggle);
        assert_eq!(transition_cause(false, true, TagOutcome::Disabled, true), Cause::Readback);
        assert_eq!(transition_cause(false, true, TagOutcome::ApiRejected, false), Cause::ApiRejected);
        assert_eq!(transition_cause(false, true, TagOutcome::Tagged, false), Cause::Reset);
        assert_eq!((narrow(2), narrow(300)), (2, u8::MAX));
    }

    #[test]
    fn a_two_to_three_times_switch_is_queued_only_while_the_cap_is_on() {
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ring = &crate::pacing::transitions::RING;
        ring.drain(|_, _| {});
        let up = Record {
            cause: transition_cause(true, true, TagOutcome::Tagged, false),
            ok: true,
            prior: 1,
            attempted: 2,
            accepted: 2,
            prior_streak: 0,
            new_streak: 0,
            grace: 2,
            frame: 4200,
            code: 0,
            status: 0,
        };
        let mut given = Given { on: true, count: 1, presents: 1, ..Given::idle() };
        crate::pacing::testing::force(Some(crate::pacing::CapRequest::Off));
        given.record(up);
        let mut lines = Vec::new();
        ring.drain(|r, repeats| lines.push(crate::pacing::transitions::line(&r, repeats)));
        assert!(lines.is_empty());
        crate::pacing::testing::force(Some(crate::pacing::CapRequest::Auto));
        given.record(up);
        ring.drain(|r, repeats| lines.push(crate::pacing::transitions::line(&r, repeats)));
        crate::pacing::testing::force(None);
        assert_eq!(
            lines,
            ["fg_transition reason=multiplier prior=2x attempted=3x accepted=3x untagged_streak=0->0 grace=2 frame=4200 code=0 status=0x0 repeats=0"]
        );
    }

    #[test]
    fn a_switch_and_a_refusal_reach_the_real_writer_only_while_the_cap_is_off() {
        larp_core::logging::init();
        let both = |paced: bool| {
            crate::pacing::counting::allocations(|| {
                for _ in 0..8 {
                    say_present(paced, Some((true, 2, 0, 120)), Some((([3840, 2160], 3, 0), -1)));
                }
            })
            .1
        };
        let silent = |paced: bool| tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || both(paced));
        assert_eq!(both(true), silent(true));
        assert!(both(false) >= silent(false) + 16, "{} {}", both(false), silent(false));
    }

    #[test]
    fn a_confirmed_resize_off_clears_the_pending_count_and_a_refusal_keeps_the_accepted_one() {
        use crate::pacing::{CapPolicy, CapRequest, FgCounts, Observed, Refresh};
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::pacing::observe_refresh(Some(Refresh::hz(144)), true);
        let base_now = || {
            let fg = crate::pacing::fg();
            let seen = Observed {
                refresh: crate::pacing::refresh(),
                requested_generated: fg.requested,
                confirmed_generated: fg.accepted,
                vendor_pacer: false,
                dynamic_target: false,
                reflex_can_limit: true,
                title_interval_ns: 0,
            };
            (fg, crate::pacing::plan(CapRequest::Auto, seen, 1, CapPolicy::default()).resolved.ok().map(|r| r.base_millihz))
        };
        crate::pacing::note_requested(2);
        crate::pacing::note_accepted(2, false);
        let request = ([0, 0], 0, 0);
        let mut given = Given { on: true, count: 2, asked: 2, ..Given::idle() };
        let refused = (resized_off(&mut given, request, -1), given.on, given.count, base_now());
        let confirmed = (resized_off(&mut given, request, abi::RESULT_OK), given.on, given.count, base_now());
        crate::pacing::testing::drain_records();
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        let fg = |requested, accepted| FgCounts { requested, accepted, dynamic: false };
        assert_eq!(refused, (false, true, 2, (fg(2, 2), Some(46_000))));
        assert_eq!(confirmed, (true, false, 0, (fg(0, 0), Some(138_000))));
    }

    #[test]
    fn the_present_gates_the_count_the_card_can_generate_not_the_one_asked() {
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        crate::pacing::testing::force(Some(crate::pacing::CapRequest::Auto));
        let most = MOST.swap(1, Relaxed);
        let pending = requested_generated(5);
        crate::pacing::arm(pending);
        let presented = gated(5);
        MOST.store(most, Relaxed);
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        assert!(pending < 5, "{pending}");
        assert_eq!(presented, (pending, pending));
    }

    #[test]
    fn a_resize_refusal_between_tagged_presents_reaches_the_real_writer_only_while_the_cap_is_off() {
        use crate::pacing::CapRequest;
        larp_core::logging::init();
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        let request = ([0, 0], 0, 0);
        let cycle = || {
            let mut given = Given { on: true, count: 2, asked: 2, ..Given::idle() };
            crate::pacing::counting::allocations(|| {
                for _ in 0..8 {
                    resized_off(&mut given, request, -1);
                    given.failed_options = None;
                    given.presents += 240;
                }
            })
            .1
        };
        crate::pacing::testing::force(Some(CapRequest::Auto));
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), cycle);
        crate::pacing::testing::drain_records();
        let mut counted = Vec::with_capacity(2);
        for cap in [CapRequest::Auto, CapRequest::Off] {
            crate::pacing::testing::force(Some(cap));
            let silent = tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), cycle);
            let queued = crate::pacing::testing::drain_records().len();
            let written = cycle();
            counted.push((cap, silent, written, queued + crate::pacing::testing::drain_records().len()));
        }
        crate::pacing::testing::drain_records();
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        let [(auto, auto_silent, auto_written, auto_queued), (off, off_silent, off_written, off_queued)] = counted[..] else { panic!("{counted:?}") };
        assert_eq!((auto, off, auto_queued, off_queued), (CapRequest::Auto, CapRequest::Off, 16, 0));
        assert_eq!(auto_written, auto_silent, "{counted:?}");
        assert!(off_written >= off_silent + 8, "{counted:?}");
    }

    #[test]
    fn requested_generated_is_held_within_the_drivers_most() {
        assert_eq!(requested_generated(0), 0);
        assert!(requested_generated(5) >= 1 && requested_generated(5) <= 5);
    }

    #[test]
    fn skodar_extent_validation_rejects_oversized_and_mismatched_hudless() {
        let sub = validate_extent([1280, 720], [1920, 1080], false).expect("valid dynamic-res region");
        assert_eq!((sub.top, sub.left, sub.width, sub.height), (0, 0, 1280, 720));
        assert!(validate_extent([1920, 1080], [1280, 720], false).is_none());
        assert!(validate_extent([1920, 1080], [1920, 1080], true).is_some());
        assert!(validate_extent([1920, 1080], [1280, 720], true).is_none());
        assert!(validate_extent([1280, 720], [1920, 1080], true).is_none());
    }
    fn status_flips() {
        STATUS.store(0, Relaxed);
        for each in 0..8 {
            note_status(if each % 2 == 0 { 2 } else { 0 });
        }
    }

    fn inputs_flip() {
        HAD.store(u32::MAX, Relaxed);
        for each in 0..8 {
            say_inputs(true, each % 2 == 0);
        }
    }

    #[test]
    fn status_and_input_changes_reach_the_real_writer_only_while_the_cap_is_off() {
        use crate::pacing::CapRequest;
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        let (status, had) = (STATUS.load(Relaxed), HAD.load(Relaxed));
        let counted = crate::slfg::tests::allocations_per_site([status_flips, inputs_flip]);
        STATUS.store(status, Relaxed);
        HAD.store(had, Relaxed);
        let [(auto, auto_silent, auto_written), (off, off_silent, off_written)] = counted[..] else { panic!("{counted:?}") };
        assert_eq!((auto, off), (CapRequest::Auto, CapRequest::Off));
        assert_eq!(auto_written, auto_silent, "{counted:?}");
        for (written, silent) in off_written.into_iter().zip(off_silent) {
            assert!(written >= silent + 8, "{counted:?}");
        }
    }
}
