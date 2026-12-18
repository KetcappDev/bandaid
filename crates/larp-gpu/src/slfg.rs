//! DLSS Frame Generation and Reflex through NVIDIA Streamline: the second
//! frame generation backend, where it is the path that shows
//! generated frames under Proton.
//!
//! `LARP_FG_BACKEND` picks the backend of DLSS frame generation:
//!
//! - `streamline` (opt-in, never the default): Streamline's `sl.interposer.dll`
//!   and its plugins (`sl.dlss_g.dll`, `sl.reflex.dll`, `sl.pcl.dll`,
//!   `sl.common.dll`, `nvngx_dlssg.dll`) are loaded from a folder
//!   ([`dir`]) when the host device is made; the direct queue is made through
//!   Streamline's device proxy and the swap chain through its DXGI factory
//!   proxy, so the swap chain is Streamline's and DLSS-G generates and paces
//!   the frames itself at each of our presents. Every present is tagged with
//!   the copies of the frame's depth and motion vectors that
//!   [`crate::dlssfg`] takes at the title's upscaler dispatch, and with
//!   constants made from the same camera. Reflex's sleep and PCL markers
//!   ([`crate::reflex`]) go through Streamline (DLSS-G needs them).
//! - `ngx` (the default, on Windows and under Wine alike): larp's own path, NGX's frame generation
//!   evaluated by the layer and paced by its own thread ([`crate::dlssfg`]).
//!
//! `LARP_STREAMLINE_DIR` names the folder; without it the first of
//! `<exe>\streamline` and `<exe>\dlss` that
//! holds `sl.interposer.dll`. `LARP_STREAMLINE_VERIFY=0` skips the
//! signature check of the interposer and the Ada DLSS-G preload. `LARP_STREAMLINE_LOG=<folder>`:
//! Streamline's own verbose log there. `LARP_SL_BUFFERS` (2..8, default 2):
//! back buffers of the swap chain while Streamline owns it.
//!
//! How many frames are generated follows the layer's frame generation
//! setting (its menu: 2x to 6x), within what DLSS-G says this card gives.
//! Anything missing leaves our plain present as it was, with a warning.
//!
//! With MFG Unlocker asked for (`LARP_MFG_UNLOCKER`), `LARP_FG_BACKEND` not
//! set and Streamline's files found ([`find_runtime`]), `larp run` picks
//! this backend itself ([`prefer`]): the unlocker lets DLSS frame generation
//! through only once Streamline has started (`slInit`, `slSetD3DDevice`),
//! and refuses every creation on the `ngx` path (`0xBAD00001`).
//!
//! Without `LARP_FG_BACKEND=streamline` (or that pick) nothing of this module runs:
//! [`init`] is not called, nothing is loaded, and every hook in
//! `crate::host`, `crate::dlssfg` and `crate::reflex` sees it as off.

#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub(crate) mod abi;

use std::collections::VecDeque;
use std::ffi::{CStr, c_char, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::Interface;

const INTERPOSER: &str = "sl.interposer.dll";
/// The project id NGX is given (engine "custom", no NVIDIA application id).
pub(crate) const PROJECT_ID: &CStr = c"4e1b7a3c-52d9-4f60-8c2e-91a7d3b5f04c";
const ENGINE_VERSION: &CStr = c"larp 0.1";
/// Frame generation wants viewport 0.
const VIEWPORT_FG: u32 = 0;
/// `D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE`: the state of rest of
/// the input copies of `crate::dlssfg`.
const INPUT_STATE: u32 = 0x40;

macro_rules! once {
    ($level:ident, $($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::$level!($($arg)*));
    }};
}

fn backend_streamline_from(env: Option<&str>, preferred: bool, frame_warp: bool) -> bool {
    if frame_warp {
        return false;
    }
    let env_on = env
        .map(|v| v.trim().to_ascii_lowercase())
        .is_some_and(|v| v == "streamline" || v == "sl");
    env_on || preferred
}

/// Whether DLSS frame generation goes through Streamline: only with
/// `LARP_FG_BACKEND=streamline` (or `sl`), or when `larp run` picked it for
/// MFG Unlocker ([`prefer`]), and NEVER when Reflex 2 Frame Warp
/// (`crate::framewarp::wanted()`) is active (Frame Warp requires the native
/// host-paced `dlssfg::present` swap chain; Streamline's proxy swap chain
/// bypasses `dlssfg::present` and leaves Frame Warp stuck in bypass).
pub fn backend_streamline() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let env = std::env::var("LARP_FG_BACKEND").ok();
        let preferred = PREFERRED.load(Acquire);
        let warp = crate::framewarp::wanted();
        let wanted = backend_streamline_from(env.as_deref(), preferred, false);
        let active = backend_streamline_from(env.as_deref(), preferred, warp);
        if wanted && warp {
            tracing::info!(
                "frame generation: Streamline swap-chain proxy disabled while Reflex 2 Frame Warp is active;                  using native host-paced presenter"
            );
        } else if active && env.as_deref().is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "streamline" | "sl")) {
            tracing::info!("frame generation: Streamline backend asked for (LARP_FG_BACKEND=streamline)");
        }
        active
    })
}

/// [`prefer`] was called.
static PREFERRED: AtomicBool = AtomicBool::new(false);

/// Picks the Streamline backend without `LARP_FG_BACKEND`: `larp run` does
/// when MFG Unlocker is asked for, the variable is not set and
/// [`find_runtime`] found Streamline (the unlocker lets DLSS frame
/// generation through only after Streamline's start). Call before the host
/// device is made; later it changes nothing.
pub fn prefer() {
    PREFERRED.store(true, Release);
}

struct Library(windows_sys::Win32::Foundation::HMODULE);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: this owns the reference LoadLibraryExW took.
        unsafe { windows_sys::Win32::Foundation::FreeLibrary(self.0) };
    }
}

// SAFETY: a module handle.
unsafe impl Send for Library {}
// SAFETY: as above.
unsafe impl Sync for Library {}

struct Sl {
    _library: Library,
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

#[derive(Default)]
struct Functions {
    dlssg_set_options: Option<abi::SlDlssgSetOptions>,
    dlssg_get_state: Option<abi::SlDlssgGetState>,
    reflex_set_options: Option<abi::SlReflexSetOptions>,
    reflex_sleep: Option<abi::SlReflexSleep>,
    pcl_set_marker: Option<abi::SlPclSetMarker>,
}

static FUNCTIONS: OnceLock<Functions> = OnceLock::new();
/// slInit said DLSS-G and Reflex are supported on this adapter.
static SUPPORTED: AtomicBool = AtomicBool::new(false);
/// The device was handed over and the functions found.
static FG_READY: AtomicBool = AtomicBool::new(false);
static REFLEX_READY: AtomicBool = AtomicBool::new(false);
/// Our swap chain is Streamline's proxy.
static SWAP_CHAIN_PROXIED: AtomicBool = AtomicBool::new(false);
/// Why Streamline is not in, for the menu's status.
static WHY_NOT: OnceLock<String> = OnceLock::new();

struct Proxies {
    _device: ID3D12Device,
    queue: ID3D12CommandQueue,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Proxies {}
// SAFETY: as above.
unsafe impl Sync for Proxies {}

static PROXIES: OnceLock<Proxies> = OnceLock::new();

/// Frame generation through Streamline can run: device and swap chain are
/// its proxies.
pub(crate) fn live() -> bool {
    FG_READY.load(Acquire) && SWAP_CHAIN_PROXIED.load(Acquire)
}

/// The device was handed to Streamline for frame generation (its swap chain
/// is made through it when the presenter is made).
pub(crate) fn ready() -> bool {
    FG_READY.load(Acquire)
}

/// Reflex goes through Streamline ([`crate::reflex`]).
pub(crate) fn reflex_ready() -> bool {
    REFLEX_READY.load(Acquire)
}

/// Whether DLSS-G reports VSync support on this adapter (`DlssgState::is_vsync_support_available`).
static VSYNC_SUPPORTED: AtomicBool = AtomicBool::new(false);

/// Whether Streamline DLSS-G reports VSync support on this adapter.
pub(crate) fn vsync_supported() -> bool {
    VSYNC_SUPPORTED.load(Relaxed)
}

fn parse_sl_buffers(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok())
        .filter(|n| (2..=8).contains(n))
        .unwrap_or(2)
}

/// The back buffers of a swap chain Streamline owns (`LARP_SL_BUFFERS`, 2..=8, default 2).
pub(crate) fn buffers() -> u32 {
    static N: OnceLock<u32> = OnceLock::new();
    *N.get_or_init(|| parse_sl_buffers(std::env::var("LARP_SL_BUFFERS").ok().as_deref()))
}

/// Consecutive transient untagged frames to hold `DLSSG_ON` (while still clearing
/// invalid depth/mvec tags via null `slSetTagForFrame` and forcing `constants.reset`
/// on the next valid frame) before switching `DLSSG_OFF`.
/// LARP_SL_TAG_DROP_GRACE (0..=8, default 2).
/// Zero effect when Streamline FG is OFF.
fn parse_tag_drop_grace(raw: Option<&str>) -> u32 {
    raw.and_then(|v| v.trim().parse::<u32>().ok()).map_or(2, |n| n.min(8))
}

fn tag_drop_grace() -> u32 {
    static GRACE: OnceLock<u32> = OnceLock::new();
    *GRACE.get_or_init(|| {
        let g = parse_tag_drop_grace(std::env::var("LARP_SL_TAG_DROP_GRACE").ok().as_deref());
        if g > 0 {
            tracing::info!(
                grace_frames = g,
                "Streamline: transient tag-drop grace active (LARP_SL_TAG_DROP_GRACE; null tags cleared each untagged frame, history reset on return)"
            );
        }
        g
    })
}

/// The folder Streamline is loaded from: `LARP_STREAMLINE_DIR`, else the
/// first of the usual places that holds the interposer.
pub fn dir() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("LARP_STREAMLINE_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(v));
    }
    usual_dirs().into_iter().find(|d| d.join(INTERPOSER).is_file())
}

/// The usual places of Streamline's folder, in the order they are tried.
fn usual_dirs() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf)) {
        candidates.push(exe_dir.join("streamline"));
        candidates.push(exe_dir.join("dlss"));
    }
    if let Some(dlss) = std::env::var_os("LARP_DLSS_PATH").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(dlss));
    }
    candidates
}

/// What Streamline loads from its folder for frame generation, besides the
/// interposer: the plugins of the features [`init`] asks for.
const PLUGINS: [&str; 4] = ["sl.common.dll", "sl.dlss_g.dll", "sl.reflex.dll", "sl.pcl.dll"];

/// A file of Streamline's that is not there, and the folders it was looked
/// for in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingFile {
    pub file: &'static str,
    pub searched: Vec<PathBuf>,
}

/// The folder [`dir`] gives if the interposer and every plugin of frame
/// generation are in it, else the first file missing. Nothing is loaded or
/// verified here: [`init`] does both.
pub fn find_runtime() -> Result<PathBuf, MissingFile> {
    let Some(dir) = dir().filter(|d| d.join(INTERPOSER).is_file()) else {
        let searched = match std::env::var_os("LARP_STREAMLINE_DIR").filter(|v| !v.is_empty()) {
            Some(v) => vec![PathBuf::from(v)],
            None => usual_dirs(),
        };
        return Err(MissingFile { file: INTERPOSER, searched });
    };
    check_plugins(dir)
}

pub(crate) fn check_plugins(dir: PathBuf) -> Result<PathBuf, MissingFile> {
    match PLUGINS.iter().find(|file| !dir.join(file).is_file()) {
        Some(&file) => Err(MissingFile { file, searched: vec![dir] }),
        None => Ok(dir),
    }
}

/// Loads Streamline and asks for DLSS-G, Reflex and PCL; call once, before
/// the host device is made, and only with [`backend_streamline`] (the
/// caller checks; this checks again). Fails soft: logged, and the plain
/// present stays.
pub(crate) fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        if !backend_streamline() {
            return;
        }
        match load_and_init() {
            Ok(()) => {}
            Err(why) => {
                tracing::warn!("Streamline frame generation (LARP_FG_BACKEND=streamline): {why}; larp's own present stays");
                let _ = WHY_NOT.set(why);
            }
        }
    });
}

const NVIDIA_VENDOR_ID: u32 = 0x10de;

/// Returns whether any enumerated hardware adapter belongs to NVIDIA (`0x10de`).
/// Keeps Streamline (`sl.interposer.dll`) from loading or calling `slInit` on
/// pure AMD/Intel systems while still allowing hybrid AMD-iGPU + NVIDIA-dGPU laptops.
fn has_nvidia_vendor(vendors: &[u32]) -> bool {
    vendors.contains(&NVIDIA_VENDOR_ID)
}

/// Enumerates PCI vendor IDs of all non-software DXGI adapters on the host.
fn hardware_adapter_vendors() -> Vec<u32> {
    let mut vendors = Vec::new();
    // SAFETY: standard DXGI factory/adapter enumeration with no aliasing pointers.
    unsafe {
        let Ok(factory): Result<IDXGIFactory1, _> = CreateDXGIFactory1() else {
            return vendors;
        };
        let mut idx = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(idx) {
            idx += 1;
            if let Ok(desc) = adapter.GetDesc1() {
                if (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) == 0 {
                    vendors.push(desc.VendorId);
                }
            }
        }
    }
    vendors
}

/// Rejects Streamline interposer loading on pure non-NVIDIA systems (e.g. AMD-only
/// desktops) while allowing NVIDIA and hybrid AMD-iGPU + NVIDIA-dGPU hosts.
pub(crate) fn check_nvidia_adapter(interposer: &str) -> Result<(), String> {
    let vendors = hardware_adapter_vendors();
    if !vendors.is_empty() && !has_nvidia_vendor(&vendors) {
        let list = vendors
            .iter()
            .map(|v| format!("0x{v:04x}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "no NVIDIA GPU found (adapters: [{list}]); skipping {interposer} load"
        ));
    }
    Ok(())
}

fn load_and_init() -> Result<(), String> {
    check_nvidia_adapter(INTERPOSER)?;
    let dir = dir().ok_or_else(|| {
        format!("no {INTERPOSER} found (LARP_STREAMLINE_DIR, <exe>\\streamline, <exe>\\dlss)")
    })?;
    let path = std::path::absolute(dir.join(INTERPOSER)).map_err(|e| e.to_string())?;
    if !path.is_file() {
        return Err(format!("no {INTERPOSER} in {}", dir.display()));
    }
    let verify = !std::env::var("LARP_STREAMLINE_VERIFY").is_ok_and(|v| v.trim() == "0");
    if verify {
        verify_signature(&path)?;
    } else {
        tracing::warn!("Streamline: DLL signatures are not checked (LARP_STREAMLINE_VERIFY=0)");
    }
    let loaded = load(&path)?;
    let _ = SL.set(loaded);
    let sl = SL.get().ok_or("Streamline was loaded twice")?;
    let dlss_dir = crate::dlss::model_folder().map(PathBuf::from).filter(|d| d.is_dir());
    let search_dirs = plugin_search_paths(&dir, dlss_dir.as_deref());
    let wide_dirs: Vec<Vec<u16>> = search_dirs.iter().map(|p| wide(p)).collect();
    let paths: Vec<*const u16> = wide_dirs.iter().map(|w| w.as_ptr()).collect();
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
        // No downloads (OTA): only what is in the folder runs.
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
        project_id: PROJECT_ID.as_ptr(),
        render_api: abi::RENDER_API_D3D12,
    };
    let code = init_with_prepared_provider(
        || prepare_ada_provider(&search_dirs, verify),
        // SAFETY: a filled preferences structure; the library copies what it keeps.
        || unsafe { (sl.init)(&preferences, abi::SDK_VERSION) },
    );
    if code != 0 {
        return Err(format!("slInit failed: {} ({code})", abi::result_name(code)));
    }
    let adapter = streamline_adapter();
    let luid = adapter.as_ref().map(|a| a.luid);
    let supported = |feature: u32, name: &str| -> bool {
        let Some(luid) = luid else { return false };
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
            tracing::info!(requirements = needs, "Streamline: {name} is supported on this GPU");
            true
        } else {
            let hint = unsupported_hint(code, Some(luid));
            tracing::warn!(requirements = needs, "Streamline: {name} is not supported here: {} ({code}){hint}", abi::result_name(code));
            false
        }
    };
    let framegen = supported(abi::FEATURE_DLSS_G, "DLSS Frame Generation");
    let reflex = supported(abi::FEATURE_REFLEX, "Reflex");
    tracing::info!(
        library = %path.display(),
        adapter = adapter.as_ref().map_or("?", |a| a.name.as_str()),
        framegen,
        reflex,
        "Streamline loaded (manual hooking, no downloads)"
    );
    if !(framegen && reflex) {
        return Err("DLSS Frame Generation or Reflex is not supported on this adapter (see above)".into());
    }
    SUPPORTED.store(true, Release);
    Ok(())
}

#[cfg(test)]
#[test]
fn provider_is_prepared_before_streamline_can_cache_the_limit() {
    let patched = std::cell::Cell::new(false);
    let cached_limit = init_with_prepared_provider(|| patched.set(true), || if patched.get() { 4 } else { 2 });
    assert_eq!(cached_limit, 4);
}

fn init_with_prepared_provider(prepare: impl FnOnce(), init: impl FnOnce() -> i32) -> i32 {
    prepare();
    init()
}

const MAX_OTA_DLSSG_PRELOADS: usize = 32;

fn collect_ota_dlssg_bins(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth == 0 || out.len() >= MAX_OTA_DLSSG_PRELOADS {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    // Sort descending so newest versioned OTA directories / `.bin` modules
    // (e.g. `160_E658700.bin`) are preloaded before older cached versions.
    paths.sort();
    paths.reverse();
    for path in paths {
        if out.len() >= MAX_OTA_DLSSG_PRELOADS {
            break;
        }
        if path.is_dir() {
            collect_ota_dlssg_bins(&path, depth - 1, out);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bin"))
        {
            out.push(path);
        }
    }
}

/// Discovers local `nvngx_dlssg.dll` (across all search directories) and cached
/// NVIDIA NGX OTA `.bin` modules under `%ProgramData%\NVIDIA\NGX\models\{dlssg,dlss_g}`
/// so Ada MFG unlock can preload and patch them before Streamline or Skodar
/// caches `numFramesToGenerateMax`.
fn discover_ada_provider_paths(search_dirs: &[PathBuf], program_data: Option<&Path>) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for local in search_dirs.iter().map(|dir| dir.join("nvngx_dlssg.dll")).filter(|file| file.is_file()) {
        if !found.iter().any(|existing| same_path(existing, &local)) {
            found.push(local);
        }
    }
    if let Some(root) = program_data {
        let models = root.join("NVIDIA").join("NGX").join("models");
        let mut ota_bins = Vec::new();
        for sub in ["dlssg", "dlss_g"] {
            collect_ota_dlssg_bins(&models.join(sub), 4, &mut ota_bins);
        }
        for bin in ota_bins {
            if !found.iter().any(|existing| same_path(existing, &bin)) {
                found.push(bin);
            }
        }
    }
    found
}

fn set_device_with_ada_unlock(mut unlock: impl FnMut(), set_device: impl FnOnce() -> i32) -> i32 {
    unlock();
    let code = set_device();
    unlock();
    code
}

/// Streamline can cache the DLSS-G limit while initializing. Load and patch
/// local `nvngx_dlssg.dll` and cached NVIDIA NGX OTA `.bin` modules before
/// that first query.
pub(crate) fn prepare_ada_provider(search_dirs: &[PathBuf], verify: bool) {
    use crate::mfg;
    if !mfg::enabled() || mfg::external_loaded() || mfg::arch() != mfg::Arch::Ada {
        return;
    }
    // Hold preloads across initialization and device registration so NGX
    // can reuse patched modules rather than reload unpatched images.
    static PROVIDERS: OnceLock<Vec<Library>> = OnceLock::new();
    let program_data = std::env::var_os("ProgramData")
        .or_else(|| std::env::var_os("PROGRAMDATA"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    let _ = PROVIDERS.get_or_init(|| {
        let mut loaded_libs = Vec::new();
        for path in discover_ada_provider_paths(search_dirs, Some(&program_data)) {
            let loaded = (|| {
                if verify {
                    verify_signature(&path)?;
                }
                load_library(&path).map_err(|err| err.to_string())
            })();
            match loaded {
                Ok(library) => loaded_libs.push(library),
                Err(why) => tracing::warn!(provider = %path.display(), %why, "Streamline: could not preload DLSS-G for Ada unlock"),
            }
        }
        loaded_libs
    });
    mfg::try_unlock_loaded_providers();
}

fn requirements(sl: &Sl, feature: u32) -> String {
    // SAFETY: plain data; pointers null, counts zero.
    let mut r: abi::FeatureRequirements = unsafe { std::mem::zeroed() };
    r.base = abi::BaseStructure::new(abi::FEATURE_REQUIREMENTS, 2);
    // SAFETY: a structure to fill.
    if unsafe { (sl.get_feature_requirements)(feature, &mut r) } != 0 {
        return "?".into();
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Adapter {
    pub(crate) name: String,
    pub(crate) luid: LUID,
    flags: u32,
}

impl From<DXGI_ADAPTER_DESC1> for Adapter {
    fn from(desc: DXGI_ADAPTER_DESC1) -> Self {
        let len = desc.Description.iter().position(|&c| c == 0).unwrap_or(desc.Description.len());
        Adapter { name: String::from_utf16_lossy(&desc.Description[..len]), luid: desc.AdapterLuid, flags: desc.Flags }
    }
}

static ASKED_ADAPTER: OnceLock<LUID> = OnceLock::new();

pub(crate) fn streamline_adapter() -> Option<Adapter> {
    let adapter = host_adapter(adapters_by_performance(), adapters_by_output)?;
    let _ = ASKED_ADAPTER.set(adapter.luid);
    Some(adapter)
}

pub(crate) fn warn_if_device_adapter_differs(device: LUID) {
    if let Some(asked) = ASKED_ADAPTER.get().filter(|asked| **asked != device) {
        tracing::warn!(?asked, ?device, "Streamline was asked about another adapter than the host device's");
    }
}

fn host_adapter(by_performance: Vec<Adapter>, by_output: impl FnOnce() -> Vec<Adapter>) -> Option<Adapter> {
    by_performance
        .into_iter()
        .find(|a| a.flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0)
        .or_else(|| by_output().into_iter().next())
}

fn adapters_by_performance() -> Vec<Adapter> {
    let Ok(factory) = (unsafe { CreateDXGIFactory2::<IDXGIFactory6>(DXGI_CREATE_FACTORY_FLAGS(0)) }) else {
        return Vec::new();
    };
    (0..)
        .map_while(|i| unsafe { factory.EnumAdapterByGpuPreference::<IDXGIAdapter1>(i, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE) }.ok())
        .filter_map(|a| unsafe { a.GetDesc1() }.ok())
        .map(Adapter::from)
        .collect()
}

fn adapters_by_output() -> Vec<Adapter> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    (0..)
        .map_while(|i| unsafe { factory.EnumAdapters1(i) }.ok())
        .filter_map(|a| unsafe { a.GetDesc1() }.ok())
        .map(Adapter::from)
        .collect()
}

pub(crate) fn unsupported_hint(code: i32, adapter: Option<LUID>) -> &'static str {
    match (code, adapter) {
        (abi::RESULT_OS_DISABLED_HWS, Some(luid)) => crate::hags::Hags::of(luid).disabled_hint(),
        (abi::RESULT_OS_DISABLED_HWS, None) => crate::hags::Hags::Off.disabled_hint(),
        (abi::RESULT_DRIVER_OUT_OF_DATE, _) => " (update the NVIDIA driver)",
        _ => "",
    }
}

#[cfg(test)]
mod adapter_tests {
    use super::*;

    fn adapter(name: &str, luid: u32, flags: u32) -> Adapter {
        Adapter { name: name.into(), luid: LUID { LowPart: luid, HighPart: 0 }, flags }
    }

    fn software() -> u32 {
        DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32
    }

    #[test]
    fn streamline_is_asked_about_the_high_performance_gpu_not_the_igpu_on_output_zero() {
        let igpu = adapter("AMD Radeon(TM) Graphics", 0x1_1001, 0);
        let dgpu = adapter("NVIDIA GeForce RTX 5080", 0x2_2002, 0);
        let basic = adapter("Microsoft Basic Render Driver", 0x3_3003, software());
        let by_output = vec![igpu.clone(), dgpu.clone(), basic.clone()];
        let picked = host_adapter(vec![dgpu.clone(), igpu, basic], || by_output);
        assert_eq!(picked.map(|a| a.luid), Some(dgpu.luid));
    }

    #[test]
    fn software_adapters_are_skipped_like_the_host_device_skips_them() {
        let basic = adapter("Microsoft Basic Render Driver", 7, software());
        let dgpu = adapter("NVIDIA GeForce RTX 5080", 9, 0);
        let picked = host_adapter(vec![basic, dgpu.clone()], || panic!("the high-performance list had a GPU"));
        assert_eq!(picked, Some(dgpu));
    }

    #[test]
    fn without_a_hardware_high_performance_adapter_the_default_adapter_is_asked() {
        let basic = adapter("Microsoft Basic Render Driver", 7, software());
        let first_output = adapter("NVIDIA GeForce RTX 4090", 3, 0);
        let second_output = adapter("AMD Radeon(TM) Graphics", 4, 0);
        let outputs = || vec![first_output.clone(), second_output.clone()];
        assert_eq!(host_adapter(vec![basic], outputs), Some(first_output.clone()));
        assert_eq!(host_adapter(Vec::new(), outputs), Some(first_output.clone()));
        assert_eq!(host_adapter(Vec::new(), Vec::new), None);
    }

    #[test]
    fn the_hint_for_disabled_scheduling_comes_from_windows_not_a_fixed_string() {
        assert_eq!(unsupported_hint(abi::RESULT_DRIVER_OUT_OF_DATE, None), " (update the NVIDIA driver)");
        assert_eq!(unsupported_hint(abi::RESULT_ADAPTER_NOT_SUPPORTED, None), "");
        assert_eq!(unsupported_hint(abi::RESULT_OS_DISABLED_HWS, None), crate::hags::Hags::Off.disabled_hint());
        let missing = LUID { LowPart: u32::MAX, HighPart: i32::MAX };
        assert!(!unsupported_hint(abi::RESULT_OS_DISABLED_HWS, Some(missing)).is_empty());
    }
}

unsafe extern "C" fn log_message(kind: u32, message: *const c_char) {
    if message.is_null() {
        return;
    }
    // SAFETY: a NUL-terminated message for the call.
    let text = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    let text = text.trim_end();
    // (Every plugin in the folder that was not asked for says so.)
    if text.contains("since it is was not requested by the host") {
        return;
    }
    static SAID: AtomicU64 = AtomicU64::new(0);
    match kind {
        abi::LOG_ERROR | abi::LOG_WARN => {
            // A bound: Streamline repeats itself every frame when unhappy.
            let n = SAID.fetch_add(1, Relaxed);
            if n < 200 || (n.is_multiple_of(1000) && !crate::pacing::active()) {
                if kind == abi::LOG_ERROR {
                    tracing::error!(target: "streamline", "{text}");
                } else {
                    tracing::warn!(target: "streamline", "{text}");
                }
            }
        }
        _ => crate::pacing::unpaced!(debug, target: "streamline", "{text}"),
    }
}

fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

/// Plugin and NGX feature search folders passed to `slInit`: Streamline's own
/// folder always comes first (so Streamline loads its plugins from there),
/// followed by the DLSS model folder (`LARP_DLSS_PATH` / `<exe>\dlss`) when
/// distinct. Streamline's `sl.common` forwards all `paths_to_plugins` entries
/// to `NVSDK_NGX_FeatureCommonInfo::PathListInfo` on `slSetD3DDevice`, so
/// omitting the DLSS folder causes larp's subsequent NGX DLSS Super Resolution
/// init to fail with `0xBAD00004` (`FeatureNotFound`) unless `nvngx_dlss.dll`
/// is duplicated into `<exe>\streamline`.
fn plugin_search_paths(streamline_dir: &Path, dlss_dir: Option<&Path>) -> Vec<PathBuf> {
    let primary = std::path::absolute(streamline_dir).unwrap_or_else(|_| streamline_dir.to_path_buf());
    let mut dirs = vec![primary.clone()];
    if let Some(dlss) = dlss_dir {
        let secondary = std::path::absolute(dlss).unwrap_or_else(|_| dlss.to_path_buf());
        if !same_path(&primary, &secondary) {
            dirs.push(secondary);
        }
    }
    dirs
}

fn same_path(a: &Path, b: &Path) -> bool {
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_ascii_lowercase()
    };
    norm(a) == norm(b)
}

/// Verify the Authenticode signature of a Streamline runtime DLL.
pub(crate) fn verify_signature(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::Security::WinTrust::*;
    let file = wide(path);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: file.as_ptr(),
        hFile: std::ptr::null_mut(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL | WTD_REVOCATION_CHECK_NONE,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: filled structures that live through both calls.
    let code = unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closes the state the first call opened.
    unsafe { WinVerifyTrust(std::ptr::null_mut(), &mut action, (&raw mut data).cast()) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!(
            "{} is not validly signed ({:#x}; LARP_STREAMLINE_VERIFY=0 skips the check)",
            path.display(),
            code as u32
        ))
    }
}

fn load_library(path: &Path) -> std::io::Result<Library> {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let file = wide(path);
    // Its own folder and System32 only, never the current folder.
    // SAFETY: a NUL-terminated full path.
    let module =
        unsafe { LoadLibraryExW(file.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32) };
    if module.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Library(module))
}

fn load(path: &Path) -> Result<Sl, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;

    let library = load_library(path).map_err(|err| format!("{INTERPOSER} did not load ({err})"))?;
    let module = library.0;
    let find = |name: &CStr| {
        // SAFETY: a loaded module and a NUL-terminated name.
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
        _library: library,
    })
}

fn log_version(sl: &Sl, feature: u32, name: &str) {
    let mut version = abi::FeatureVersion {
        base: abi::BaseStructure::new(abi::FEATURE_VERSION, 1),
        version_sl: abi::Version::default(),
        version_ngx: abi::Version::default(),
    };
    // SAFETY: a structure to fill.
    let code = unsafe { (sl.get_feature_version)(feature, &mut version) };
    if code == 0 {
        tracing::info!(streamline = %version.version_sl, ngx = %version.version_ngx, "Streamline: {name} loaded");
    }
}

/// The host device is made: it is handed to Streamline, and the direct
/// queue is made through Streamline's device proxy. The native queue behind
/// that proxy is returned for the host's own submissions (the swap chain is
/// made on the proxy, [`swap_chain_factory`]); `None`: the host makes its
/// queue as before.
pub(crate) fn device_made(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    if !SUPPORTED.load(Acquire) {
        return None;
    }
    let sl = SL.get()?;
    // Streamline's maximum is cached during device registration: lift the Ada
    // gate before and right after `slSetD3DDevice` in case NGX loaded a cached
    // OTA `.bin` provider during registration (`crate::mfg`).
    let code = set_device_with_ada_unlock(
        crate::mfg::try_unlock_loaded_providers,
        // SAFETY: the native device.
        || unsafe { (sl.set_d3d_device)(device.as_raw()) },
    );
    if code != 0 {
        tracing::warn!("Streamline: slSetD3DDevice failed: {} ({code}); frame generation through it stays off", abi::result_name(code));
        return None;
    }
    let function = |feature: u32, name: &CStr| -> Option<*mut c_void> {
        let mut f = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name and an out pointer.
        let code = unsafe { (sl.get_feature_function)(feature, name.as_ptr(), &mut f) };
        if code != 0 || f.is_null() {
            tracing::warn!("Streamline: no {} ({}, {code})", name.to_string_lossy(), abi::result_name(code));
            return None;
        }
        Some(f)
    };
    macro_rules! f {
        ($feature:expr, $name:literal, $t:ty) => {
            // SAFETY: the function of that name has the header's signature.
            function($feature, $name).map(|f| unsafe { std::mem::transmute::<*mut c_void, $t>(f) })
        };
    }
    let functions = Functions {
        dlssg_set_options: f!(abi::FEATURE_DLSS_G, c"slDLSSGSetOptions", abi::SlDlssgSetOptions),
        dlssg_get_state: f!(abi::FEATURE_DLSS_G, c"slDLSSGGetState", abi::SlDlssgGetState),
        reflex_set_options: f!(abi::FEATURE_REFLEX, c"slReflexSetOptions", abi::SlReflexSetOptions),
        reflex_sleep: f!(abi::FEATURE_REFLEX, c"slReflexSleep", abi::SlReflexSleep),
        pcl_set_marker: f!(abi::FEATURE_PCL, c"slPCLSetMarker", abi::SlPclSetMarker),
    };
    log_version(sl, abi::FEATURE_DLSS_G, "DLSS Frame Generation");
    log_version(sl, abi::FEATURE_REFLEX, "Reflex");
    let reflex = functions.reflex_set_options.is_some() && functions.reflex_sleep.is_some() && functions.pcl_set_marker.is_some();
    let have = reflex && functions.dlssg_set_options.is_some() && functions.dlssg_get_state.is_some();
    let _ = FUNCTIONS.set(functions);
    REFLEX_READY.store(reflex, Release);
    let queue = if have { proxied_queue(sl, device) } else { None };
    FG_READY.store(queue.is_some(), Release);
    if queue.is_none() {
        tracing::warn!("Streamline: DLSS Frame Generation stays off: the device hand-over did not complete");
    }
    queue
}

fn proxied_queue(sl: &Sl, device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let mut raw = device.as_raw();
    // SAFETY: an owned reference of ours; on success `raw` is a new proxy
    // that holds its own reference to the device.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == device.as_raw() {
        tracing::warn!("Streamline: the device was not upgraded: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the proxy's one reference, now ours.
    let proxy_device = unsafe { ID3D12Device::from_raw(raw) };
    let desc = D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() };
    // SAFETY: plain queue creation through the proxy.
    let proxy_queue: ID3D12CommandQueue = match unsafe { proxy_device.CreateCommandQueue(&desc) } {
        Ok(q) => q,
        Err(e) => {
            tracing::warn!(error = %e, "Streamline: no queue from the device proxy");
            return None;
        }
    };
    let mut native = std::ptr::null_mut();
    // SAFETY: a proxy queue; the native one comes back with a reference.
    let code = unsafe { (sl.get_native_interface)(proxy_queue.as_raw(), &mut native) };
    if code != 0 || native.is_null() {
        tracing::warn!("Streamline: no native queue behind the proxy: {} ({code})", abi::result_name(code));
        return None;
    }
    // SAFETY: the reference slGetNativeInterface added.
    let native = unsafe { ID3D12CommandQueue::from_raw(native) };
    tracing::info!("Streamline: the direct queue was made through the device proxy (frame generation)");
    let _ = PROXIES.set(Proxies { _device: proxy_device, queue: proxy_queue });
    Some(native)
}

/// Streamline's proxy of `factory` and its proxy of the direct queue, for
/// the swap chain; `None` where frame generation through it is not ready.
pub(crate) fn swap_chain_factory(factory: &IDXGIFactory2) -> Option<(IDXGIFactory2, ID3D12CommandQueue)> {
    if !FG_READY.load(Acquire) {
        return None;
    }
    let sl = SL.get()?;
    let queue = PROXIES.get()?.queue.clone();
    let mut raw = factory.as_raw();
    // SAFETY: as for the device: a new proxy with its own reference.
    let code = unsafe { (sl.upgrade_interface)(&mut raw) };
    if code != 0 || raw.is_null() || raw == factory.as_raw() {
        tracing::warn!("Streamline: the DXGI factory was not upgraded: {} ({code})", abi::result_name(code));
        FG_READY.store(false, Release);
        crate::hudless::update_wanted();
        return None;
    }
    // SAFETY: the proxy's reference, now ours.
    Some((unsafe { IDXGIFactory2::from_raw(raw) }, queue))
}

pub(crate) fn swap_chain_made(proxied: bool, error: Option<&windows::core::Error>) {
    SWAP_CHAIN_PROXIED.store(proxied, Release);
    if proxied {
        let sl_bufs = buffers();
        let sl_explicit = std::env::var("LARP_SL_BUFFERS").ok().is_some_and(|v| !v.trim().is_empty());
        let swap_env = std::env::var("LARP_SWAPCHAIN_BUFFERS").ok().filter(|v| !v.trim().is_empty());
        tracing::info!(
            buffers = sl_bufs,
            "Streamline: our swap chain is Streamline's proxy; DLSS Frame Generation runs on its presents (controlled by LARP_SL_BUFFERS)"
        );
        if !sl_explicit && let Some(asked) = swap_env {
            tracing::info!(
                sl_buffers = sl_bufs,
                larp_swapchain_buffers = asked,
                "Streamline: proxy swap chain uses LARP_SL_BUFFERS (not LARP_SWAPCHAIN_BUFFERS); set LARP_SL_BUFFERS to change proxy buffer count"
            );
        }
    } else {
        FG_READY.store(false, Release);
        tracing::warn!(
            error = error.map(|e| e.to_string()).unwrap_or_default(),
            "Streamline: the swap chain could not be made through the proxy; made as before, frame generation off"
        );
    }
    crate::hudless::update_wanted();
}

fn frame_token(sl: &Sl, index: u32) -> Option<*mut abi::FrameToken> {
    let mut token = std::ptr::null_mut();
    // SAFETY: an out pointer and an index.
    let code = unsafe { (sl.get_new_frame_token)(&mut token, &index) };
    (code == 0 && !token.is_null()).then_some(token)
}

/// Frame numbers given to Streamline are 32-bit and never 0.
fn index(frame: u64) -> u32 {
    (frame as u32).max(1)
}

// Reflex through Streamline, for `crate::reflex` (same frame numbers, same
// marker kinds: SL's PCL markers are NVAPI's).

/// `slReflexSetOptions`: 0 off, 1 low latency, 2 with boost. The SL result.
pub(crate) fn reflex_set(mode: u32, interval_us: u32) -> i32 {
    #[cfg(test)]
    if let Some(set) = testing::REFLEX_SET.get() {
        return reflex_options(set, mode, interval_us);
    }
    let Some(set) = FUNCTIONS.get().and_then(|f| f.reflex_set_options) else { return -1 };
    reflex_options(set, mode, interval_us)
}

#[cfg(test)]
pub(crate) mod testing {
    pub(crate) type SleepParts = (super::abi::SlReflexSleep, fn(u64) -> Option<*mut super::abi::FrameToken>);

    thread_local! {
        pub(crate) static REFLEX_SET: std::cell::Cell<Option<super::abi::SlReflexSetOptions>> = const { std::cell::Cell::new(None) };
        pub(crate) static REFLEX_SLEEP: std::cell::Cell<Option<SleepParts>> = const { std::cell::Cell::new(None) };
    }
}

pub(crate) fn reflex_options(set: abi::SlReflexSetOptions, mode: u32, interval_us: u32) -> i32 {
    let options = abi::ReflexOptions {
        base: abi::BaseStructure::new(abi::REFLEX_OPTIONS, 1),
        mode,
        frame_limit_us: interval_us,
        use_markers_to_optimize: false,
        virtual_key: 0,
        id_thread: 0,
    };
    // SAFETY: filled options.
    unsafe { set(&options) }
}

/// `slReflexSleep` for frame `frame`.
pub(crate) fn reflex_sleep(frame: u64) -> Option<i32> {
    let (Some(sleep), Some(token)) = sleep_and_token(frame) else { return Some(-1) };
    if crate::reflex::sleep_yields_to_floor() {
        return None;
    }
    // SAFETY: a live frame token.
    Some(unsafe { sleep(token) })
}

fn sleep_and_token(frame: u64) -> (Option<abi::SlReflexSleep>, Option<*mut abi::FrameToken>) {
    #[cfg(test)]
    if let Some((sleep, token)) = testing::REFLEX_SLEEP.get() {
        return (Some(sleep), token(frame));
    }
    let (Some(sl), Some(sleep)) = (SL.get(), FUNCTIONS.get().and_then(|f| f.reflex_sleep)) else { return (None, None) };
    (Some(sleep), frame_token(sl, index(frame)))
}

/// `slPCLSetMarker` of `kind` (NVAPI's numbering) for frame `frame`.
pub(crate) fn pcl_marker(frame: u64, kind: u32) -> i32 {
    let (Some(sl), Some(marker)) = (SL.get(), FUNCTIONS.get().and_then(|f| f.pcl_set_marker)) else { return -1 };
    let Some(token) = frame_token(sl, index(frame)) else { return -1 };
    // SAFETY: a live frame token.
    unsafe { marker(kind, token) }
}

// Frame generation at the present.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FrameSizes {
    render: [u32; 2],
    vectors: [u32; 2],
    output: [u32; 2],
    picture: abi::Extent,
}

#[derive(Default)]
struct State {
    /// Frame generation on, and the frames generated to each it was asked.
    on: bool,
    generated: u32,
    /// The most the card generates natively, as DLSS-G reported (0 not asked yet).
    native_most: u32,
    dynamic_supported: bool,
    dynamic_target: Option<u32>,
    cap: crate::dlssfg::DisplayCap,
    /// The most the card generates, within DLSS-G and MFG unlocker limits (0 not asked yet).
    most: u32,
    /// True after `slDLSSGSetOptions` stepped down from a rejected higher count.
    stepped_down: bool,
    /// The input copies tagged last: kept until a later present.
    kept: VecDeque<Option<Box<dyn std::any::Any + Send>>>,
    hudless_kept: VecDeque<Option<std::sync::Arc<ID3D12Resource>>>,
    /// Dimensions and picture extent of the last usable present.
    previous_sizes: Option<FrameSizes>,
    /// Consecutive untagged frames while FG was desired (`wanted != 0`).
    untagged_streak: u32,
    /// Forces `sl::Constants::reset = TRUE` on the next valid tagged frame (set after any
    /// untagged / grace-held frame so Streamline never interpolates across a cut or menu).
    force_reset: bool,
    recent: crate::pacing::transitions::Recent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TagDropDecision {
    /// Clear stale depth/mvec tags on this frame with null `slSetTagForFrame`.
    clear_null_tags: bool,
    /// Target `on` state passed to `switch()`.
    target_on: bool,
    /// True when transient tag-drop grace kept `DLSSG_ON` without toggling off.
    held_by_grace: bool,
    /// Next consecutive untagged streak value.
    next_streak: u32,
    /// Whether the next valid tagged frame must send `constants.reset = TRUE`.
    arm_reset: bool,
}

/// Pure state transition for `before_present`:
/// - `wanted == 0` or missing Reflex frame/token ALWAYS switches FG off immediately.
/// - `!tagged && currently_on` ALWAYS clears invalid tags (`clear_null_tags = true`, 0 stale tag leak).
/// - When `untagged_streak + 1 <= grace_frames`, holds `DLSSG_ON` across the transient
///   1..=grace frame drop (caller also cleared `previous_sizes` so the next valid frame sends
///   `constants.reset = TRUE`). Once `next_streak > grace_frames`, switches `DLSSG_OFF`.
const fn decide_before_present(
    currently_on: bool,
    wanted: u32,
    has_frame_and_token: bool,
    tagged: bool,
    untagged_streak: u32,
    grace_frames: u32,
) -> TagDropDecision {
    if wanted == 0 || !has_frame_and_token {
        return TagDropDecision {
            clear_null_tags: false,
            target_on: false,
            held_by_grace: false,
            next_streak: 0,
            arm_reset: true,
        };
    }
    if tagged {
        return TagDropDecision {
            clear_null_tags: false,
            target_on: true,
            held_by_grace: false,
            next_streak: 0,
            arm_reset: false,
        };
    }
    let next_streak = untagged_streak.saturating_add(1);
    let clear_null_tags = currently_on;
    let held_by_grace = currently_on && next_streak <= grace_frames;
    TagDropDecision {
        clear_null_tags,
        target_on: held_by_grace,
        held_by_grace,
        next_streak,
        arm_reset: true,
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static FG_PER: AtomicU32 = AtomicU32::new(1);
static FG_STATUS: AtomicU32 = AtomicU32::new(0);
static LAST_FLIGHT_FG_STATE: AtomicU32 = AtomicU32::new(0);
static TAGGED: AtomicU64 = AtomicU64::new(0);
static UNTAGGED: AtomicU64 = AtomicU64::new(0);
static SHOWN: AtomicU64 = AtomicU64::new(0);
static PRESENTS: AtomicU64 = AtomicU64::new(0);
static SWITCHES_ON: AtomicU64 = AtomicU64::new(0);
static SWITCHES_OFF: AtomicU64 = AtomicU64::new(0);
static TAG_DROPS: AtomicU64 = AtomicU64::new(0);
static GRACE_HELD: AtomicU64 = AtomicU64::new(0);
static SET_OPTIONS_MAX_US: AtomicU64 = AtomicU64::new(0);

/// Packed FG state for the flight recorder (`0` when Streamline is not active).
pub(crate) fn flight_fg_state() -> u32 {
    if !live() {
        return 0;
    }
    LAST_FLIGHT_FG_STATE.load(Relaxed)
}

/// Streamline transition & timing telemetry for `driving_line`:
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

/// Before the present of frame `frame` (its Reflex number) of a picture of
/// `size` (the back buffer's): the frame's constants and tags, and frame
/// generation switched as the layer's setting asks. Call only on a swap
/// chain that is Streamline's ([`live`]).
fn picture_in(bars: Option<D3D12_VIEWPORT>, size: [u32; 2]) -> abi::Extent {
    bars.map_or(abi::Extent::sized(size), |v| picture_extent(&v))
}

fn picture_extent(v: &D3D12_VIEWPORT) -> abi::Extent {
    let edge = |x: f32| (x - 0.5).ceil().max(0.0) as u32;
    let (left, top) = (edge(v.TopLeftX), edge(v.TopLeftY));
    abi::Extent {
        top,
        left,
        width: edge(v.TopLeftX + v.Width).saturating_sub(left),
        height: edge(v.TopLeftY + v.Height).saturating_sub(top),
    }
}

#[inline(never)]
pub(crate) fn before_present(frame: u64, size: [u32; 2], shown: &ID3D12Resource, swap_chain: &IDXGISwapChain3) {
    if !live() {
        return;
    }
    let (Some(sl), Some(functions)) = (SL.get(), FUNCTIONS.get()) else { return };
    PRESENTS.fetch_add(1, Relaxed);
    let asked = crate::dlssfg::asked_count();
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if asked == 0 && state.is_none() {
        return;
    }
    let state = state.get_or_insert_with(State::default);
    let asked_now = state.cap.limit(swap_chain, asked);
    let wanted = gate(state, asked_now);
    let hudless = crate::hudless::presented(shown).filter(|color| {
        // SAFETY: the captured texture remains live through this tag.
        let desc = unsafe { color.GetDesc() };
        [desc.Width as u32, desc.Height] == size
    });
    let inputs = crate::dlssfg::for_streamline(asked_now != 0 && frame != 0);
    let previous_sizes = state.previous_sizes.take();
    if frame == 0 {
        // Reflex is not active: no frame number, no markers, no generation.
        if asked_now != 0 {
            once!(warn, "Streamline: a present without a Reflex frame number (Reflex refused?): frame generation needs Reflex");
        }
        state.untagged_streak = 0;
        pend(state, asked_now, false);
        switch(functions, state, false, wanted, size);
        LAST_FLIGHT_FG_STATE.store(larp_core::flight::encode_fg_state(1, state.on, state.generated as u8, false, 0), Relaxed);
        return;
    }
    let Some(token) = frame_token(sl, index(frame)) else {
        once!(warn, frame, "Streamline: no frame token");
        state.untagged_streak = 0;
        pend(state, asked_now, false);
        switch(functions, state, false, wanted, size);
        LAST_FLIGHT_FG_STATE.store(larp_core::flight::encode_fg_state(1, state.on, state.generated as u8, false, 0), Relaxed);
        return;
    };
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let sizes = inputs.as_ref().map(|f| FrameSizes {
        render: f.render,
        vectors: f.vectors_size,
        output: size,
        picture: picture_in(crate::planes::aspect_viewport(size), size),
    });
    let reset_needed = state.force_reset || previous_sizes != sizes;
    let tagged = inputs.as_ref().zip(sizes).is_some_and(|(f, sizes)| {
        let constants = f.constants(reset_needed);
        // SAFETY: constants for this frame and viewport.
        let code = unsafe { (sl.set_constants)(&constants, token, &viewport) };
        if code != 0 {
            once!(warn, "Streamline: slSetConstants: {} ({code})", abi::result_name(code));
            return false;
        }
        let mut depth = abi::Resource::texture(f.depth.as_raw(), INPUT_STATE);
        let mut vectors = abi::Resource::texture(f.vectors.as_raw(), INPUT_STATE);
        let picture = sizes.picture;
        let mut hudless_resource = hudless.as_ref().map(|color| abi::Resource::texture(color.as_raw(), 0x400));
        let hudless_tag = abi::ResourceTag::new(
            hudless_resource.as_mut().map_or(std::ptr::null_mut(), std::ptr::from_mut),
            abi::BUFFER_HUDLESS_COLOR,
            abi::VALID_UNTIL_PRESENT,
            picture,
        );
        let tags = [
            abi::ResourceTag::new(&mut depth, abi::BUFFER_DEPTH, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(f.render)),
            abi::ResourceTag::new(&mut vectors, abi::BUFFER_MOTION_VECTORS, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(f.vectors_size)),
            hudless_tag,
            abi::ResourceTag::new(std::ptr::null_mut(), abi::BUFFER_BACKBUFFER, abi::VALID_UNTIL_PRESENT, picture),
        ];
        // SAFETY: tags of live textures of ours in their state of rest;
        // the lists that wrote them were submitted before this present.
        let code = unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
        if code != 0 {
            once!(warn, "Streamline: slSetTagForFrame: {} ({code})", abi::result_name(code));
            return false;
        }
        once!(
            info,
            render = ?f.render,
            motion_vectors = ?f.vectors_size,
            back_buffer = ?size,
            camera = f.camera,
            near = constants.camera_near,
            far = constants.camera_far,
            fov = constants.camera_fov,
            depth_inverted = constants.depth_inverted,
            jitter = ?constants.jitter_offset,
            mvec_scale = ?constants.mvec_scale,
            picture = ?picture,
            "Streamline: the first frame with depth and motion vectors tagged"
        );
        true
    });
    let decision = decide_before_present(state.on, wanted, true, tagged, state.untagged_streak, tag_drop_grace());
    if decision.clear_null_tags {
        TAG_DROPS.fetch_add(1, Relaxed);
    }
    if !tagged && state.on {
        // A menu, load or rejected input invalidates the previous tags (`0` stale tag leak).
        let tags = [abi::BUFFER_DEPTH, abi::BUFFER_MOTION_VECTORS, abi::BUFFER_HUDLESS_COLOR, abi::BUFFER_BACKBUFFER]
            .map(|kind| abi::ResourceTag::new(std::ptr::null_mut(), kind, abi::VALID_UNTIL_PRESENT, abi::Extent::sized(size)));
        // SAFETY: null tags.
        unsafe { (sl.set_tag_for_frame)(token, &viewport, tags.as_ptr(), tags.len() as u32, std::ptr::null_mut()) };
    }
    if decision.held_by_grace {
        GRACE_HELD.fetch_add(1, Relaxed);
    }
    if tagged {
        state.force_reset = false;
    } else {
        state.previous_sizes = None;
        state.force_reset = true;
    }
    state.untagged_streak = decision.next_streak;
    if tagged { &TAGGED } else { &UNTAGGED }.fetch_add(1, Relaxed);
    if tagged || state.on {
        state.kept.push_back(inputs.map(|f| f.keep));
        state.hudless_kept.push_back(hudless);
        if state.kept.len() == 3 {
            state.kept.pop_front();
            state.hudless_kept.pop_front();
        }
    }
    pend(state, asked_now, tagged || decision.held_by_grace);
    switch(functions, state, decision.target_on, wanted, size);
    if tagged && state.on {
        state.previous_sizes = sizes;
    }
    LAST_FLIGHT_FG_STATE.store(
        larp_core::flight::encode_fg_state(
            1,
            state.on,
            state.generated as u8,
            tagged,
            state.untagged_streak.min(255) as u8,
        ),
        Relaxed,
    );
}

/// Both `slDLSSGSetOptions` and `slDLSSGGetState` still succeed and populate
/// state when returning `eWarnOutOfVRAM` (39) on tight-VRAM cards (e.g. 8 GB
/// GPUs past ~7 GB used).
#[inline]
const fn dlssg_result_ok(code: i32) -> bool {
    code == abi::RESULT_OK || code == abi::RESULT_WARN_OUT_OF_VRAM
}

fn realizable(state: &State, asked: u32) -> u32 {
    if state.most == 0 { asked } else { asked.min(state.most) }
}

fn gate(state: &State, asked: u32) -> u32 {
    crate::pacing::gate_upshift(if state.on { state.generated } else { 0 }, realizable(state, asked))
}

fn pend(state: &State, asked: u32, valid: bool) {
    crate::pacing::note_requested(if valid { realizable(state, asked) } else { 0 });
}

fn switch(functions: &Functions, state: &mut State, on: bool, wanted: u32, size: [u32; 2]) {
    let target = state.cap.dynamic_target();
    switch_to(functions, state, on, wanted, size, target);
}

fn switch_to(functions: &Functions, state: &mut State, on: bool, wanted: u32, size: [u32; 2], target: Option<u32>) {
    switch_options(functions, state, on, wanted, size, target);
    crate::pacing::note_accepted(if state.on { state.generated } else { 0 }, state.on && state.dynamic_target.is_some());
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Attempt {
    on: bool,
    generated: u32,
    code: i32,
    set_options_us: u64,
    dynamic_rejected: Option<(u32, i32)>,
    steps: [Option<(u32, i32)>; 2],
}

impl Attempt {
    fn landed(&self) -> bool {
        dlssg_result_ok(self.code) || self.steps.iter().flatten().any(|&(_, code)| dlssg_result_ok(code))
    }

    fn last_code(&self) -> i32 {
        self.steps.iter().flatten().last().map_or(self.code, |&(_, code)| code)
    }
}

fn switch_options(functions: &Functions, state: &mut State, on: bool, wanted: u32, size: [u32; 2], asked_target: Option<u32>) {
    let (was_on, prior) = (state.on, if state.on { state.generated } else { 0 });
    let Some(attempt) = set_switch(functions, state, on, wanted, size, asked_target) else { return };
    report_switch(state, was_on, prior, &attempt);
}

fn report_switch(state: &mut State, was_on: bool, prior: u32, a: &Attempt) {
    if !crate::pacing::active() {
        say_switch(a);
        return;
    }
    use crate::pacing::transitions::{Cause, RING, Record};
    let narrow = |n: u32| u8::try_from(n).unwrap_or(u8::MAX);
    let frame = crate::reflex::presenting();
    let presents = PRESENTS.load(Relaxed);
    let streak = narrow(state.untagged_streak);
    let record = |cause: Cause, ok: bool, code: i32| Record {
        cause,
        ok,
        prior: narrow(prior),
        attempted: narrow(a.generated),
        accepted: narrow(if state.on { state.generated } else { 0 }),
        prior_streak: streak,
        new_streak: streak,
        grace: narrow(tag_drop_grace()),
        frame,
        code,
        status: 0,
    };
    let cause = match (a.on, was_on) {
        (true, true) => Cause::Multiplier,
        (true, false) => Cause::Enabled,
        (false, _) if state.untagged_streak != 0 => Cause::TagGap,
        (false, _) => Cause::Toggle,
    };
    let mut records = [None, None];
    if let Some((_, code)) = a.dynamic_rejected {
        records[0] = Some(record(Cause::ApiRejected, false, code));
    }
    records[1] = Some(record(cause, a.landed(), a.last_code()));
    let mut recent = state.recent;
    for r in records.iter().flatten() {
        RING.push(r, &mut recent, presents);
    }
    state.recent = recent;
}

fn say_switch(a: &Attempt) {
    if let Some((fps, code)) = a.dynamic_rejected {
        tracing::warn!(fps, code, "Streamline: dynamic frame generation rejected; using a fixed multiplier");
    }
    tracing::info!(
        on = a.on,
        times = if a.on { a.generated + 1 } else { 1 },
        set_options_us = a.set_options_us,
        code = a.code,
        result = abi::result_name(a.code),
        "Streamline: DLSS Frame Generation switched"
    );
    for &(fallback, code) in a.steps.iter().flatten() {
        tracing::warn!(
            requested_times = a.generated + 1,
            fallback_times = fallback + 1,
            code,
            result = abi::result_name(code),
            "Streamline: slDLSSGSetOptions stepped down generated frames"
        );
    }
}

fn set_switch(functions: &Functions, state: &mut State, on: bool, wanted: u32, size: [u32; 2], asked_target: Option<u32>) -> Option<Attempt> {
    let set_options = functions.dlssg_set_options?;
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    let on = on && wanted != 0;
    if on && state.native_most == 0 {
        crate::mfg::try_unlock_loaded_providers();
        let mut options = abi::DlssgOptions::new(abi::DLSSG_ON);
        options.num_back_buffers = buffers();
        options.color_width = size[0];
        options.color_height = size[1];
        let mut s = abi::DlssgState::default();
        // SAFETY: a structure to fill, options informing the estimate.
        let code = functions.dlssg_get_state.map_or(-1, |get| unsafe { get(&viewport, &mut s, &options) });
        crate::mfg::try_unlock_loaded_providers();
        let ok = dlssg_result_ok(code);
        let native_most = if ok { s.num_frames_to_generate_max.clamp(1, 5) } else { 1 };
        if ok {
            VSYNC_SUPPORTED.store(s.is_vsync_support_available == abi::TRUE, Relaxed);
            state.dynamic_supported = s.is_dynamic_mfg_supported == abi::TRUE;
        }
        state.native_most = native_most;
        state.most = crate::mfg::effective_max_generated(native_most).clamp(1, 5);
        tracing::info!(most = state.most, native_most, vsync_supported = s.is_vsync_support_available == abi::TRUE, code, "Streamline: DLSS Frame Generation: most frames generated to each on this card");
    } else if on && state.native_most != 0 && !state.stepped_down {
        let refreshed = crate::mfg::effective_max_generated(state.native_most).clamp(1, 5);
        if refreshed != state.most {
            state.most = refreshed;
        }
    }
    let generated = if on { wanted.min(state.most.max(1)) } else { 0 };
    let target = if on && state.dynamic_supported { asked_target } else { None };
    if on == state.on && generated == state.generated && target == state.dynamic_target {
        return None;
    }
    if on {
        crate::mfg::try_unlock_loaded_providers();
    }
    let try_set = |enable: bool, gen_count: u32, target: Option<u32>| -> i32 {
        let mode = match (enable, target) {
            (false, _) => abi::DLSSG_OFF,
            (true, None) => abi::DLSSG_ON,
            (true, Some(_)) => abi::DLSSG_DYNAMIC,
        };
        let mut options = abi::DlssgOptions::new(mode);
        options.dynamic_target_frame_rate = target.unwrap_or_default() as f32;
        options.num_frames_to_generate = gen_count.max(1);
        options.flags = abi::DLSSG_RETAIN_RESOURCES_WHEN_OFF;
        options.num_back_buffers = buffers();
        options.color_width = size[0];
        options.color_height = size[1];
        options.on_error_callback = Some(present_error);
        // SAFETY: filled options for viewport 0, on the presenting thread.
        unsafe { set_options(&viewport, &options) }
    };
    let was_on = state.on;
    let began = std::time::Instant::now();
    let mut attempt = Attempt { on, generated, ..Attempt::default() };
    let mut code = try_set(on, generated, target);
    if let Some(fps) = target && !dlssg_result_ok(code) {
        attempt.dynamic_rejected = Some((fps, code));
        state.dynamic_supported = false;
        code = try_set(on, generated, None);
    }
    let target = if state.dynamic_supported { target } else { None };
    attempt.set_options_us = began.elapsed().as_micros() as u64;
    attempt.code = code;
    SET_OPTIONS_MAX_US.fetch_max(attempt.set_options_us, Relaxed);
    if dlssg_result_ok(code) {
        if on && !was_on {
            SWITCHES_ON.fetch_add(1, Relaxed);
        } else if !on && was_on {
            SWITCHES_OFF.fetch_add(1, Relaxed);
        }
        if on && !was_on {
            crate::mfg::try_unlock_loaded_providers();
        }
        state.on = on;
        FG_ON.store(on, Relaxed);
        state.generated = generated;
        state.dynamic_target = target;
        if on && !crate::mfg::gate_patched() {
            crate::mfg::try_unlock_loaded_providers();
            let unlocked = crate::mfg::effective_max_generated(state.native_most.max(1)).clamp(1, 5);
            raise_most(state, unlocked);
        }
        if !on {
            FG_PER.store(1, Relaxed);
        }
        return Some(attempt);
    }
    if on && generated > 1 {
        let native = state.native_most.clamp(1, 5);
        let first = (generated > native).then_some(native);
        let fallbacks = [first, (first.unwrap_or(generated) > 1).then_some(1)];
        for (slot, fallback) in fallbacks.into_iter().enumerate() {
            let Some(fallback) = fallback else { continue };
            let code = try_set(true, fallback, target);
            attempt.steps[slot] = Some((fallback, code));
            if dlssg_result_ok(code) {
                state.on = true;
                FG_ON.store(true, Relaxed);
                state.generated = fallback;
                state.dynamic_target = target;
                state.most = state.most.min(fallback);
                state.stepped_down = true;
                return Some(attempt);
            }
        }
    }
    Some(attempt)
}

unsafe extern "C" fn present_error(error: *const i32) {
    // SAFETY: the error for the call.
    let code = unsafe { error.as_ref() }.copied().unwrap_or(0);
    once!(warn, hresult = format_args!("{:#x}", code as u32), "Streamline: DLSS Frame Generation: a present failed");
}

/// After the present: what DLSS-G says it showed.
pub(crate) fn after_present() {
    if !live() {
        return;
    }
    let Some(get_state) = FUNCTIONS.get().and_then(|f| f.dlssg_get_state) else { return };
    let on = STATE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|s| s.on);
    if !on {
        return;
    }
    let mut state = abi::DlssgState::default();
    let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
    // SAFETY: a structure to fill, no options.
    let code = unsafe { get_state(&viewport, &mut state, std::ptr::null()) };
    if !dlssg_result_ok(code) {
        return;
    }
    if code == abi::RESULT_WARN_OUT_OF_VRAM {
        once!(
            info,
            status = format_args!("{:#x}", state.status),
            presented = state.num_frames_actually_presented,
            "Streamline: slDLSSGGetState returned eWarnOutOfVRAM (39); keeping DLSS-G active with reported state"
        );
    }
    if state.num_frames_actually_presented > 1 {
        once!(
            info,
            buffers = buffers(),
            sync_interval = crate::host::present_sync_and_flags(true).0,
            present_flags = crate::host::present_sync_and_flags(true).1.0,
            presented = state.num_frames_actually_presented,
            status = state.status,
            "Streamline: DLSS-G reported multiple presents since the last query"
        );
    }
    FG_PER.store(state.num_frames_actually_presented.max(1), Relaxed);
    SHOWN.fetch_add(u64::from(state.num_frames_actually_presented), Relaxed);
    // `LARP_OVERLAY_OURS=1`: its panel's shown rate (F9) counts the frames Streamline added to the
    // present.
    if crate::overlay::ours::on() {
        crate::overlay::ours::presented_more(u64::from(state.num_frames_actually_presented.saturating_sub(1)));
    }
    note_status(state.status);
}

fn note_status(status: u32) {
    let before = FG_STATUS.swap(status, Relaxed);
    if status != before {
        crate::pacing::unpaced!(
            warn,
            status = format_args!("{:#x}", status),
            "Streamline: DLSS Frame Generation status changed (0 ok, 1 output too small, 2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 back buffer index not asked)"
        );
    }
}

fn raise_most(state: &mut State, unlocked: u32) {
    if unlocked > state.most {
        state.most = unlocked;
        crate::pacing::unpaced!(info, most = state.most, "Streamline: DLSS Frame Generation: Ada MFG gate unlocked after provider load");
    }
}

/// Before the swap chain's buffers are made again: frame generation off
/// (asked on again at the next present).
pub(crate) fn resizing() {
    if !live() {
        return;
    }
    let Some(set_options) = FUNCTIONS.get().and_then(|f| f.dlssg_set_options) else { return };
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = state.as_mut() {
        s.kept.clear();
        s.hudless_kept.clear();
    }
    if let Some(s) = state.as_mut().filter(|s| s.on) {
        resize_off(s, || {
            let options = abi::DlssgOptions::new(abi::DLSSG_OFF);
            let viewport = abi::ViewportHandle::new(VIEWPORT_FG);
            // SAFETY: filled options.
            unsafe { set_options(&viewport, &options) }
        });
    }
}

fn resize_off(s: &mut State, set_off: impl FnOnce() -> i32) -> bool {
    s.previous_sizes = None;
    s.force_reset = true;
    let code = set_off();
    if !dlssg_result_ok(code) {
        crate::pacing::unpaced!(
            warn,
            code,
            result = abi::result_name(code),
            generated = s.generated,
            "Streamline: DLSS Frame Generation refused to switch off before the resize; its frames stay counted"
        );
        return false;
    }
    s.on = false;
    FG_ON.store(false, Relaxed);
    s.generated = 0;
    s.untagged_streak = 0;
    SWITCHES_OFF.fetch_add(1, Relaxed);
    FG_PER.store(1, Relaxed);
    LAST_FLIGHT_FG_STATE.store(larp_core::flight::encode_fg_state(1, false, 0, false, 0), Relaxed);
    crate::pacing::note_off();
    crate::reflex::provider_reset();
    true
}

static FG_ON: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_on() -> bool {
    FG_ON.load(Relaxed)
}

/// Frames shown for each of the title's, as DLSS-G last said (1: none
/// generated).
pub fn shown_per_frame() -> u32 {
    if live() { FG_PER.load(Relaxed) } else { 1 }
}

/// For the layer's menu: what Streamline does, or why it does not.
pub(crate) fn status() -> Option<String> {
    if !backend_streamline() {
        return None;
    }
    if let Some(why) = WHY_NOT.get() {
        return Some(format!("Streamline: {why}."));
    }
    if !live() {
        return Some("Streamline: not in (see the log).".to_owned());
    }
    let state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let mut said = match state.as_ref() {
        Some(s) if s.on => format!("DLSS-G through Streamline: {}x (shown {}x).", s.generated + 1, FG_PER.load(Relaxed)),
        _ => "DLSS-G through Streamline: off (on at the next frame with the upscaler's inputs).".to_owned(),
    };
    drop(state);
    if let Some(note) = crate::mfg::status_note() {
        said.push(' ');
        said.push_str(&note);
    }
    Some(said)
}

/// A line for the frame-rate report.
#[allow(dead_code)]
pub(crate) fn line(frames: f64) {
    if !live() {
        return;
    }
    let presents = PRESENTS.swap(0, Relaxed);
    if presents == 0 {
        return;
    }
    tracing::debug!(
        "  Streamline frame generation: {presents} presents ({:.2} per title frame), {} tagged, {} without inputs, {} frames shown by DLSS-G, status {:#x}",
        presents as f64 / frames.max(1.0),
        TAGGED.swap(0, Relaxed),
        UNTAGGED.swap(0, Relaxed),
        SHOWN.swap(0, Relaxed),
        FG_STATUS.load(Relaxed),
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn picture_change_at_the_same_backbuffer_size_requires_a_reset() {
        let output = [2560, 1440];
        let previous = FrameSizes {
            render: [1280, 720],
            vectors: [1280, 720],
            output,
            picture: abi::Extent::sized(output),
        };
        let letterboxed = FrameSizes {
            picture: abi::Extent { top: 72, left: 0, width: 2560, height: 1296 },
            ..previous
        };
        assert_ne!(Some(previous), Some(letterboxed));
    }

    #[test]
    fn a_barred_picture_is_its_part_of_the_back_buffer() {
        let w = 2560.0 * (2560.0 / 1440.0) / (3440.0 / 1440.0);
        let pillarbox = D3D12_VIEWPORT { TopLeftX: (2560.0 - w) / 2.0, TopLeftY: 0.0, Width: w, Height: 1440.0, MinDepth: 0.0, MaxDepth: 1.0 };
        let e = picture_extent(&pillarbox);
        assert_eq!((e.top, e.height), (0, 1440));
        assert!(e.width == 1905 || e.width == 1906, "{e:?}");
        assert!(e.left.abs_diff(2560 - e.left - e.width) <= 1, "{e:?}");

        let letterbox = D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 72.0, Width: 2560.0, Height: 1296.0, MinDepth: 0.0, MaxDepth: 1.0 };
        assert_eq!(picture_extent(&letterbox), abi::Extent { top: 72, left: 0, width: 2560, height: 1296 });

        assert_eq!(picture_in(None, [2560, 1440]), abi::Extent::sized([2560, 1440]));
        assert_eq!(picture_in(Some(letterbox), [2560, 1440]), picture_extent(&letterbox));

        let whole = D3D12_VIEWPORT { TopLeftX: 0.0, TopLeftY: 0.0, Width: 2560.0, Height: 1440.0, MinDepth: 0.0, MaxDepth: 1.0 };
        assert_eq!(picture_extent(&whole), abi::Extent::sized([2560, 1440]));
    }

    #[test]
    fn plugin_search_paths_includes_distinct_dlss_folder_second() {
        let sl = Path::new(r"C:\Larp\bin\streamline");
        let dlss = Path::new(r"C:\Larp\bin\dlss");
        let paths = plugin_search_paths(sl, Some(dlss));
        assert_eq!(paths.len(), 2);
        assert!(same_path(&paths[0], sl));
        assert!(same_path(&paths[1], dlss));
    }

    #[test]
    fn plugin_search_paths_deduplicates_same_folder_and_omits_none() {
        let sl = Path::new(r"C:\Larp\bin\streamline");
        let sl_variant = Path::new(r"c:/larp/bin/streamline/");
        assert_eq!(plugin_search_paths(sl, Some(sl_variant)).len(), 1);
        assert_eq!(plugin_search_paths(sl, None).len(), 1);
    }

    #[test]
    fn sl_buffers_and_tag_drop_grace_parse_safely_with_conservative_defaults() {
        assert_eq!(parse_sl_buffers(None), 2);
        assert_eq!(parse_sl_buffers(Some("")), 2);
        assert_eq!(parse_sl_buffers(Some("1")), 2);
        assert_eq!(parse_sl_buffers(Some("3")), 3);
        assert_eq!(parse_sl_buffers(Some("8")), 8);
        assert_eq!(parse_sl_buffers(Some("9")), 2);

        assert_eq!(parse_tag_drop_grace(None), 2);
        assert_eq!(parse_tag_drop_grace(Some("0")), 0);
        assert_eq!(parse_tag_drop_grace(Some("2")), 2);
        assert_eq!(parse_tag_drop_grace(Some("99")), 8);
    }

    #[test]
    fn tag_drop_state_machine_clears_null_tags_honors_grace_and_has_zero_impact_when_fg_off() {
        // When FG is OFF (`wanted == 0`), always off immediately regardless of grace.
        let off = decide_before_present(true, 0, true, false, 0, 4);
        assert!(!off.target_on);
        assert!(!off.held_by_grace);
        assert_eq!(off.next_streak, 0);
        // When Streamline is not live, `flight_fg_state()` reports 0 (no impact when FG is off).
        assert_eq!(flight_fg_state(), 0);

        // Missing Reflex frame/token always forces FG off immediately even with grace > 0.
        let no_token = decide_before_present(true, 1, false, false, 0, 4);
        assert!(!no_token.target_on);
        assert!(!no_token.held_by_grace);

        // Legacy grace == 0: 1 untagged frame clears null tags and switches FG off immediately.
        let legacy = decide_before_present(true, 1, true, false, 0, 0);
        assert!(legacy.clear_null_tags, "stale tags must always be cleared");
        assert!(!legacy.target_on);
        assert!(!legacy.held_by_grace);
        assert_eq!(legacy.next_streak, 1);

        // With grace == 2: frames 1 and 2 clear null tags AND hold DLSSG_ON; frame 3 switches OFF.
        let d1 = decide_before_present(true, 1, true, false, 0, 2);
        assert!(d1.clear_null_tags);
        assert!(d1.target_on);
        assert!(d1.held_by_grace);
        assert_eq!(d1.next_streak, 1);

        let d2 = decide_before_present(true, 1, true, false, d1.next_streak, 2);
        assert!(d2.clear_null_tags);
        assert!(d2.target_on);
        assert!(d2.held_by_grace);
        assert_eq!(d2.next_streak, 2);

        let d3 = decide_before_present(true, 1, true, false, d2.next_streak, 2);
        assert!(d3.clear_null_tags);
        assert!(!d3.target_on, "sustained menu/load past grace must switch FG off");
        assert!(!d3.held_by_grace);
        assert_eq!(d3.next_streak, 3);

        assert!(d1.arm_reset && d2.arm_reset, "grace-held frames must arm history reset for the returning valid frame");
        // Returning valid tag resets streak to 0, enables FG, and clears arm_reset after consuming reset.
        let back = decide_before_present(true, 1, true, true, d2.next_streak, 2);
        assert!(!back.clear_null_tags);
        assert!(back.target_on);
        assert_eq!(back.next_streak, 0);
        assert!(!back.arm_reset);

        // Never turns FG on from an off state when untagged.
        let stay_off = decide_before_present(false, 1, true, false, 0, 2);
        assert!(!stay_off.clear_null_tags);
        assert!(!stay_off.target_on);
    }

    #[test]
    fn streamline_vendor_gate_blocks_amd_only_and_allows_nvidia_and_hybrid() {
        assert!(!has_nvidia_vendor(&[0x1002]));
        assert!(!has_nvidia_vendor(&[0x1002, 0x1002])); // Ryzen iGPU + RX 7900 XT
        assert!(!has_nvidia_vendor(&[0x8086]));
        assert!(!has_nvidia_vendor(&[]));
        assert!(has_nvidia_vendor(&[0x10de]));
        assert!(has_nvidia_vendor(&[0x1002, 0x10de])); // hybrid AMD iGPU + NVIDIA dGPU
    }

    #[test]
    fn ada_provider_discovery_includes_local_dll_and_ngx_ota_bins() {
        let base = std::env::temp_dir().join(format!("larp_slfg_ada_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let sl_dir = base.join("streamline");
        let ota_dir = base.join("ProgramData").join("NVIDIA").join("NGX").join("models").join("dlssg");
        let nested_dir = ota_dir.join("versions").join("310_9").join("files");
        std::fs::create_dir_all(&sl_dir).unwrap();
        std::fs::create_dir_all(&nested_dir).unwrap();

        let local_dll = sl_dir.join("nvngx_dlssg.dll");
        let top_bin = ota_dir.join("160_E658700.bin");
        let nested_bin = nested_dir.join("160_E700000.BIN");
        let ignored_txt = ota_dir.join("notes.txt");
        std::fs::write(&local_dll, b"mz").unwrap();
        std::fs::write(&top_bin, b"mz").unwrap();
        std::fs::write(&nested_bin, b"mz").unwrap();
        std::fs::write(&ignored_txt, b"ignore").unwrap();

        let found = discover_ada_provider_paths(&[sl_dir.clone()], Some(&base.join("ProgramData")));
        assert_eq!(found.len(), 3);
        assert_eq!(found[0], local_dll);
        assert!(found.contains(&top_bin));
        assert!(found.contains(&nested_bin));
        assert!(!found.contains(&ignored_txt));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ada_provider_discovery_prioritizes_newest_ota_bins_and_checks_all_search_dirs() {
        let base = std::env::temp_dir().join(format!("larp_slfg_ada_newest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir_a = base.join("streamline");
        let dir_b = base.join("dlss_path");
        let ota_dir = base.join("ProgramData").join("NVIDIA").join("NGX").join("models").join("dlssg").join("versions");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&ota_dir).unwrap();

        let dll_a = dir_a.join("nvngx_dlssg.dll");
        let dll_b = dir_b.join("nvngx_dlssg.dll");
        std::fs::write(&dll_a, b"a").unwrap();
        std::fs::write(&dll_b, b"b").unwrap();

        for idx in 0..40u32 {
            let vdir = ota_dir.join(format!("{idx:03}_0000000"));
            std::fs::create_dir_all(&vdir).unwrap();
            std::fs::write(vdir.join(format!("{idx:03}_E658700.bin")), b"ota").unwrap();
        }
        let newest = ota_dir.join("039_0000000").join("039_E658700.bin");
        let oldest = ota_dir.join("000_0000000").join("000_E658700.bin");

        let found = discover_ada_provider_paths(&[dir_a, dir_b], Some(&base.join("ProgramData")));
        assert!(found.contains(&dll_a));
        assert!(found.contains(&dll_b));
        assert!(found.contains(&newest), "newest OTA bin must be preloaded first");
        assert!(!found.contains(&oldest), "oldest OTA bins beyond cap should be dropped, not newest");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn device_registration_unlocks_ada_providers_before_and_after_set_d3d_device() {
        let events = std::cell::RefCell::new(Vec::new());
        let rc = set_device_with_ada_unlock(
            || events.borrow_mut().push("unlock"),
            || {
                events.borrow_mut().push("set_d3d_device");
                0
            },
        );
        assert_eq!(rc, 0);
        assert_eq!(events.into_inner(), vec!["unlock", "set_d3d_device", "unlock"]);
    }

    #[test]
    fn backend_streamline_yields_to_native_presenter_when_frame_warp_wanted() {
        assert!(backend_streamline_from(Some("streamline"), false, false));
        assert!(backend_streamline_from(Some("SL"), false, false));
        assert!(backend_streamline_from(None, true, false));
        assert!(!backend_streamline_from(None, false, false));
        // When Reflex 2 Frame Warp is enabled, Streamline proxy MUST yield so
        // dlssfg::present runs Frame Warp instead of staying stuck in bypass.
        assert!(!backend_streamline_from(Some("streamline"), false, true));
        assert!(!backend_streamline_from(Some("sl"), true, true));
        assert!(!backend_streamline_from(None, true, true));
    }

    thread_local! {
        static MOST_TAKEN: std::cell::Cell<u32> = const { std::cell::Cell::new(5) };
        static DYNAMIC_TAKEN: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
        static ASKED: std::cell::RefCell<Vec<(u32, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
        static OFF_TAKEN: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    }

    unsafe extern "C" fn scripted_set_options(_: *const abi::ViewportHandle, options: *const abi::DlssgOptions) -> i32 {
        let o = unsafe { &*options };
        ASKED.with_borrow_mut(|asked| asked.push((o.mode, o.num_frames_to_generate)));
        if o.mode == abi::DLSSG_OFF {
            return if OFF_TAKEN.get() { abi::RESULT_OK } else { -1 };
        }
        let fits = o.mode == abi::DLSSG_OFF || o.num_frames_to_generate <= MOST_TAKEN.get();
        if fits && (o.mode != abi::DLSSG_DYNAMIC || DYNAMIC_TAKEN.get()) { abi::RESULT_OK } else { -1 }
    }

    unsafe extern "C" fn three_generated_at_most(_: *const abi::ViewportHandle, state: *mut abi::DlssgState, _: *const abi::DlssgOptions) -> i32 {
        let s = unsafe { &mut *state };
        s.num_frames_to_generate_max = 3;
        s.is_dynamic_mfg_supported = abi::TRUE;
        abi::RESULT_OK
    }

    #[test]
    fn the_cap_follows_what_set_options_accepted_through_fixed_step_down_rejected_dynamic_and_off() {
        use crate::pacing::{CapPolicy, CapRequest, Observed, Owner, Refresh};
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::pacing::observe_refresh(Some(Refresh::hz(144)), true);
        let functions = Functions {
            dlssg_set_options: Some(scripted_set_options),
            dlssg_get_state: Some(three_generated_at_most),
            reflex_set_options: None,
            reflex_sleep: None,
            pcl_set_marker: None,
        };
        crate::pacing::arm(crate::pacing::ARMED_ANY);
        let present = |state: &mut State, wanted: u32, target: Option<u32>| {
            let asked = wanted;
            let wanted = gate(state, asked);
            pend(state, asked, true);
            switch_to(&functions, state, wanted != 0, wanted, [1920, 1080], target);
            let fg = crate::pacing::fg();
            let seen = Observed {
                refresh: crate::pacing::refresh(),
                requested_generated: fg.requested,
                confirmed_generated: fg.accepted,
                vendor_pacer: false,
                dynamic_target: fg.dynamic,
                reflex_can_limit: true,
                title_interval_ns: 0,
            };
            let p = crate::pacing::plan(CapRequest::Auto, seen, 1, CapPolicy::default());
            (fg.accepted, p.owner, p.resolved.ok().map(|r| r.base_millihz))
        };

        let mut fixed = State::default();
        assert_eq!(present(&mut fixed, 2, None), (2, Owner::Reflex, Some(46_000)));
        assert_eq!(present(&mut fixed, 0, None), (0, Owner::Reflex, Some(138_000)));

        MOST_TAKEN.set(1);
        let mut stepped = State::default();
        assert_eq!(present(&mut stepped, 2, None), (1, Owner::Reflex, Some(46_000)));
        assert_eq!(present(&mut stepped, 2, None), (1, Owner::Reflex, Some(69_000)));
        MOST_TAKEN.set(5);

        DYNAMIC_TAKEN.set(false);
        ASKED.with_borrow_mut(Vec::clear);
        let mut fell_back = State::default();
        assert_eq!(present(&mut fell_back, 2, Some(0)), (2, Owner::Reflex, Some(46_000)));
        assert_eq!(ASKED.take(), [(abi::DLSSG_DYNAMIC, 2), (abi::DLSSG_ON, 2)]);
        assert!(!crate::pacing::fg().dynamic);
        DYNAMIC_TAKEN.set(true);

        let mut dynamic = State::default();
        assert_eq!(present(&mut dynamic, 2, Some(0)).1, Owner::Off);
        assert!(crate::pacing::fg().dynamic);

        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
    }

    fn scripted() -> Functions {
        Functions {
            dlssg_set_options: Some(scripted_set_options),
            dlssg_get_state: Some(three_generated_at_most),
            reflex_set_options: None,
            reflex_sleep: None,
            pcl_set_marker: None,
        }
    }

    fn plan_now() -> crate::pacing::CapPlan {
        use crate::pacing::{CapPolicy, CapRequest, Observed};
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
        crate::pacing::plan(CapRequest::Auto, seen, 1, CapPolicy::default())
    }

    fn base_now() -> (u32, Option<u64>) {
        (crate::pacing::fg().accepted, plan_now().resolved.ok().map(|r| r.base_millihz))
    }

    #[test]
    fn a_confirmed_off_retires_the_pending_multiplier_and_valid_inputs_bring_it_back() {
        use crate::pacing::{CapRequest, Refresh};
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::pacing::observe_refresh(Some(Refresh::hz(144)), true);
        crate::pacing::arm(crate::pacing::ARMED_ANY);
        let functions = scripted();
        let present = |state: &mut State, asked: u32, valid: bool| {
            let wanted = gate(state, asked);
            pend(state, asked, valid);
            switch_to(&functions, state, valid && wanted != 0, wanted, [1920, 1080], None);
            base_now()
        };
        let mut state = State::default();
        assert_eq!(present(&mut state, 2, true), (2, Some(46_000)));
        assert_eq!(present(&mut state, 2, false), (0, Some(138_000)));
        assert_eq!(present(&mut state, 2, false), (0, Some(138_000)));
        assert_eq!(present(&mut state, 2, true), (2, Some(46_000)));
        OFF_TAKEN.set(false);
        assert_eq!(present(&mut state, 2, false), (2, Some(46_000)));
        assert_eq!(present(&mut state, 0, true), (2, Some(46_000)));
        assert!(state.on);
        OFF_TAKEN.set(true);
        assert_eq!(present(&mut state, 0, true), (0, Some(138_000)));

        crate::pacing::arm(0);
        assert_eq!(present(&mut state, 2, true), (0, Some(46_000)));
        assert!(!state.on);
        crate::pacing::arm(2);
        assert_eq!(present(&mut state, 2, true), (2, Some(46_000)));

        assert!(!resize_off(&mut state, || -1));
        assert_eq!((state.on, state.generated, crate::pacing::fg().accepted), (true, 2, 2));
        assert!(resize_off(&mut state, || abi::RESULT_OK));
        assert_eq!((state.on, state.generated, crate::pacing::fg().accepted), (false, 0, 0));
        crate::pacing::testing::drain_records();
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
    }

    #[test]
    fn a_stepped_down_multiplier_comes_back_when_valid_tags_return_after_a_confirmed_off() {
        use crate::pacing::{CapRequest, Refresh};
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let _clock = crate::frame::tests::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        crate::reflex::testing::SLEEP_ENABLED.set(Some(true));
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::pacing::observe_refresh(Some(Refresh::hz(144)), true);
        crate::frame::tests::calm_schedule();
        let functions = scripted();
        let tick = || crate::reflex::testing::tick(&plan_now());
        let present = |state: &mut State, valid: bool| {
            let wanted = gate(state, 2);
            pend(state, 2, valid);
            switch_to(&functions, state, valid && wanted != 0, wanted, [1920, 1080], None);
            base_now()
        };
        MOST_TAKEN.set(1);
        let mut state = State::default();
        let mut seen = Vec::new();
        tick();
        for valid in [true, true, true, false, true, true, true, true, true] {
            seen.push(present(&mut state, valid));
            tick();
        }
        MOST_TAKEN.set(5);
        let landed = (state.on, state.generated, state.most, state.stepped_down);
        crate::frame::tests::calm_schedule();
        crate::reflex::testing::SLEEP_ENABLED.set(None);
        crate::pacing::testing::drain_records();
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        assert_eq!(
            seen[..6],
            [
                (0, Some(46_000)),
                (1, Some(46_000)),
                (1, Some(69_000)),
                (0, Some(138_000)),
                (0, Some(69_000)),
                (1, Some(69_000)),
            ]
        );
        assert!(seen[6..].iter().all(|&(accepted, _)| accepted == 1), "{seen:?}");
        assert_eq!(seen.last(), Some(&(1, Some(69_000))));
        assert_eq!(landed, (true, 1, 1, true));
    }

    #[test]
    fn a_confirmed_resize_off_clears_the_pending_count_before_the_next_present() {
        use crate::pacing::{CapRequest, FgCounts, Refresh};
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::pacing::observe_refresh(Some(Refresh::hz(144)), true);
        crate::pacing::arm(crate::pacing::ARMED_ANY);
        let functions = scripted();
        let mut state = State::default();
        let wanted = gate(&state, 2);
        pend(&state, 2, true);
        switch_to(&functions, &mut state, true, wanted, [1920, 1080], None);
        let tagged = (crate::pacing::fg(), base_now());
        let refused = (resize_off(&mut state, || -1), crate::pacing::fg(), base_now());
        let confirmed = (resize_off(&mut state, || abi::RESULT_OK), crate::pacing::fg(), base_now());
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        let fg = |requested, accepted| FgCounts { requested, accepted, dynamic: false };
        assert_eq!(tagged, (fg(2, 2), (2, Some(46_000))));
        assert_eq!(refused, (false, fg(2, 2), (2, Some(46_000))));
        assert_eq!(confirmed, (true, fg(0, 0), (0, Some(138_000))));
    }

    #[test]
    fn switching_on_the_present_reaches_the_real_writer_only_while_the_cap_is_off() {
        use crate::pacing::{CapRequest, Refresh};
        larp_core::logging::init();
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        crate::pacing::observe_refresh(Some(Refresh::hz(144)), true);
        crate::pacing::arm(crate::pacing::ARMED_ANY);
        let functions = scripted();
        let size = [1920, 1080];
        let mut counted = Vec::with_capacity(2);
        for request in [CapRequest::Auto, CapRequest::Off] {
            crate::pacing::testing::force(Some(request));
            let mut state = State::default();
            switch_to(&functions, &mut state, true, 2, size, None);
            switch_to(&functions, &mut state, false, 0, size, None);
            OFF_TAKEN.set(false);
            switch_to(&functions, &mut state, true, 2, size, None);
            switch_to(&functions, &mut state, false, 0, size, None);
            OFF_TAKEN.set(true);
            switch_to(&functions, &mut state, false, 0, size, None);
            let mut cycle = || {
                ASKED.with_borrow_mut(|asked| {
                    asked.clear();
                    asked.reserve(256);
                });
                let (_, n) = crate::pacing::counting::allocations(|| {
                    for _ in 0..8 {
                        switch_to(&functions, &mut state, true, 2, size, None);
                        switch_to(&functions, &mut state, true, 1, size, None);
                        OFF_TAKEN.set(false);
                        switch_to(&functions, &mut state, false, 0, size, None);
                        OFF_TAKEN.set(true);
                        switch_to(&functions, &mut state, false, 0, size, None);
                    }
                });
                (n, ASKED.with_borrow(Vec::len))
            };
            let silent = tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), &mut cycle);
            let written = cycle();
            counted.push((request, silent, written));
        }
        let queued = crate::pacing::testing::drain_records();
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        let [(auto, auto_silent, auto_written), (off, off_silent, off_written)] = counted[..] else { panic!("{counted:?}") };
        assert_eq!((auto, off), (CapRequest::Auto, CapRequest::Off));
        assert_eq!(auto_written, auto_silent, "{counted:?}");
        assert!(off_written.0 >= off_silent.0 + 32, "{counted:?}");
        assert_eq!([auto_silent.1, auto_written.1, off_silent.1], [off_written.1; 3]);
        assert!(off_written.1 >= 32);
        assert!(queued.iter().any(|r| !r.ok && r.cause == crate::pacing::transitions::Cause::Toggle));
    }
    pub(crate) fn allocations_per_site<const N: usize>(sites: [fn(); N]) -> Vec<(crate::pacing::CapRequest, [u64; N], [u64; N])> {
        use crate::pacing::CapRequest;
        larp_core::logging::init();
        let measure = |site: fn()| crate::pacing::counting::allocations(site).1;
        let mut counted = Vec::with_capacity(2);
        for cap in [CapRequest::Auto, CapRequest::Off] {
            crate::pacing::testing::force(Some(cap));
            for site in sites {
                measure(site);
            }
            let silent = tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || sites.map(measure));
            let written = sites.map(measure);
            counted.push((cap, silent, written));
        }
        crate::pacing::testing::drain_records();
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        counted
    }

    fn status_flips() {
        FG_STATUS.store(0, Relaxed);
        for each in 0..8 {
            note_status(if each % 2 == 0 { 2 } else { 0 });
        }
    }

    fn most_raised() {
        let mut state = State::default();
        for _ in 0..8 {
            state.most = 1;
            raise_most(&mut state, 2);
        }
    }

    fn resize_refused() {
        let mut state = State::default();
        for _ in 0..8 {
            state.on = true;
            resize_off(&mut state, || -1);
        }
    }

    #[test]
    fn status_changes_a_raised_most_and_a_resize_refusal_reach_the_real_writer_only_while_the_cap_is_off() {
        use crate::pacing::CapRequest;
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::pacing::testing::reset();
        let status = FG_STATUS.load(Relaxed);
        let counted = allocations_per_site([status_flips, most_raised, resize_refused]);
        FG_STATUS.store(status, Relaxed);
        let [(auto, auto_silent, auto_written), (off, off_silent, off_written)] = counted[..] else { panic!("{counted:?}") };
        assert_eq!((auto, off), (CapRequest::Auto, CapRequest::Off));
        assert_eq!(auto_written, auto_silent, "{counted:?}");
        for (written, silent) in off_written.into_iter().zip(off_silent) {
            assert!(written >= silent + 8, "{counted:?}");
        }
    }
}
