//! `larp nv-profile`: NVIDIA's shader heap for the game, through the driver's own profiles.
//!
//! NVIDIA driver profile helper (GPL-3.0-or-later).
//! The driver keeps the compiled code of every pipeline in a heap of 512 MiB by default.
//! Setting `0x001ABC0F` to 1024 or 2048 MiB prevents `0x887A0005` (`-2005270523`) Device Lost
//! crashes without needing NVIDIA Profile Inspector manually.

use std::ffi::{OsString, c_void};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// The driver setting: the size of the shader heap, in bytes (a DWORD).
pub const SHADER_HEAP_SETTING: u32 = 0x001A_BC0F;
/// The driver setting: the folder of the driver's own shader disk cache (a string).
pub const SHADER_DISK_CACHE_PATH_SETTING: u32 = 0x0019_9FFF;
/// The driver setting: the most the driver's shader disk cache keeps, MiB (a DWORD).
pub const SHADER_DISK_CACHE_MAX_SIZE_SETTING: u32 = 0x00AC_8497;
/// No limit on the driver's shader disk cache.
pub const SHADER_DISK_CACHE_UNLIMITED: u32 = u32::MAX;
/// The smallest and largest finite disk cache sizes accepted, MiB.
pub const MIN_DXCACHE_MB: u32 = 4096;
pub const MAX_DXCACHE_MB: u32 = 1_048_576;
/// The disk cache size set with the folder unless another is asked for, MiB.
pub const DEFAULT_DXCACHE_MB: u32 = 10240;
/// Our profile's name.
pub const PROFILE: &str = "Larp (shader heap)";
/// The sizes offered, MiB.
pub const SIZES_MB: [u32; 2] = [1024, 2048];

const MAX_DXCACHE_DIR_UTF16: usize = 230;
const NVDRS_DWORD_TYPE: u32 = 0;
const NVDRS_WSTRING_TYPE: u32 = 3;
const DRIVE_FIXED: u32 = 3;
const DRIVE_RAMDISK: u32 = 6;

const UNICODE_LEN: usize = 2048;
type Unicode = [u16; UNICODE_LEN];

const OK: i32 = 0;
const SETTING_NOT_FOUND: i32 = -160;
const PROFILE_NOT_FOUND: i32 = -163;
const EXECUTABLE_NOT_FOUND: i32 = -166;
const EXECUTABLE_PATH_IS_AMBIGUOUS: i32 = -182;
const INVALID_USER_PRIVILEGE: i32 = -137;

/// What a refused write of the driver's settings says to the user: NvAPI
/// answers [`INVALID_USER_PRIVILEGE`] outside an administrator prompt, and
/// depending on the driver it does so already at the first write (setting,
/// profile, application), not only when the session is saved.
fn write_failed(call: &str, status: i32) -> anyhow::Error {
    if status == INVALID_USER_PRIVILEGE {
        anyhow::anyhow!(
            "{call}: the driver refused the change ({status}): run this from an administrator prompt (right-click Terminal or PowerShell, Run as administrator)"
        )
    } else {
        anyhow::anyhow!("{call} failed ({status})")
    }
}

const fn version<T>(v: u32) -> u32 {
    size_of::<T>() as u32 | (v << 16)
}

#[repr(C)]
struct Profile {
    version: u32,
    name: Unicode,
    gpu_support: u32,
    is_predefined: u32,
    num_apps: u32,
    num_settings: u32,
}

#[repr(C)]
struct Application {
    version: u32,
    is_predefined: u32,
    app_name: Unicode,
    friendly_name: Unicode,
    launcher: Unicode,
}

#[repr(C)]
struct Setting {
    version: u32,
    name: Unicode,
    id: u32,
    kind: u32,
    location: u32,
    is_current_predefined: u32,
    is_predefined_valid: u32,
    predefined: [u8; 4100],
    current: [u8; 4100],
}

const _: () = assert!(size_of::<Profile>() == 4116);
const _: () = assert!(size_of::<Application>() == 12296);
const _: () = assert!(size_of::<Setting>() == 12320);

fn unicode(s: &str) -> Box<Unicode> {
    let mut out = Box::new([0u16; UNICODE_LEN]);
    for (slot, unit) in out.iter_mut().take(UNICODE_LEN - 1).zip(s.encode_utf16()) {
        *slot = unit;
    }
    out
}

fn from_unicode(s: &Unicode) -> String {
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..end])
}

fn zeroed<T>() -> Box<T> {
    // SAFETY: every structure here is plain integers and arrays of them; all zero is valid.
    unsafe { Box::new(std::mem::zeroed()) }
}

fn encode_wstring(s: &str, dst: &mut [u8; 4100]) -> Result<()> {
    if s.contains('\0') {
        bail!("string setting contains an interior NUL");
    }
    let units: Vec<u16> = s.encode_utf16().collect();
    if units.len() >= UNICODE_LEN {
        bail!("string setting exceeds {UNICODE_LEN}-unit NUL-terminated buffer");
    }
    dst.fill(0);
    for (idx, unit) in units.into_iter().enumerate() {
        dst[idx * 2..idx * 2 + 2].copy_from_slice(&unit.to_le_bytes());
    }
    Ok(())
}

fn normalize_dxcache_dir(raw: &str) -> Result<(String, char)> {
    use std::path::{Component, Prefix};

    if raw.is_empty() {
        bail!("DXCache directory path cannot be empty");
    }
    if raw.contains('\0') {
        bail!("DXCache directory path cannot contain NUL");
    }
    if raw.starts_with('%') {
        bail!("NVIDIA's NvMemMapStoragex.dll requires a literal local drive path, not an unexpanded %ENVVAR%");
    }
    let s = raw.replace('/', "\\");
    if s.starts_with(r"\\?\") && s.split('\\').any(|part| part.ends_with(['.', ' '])) {
        bail!("stripping the verbatim path prefix would change the directory path");
    }
    if s.split('\\').any(|part| part == "." || part == "..") {
        bail!("NVIDIA DXCache directory path cannot contain '.' or '..' components");
    }
    let path = Path::new(&s);
    let mut components = path.components();
    let drive = match (components.next(), components.next()) {
        (Some(Component::Prefix(p)), Some(Component::RootDir)) => match p.kind() {
            Prefix::Disk(b) | Prefix::VerbatimDisk(b) => char::from(b).to_ascii_uppercase(),
            Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) => {
                bail!("NVIDIA DXCache directory must be on a local fixed drive, not a UNC share")
            }
            _ => bail!("NVIDIA DXCache directory must be a local DOS drive path (e.g. C:\\path\\to\\dir)"),
        },
        _ => bail!("NVIDIA DXCache directory must be an absolute local drive path (e.g. C:\\path\\to\\dir)"),
    };
    let mut segments = Vec::new();
    for comp in components {
        match comp {
            Component::Normal(seg) => segments.push(seg.to_str().context("DXCache directory path is not valid Unicode")?),
            _ => bail!("unexpected path component in DXCache directory"),
        }
    }
    if segments.is_empty() {
        bail!("refusing to place NVIDIA DXCache directly at drive root {drive}:\\; use a dedicated subdirectory");
    }
    let normalized = format!("{drive}:\\{}", segments.join("\\"));
    let utf16_len = normalized.encode_utf16().count();
    if utf16_len > MAX_DXCACHE_DIR_UTF16 {
        bail!(
            "NVIDIA DXCache directory path is {utf16_len} UTF-16 units (max {MAX_DXCACHE_DIR_UTF16} so .nvph paths fit the driver's buffer)"
        );
    }
    Ok((normalized, drive))
}

fn check_fixed_drive(drive: char) -> Result<()> {
    unsafe extern "system" {
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
    }
    let root = [drive as u16, u16::from(b':'), u16::from(b'\\'), 0];
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    if kind != DRIVE_FIXED && kind != DRIVE_RAMDISK {
        bail!(
            "drive {drive}:\\ is not a fixed local or RAM disk (GetDriveTypeW={kind}); NVIDIA DXCache refuses removable/network drives"
        );
    }
    Ok(())
}

fn dxcache_dir(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    if var("LARP_CACHE_DIR").is_some() {
        return None;
    }
    let local = PathBuf::from(var("LOCALAPPDATA").filter(|v| !v.is_empty())?);
    Some(local.join("larp-epoch3-frontier").join("cache-v06").join("dxcache"))
}

fn prepare_dxcache_dir(path: &Path) -> Result<String> {
    let abs = std::path::absolute(path).with_context(|| format!("resolving DXCache directory {}", path.display()))?;
    let abs = abs.to_str().context("resolved DXCache directory path is not valid Unicode")?;
    let (normalized, drive) = normalize_dxcache_dir(abs)?;
    larp_core::ensure_outside_repo(Path::new(&normalized))?;
    check_fixed_drive(drive)?;
    std::fs::create_dir_all(&normalized).with_context(|| format!("creating NVIDIA DXCache directory {normalized}"))?;
    Ok(normalized)
}

fn default_dxcache_cap(isolated: bool, settings: &[(u32, u32)]) -> Option<(u32, u32)> {
    (isolated && !settings.iter().any(|&(id, _)| id == SHADER_DISK_CACHE_MAX_SIZE_SETTING))
        .then_some((SHADER_DISK_CACHE_MAX_SIZE_SETTING, DEFAULT_DXCACHE_MB))
}

fn driver_dwords(run_cache_set: bool, isolated: bool, settings: &[(u32, u32)]) -> Vec<(u32, u32)> {
    settings
        .iter()
        .copied()
        .filter(|&(id, _)| !(run_cache_set && id == SHADER_DISK_CACHE_MAX_SIZE_SETTING))
        .chain(default_dxcache_cap(isolated, settings))
        .collect()
}

pub fn bytes_of(mb: u32) -> u32 {
    mb << 20
}

pub fn exe_names(own: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let candidates = std::iter::once("larp.exe")
        .chain(own)
        .chain(extra.iter().map(String::as_str));
    for name in candidates {
        let name = name.rsplit(['\\', '/']).next().unwrap_or(name).trim();
        if name.is_empty() {
            continue;
        }
        let name = if name.to_ascii_lowercase().ends_with(".exe") {
            name.to_owned()
        } else {
            format!("{name}.exe")
        };
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    names
}

type Session = *mut c_void;
type Handle = *mut c_void;

struct Api {
    create_session: unsafe extern "C" fn(*mut Session) -> i32,
    destroy_session: unsafe extern "C" fn(Session) -> i32,
    load_settings: unsafe extern "C" fn(Session) -> i32,
    save_settings: unsafe extern "C" fn(Session) -> i32,
    find_profile: unsafe extern "C" fn(Session, *const u16, *mut Handle) -> i32,
    create_profile: unsafe extern "C" fn(Session, *mut Profile, *mut Handle) -> i32,
    delete_profile: unsafe extern "C" fn(Session, Handle) -> i32,
    create_application: unsafe extern "C" fn(Session, Handle, *mut Application) -> i32,
    find_application: unsafe extern "C" fn(Session, *const u16, *mut Handle, *mut Application) -> i32,
    set_setting: unsafe extern "C" fn(Session, Handle, *mut Setting) -> i32,
    get_setting: unsafe extern "C" fn(Session, Handle, u32, *mut Setting) -> i32,
    get_base_profile: unsafe extern "C" fn(Session, *mut Handle) -> i32,
    get_profile_info: unsafe extern "C" fn(Session, Handle, *mut Profile) -> i32,
}

impl Api {
    fn load() -> Result<Self> {
        use windows_sys::Win32::System::LibraryLoader::{
            GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
        };
        let name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
        let module = unsafe {
            LoadLibraryExW(
                name.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            bail!("nvapi64.dll is not on this PC: no NVIDIA driver, nothing to do");
        }
        let query = unsafe { GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast()) }
            .context("nvapi64.dll has no nvapi_QueryInterface")?;
        let query: unsafe extern "C" fn(u32) -> *mut c_void = unsafe { std::mem::transmute(query) };
        let get = |id: u32, what: &str| -> Result<*mut c_void> {
            let f = unsafe { query(id) };
            if f.is_null() {
                bail!("this NVIDIA driver does not give {what}")
            } else {
                Ok(f)
            }
        };
        let initialize = get(0x0150_E828, "NvAPI_Initialize")?;
        let status =
            unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(initialize)() };
        if status != OK {
            bail!("NvAPI_Initialize failed ({status}): no NVIDIA card in use?");
        }
        unsafe {
            Ok(Self {
                create_session: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut Session) -> i32>(get(0x0694_D52E, "NvAPI_DRS_CreateSession")?),
                destroy_session: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session) -> i32>(get(0xDAD9_CFF8, "NvAPI_DRS_DestroySession")?),
                load_settings: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session) -> i32>(get(0x375D_BD6B, "NvAPI_DRS_LoadSettings")?),
                save_settings: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session) -> i32>(get(0xFCBC_7E14, "NvAPI_DRS_SaveSettings")?),
                find_profile: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, *const u16, *mut Handle) -> i32>(get(0x7E4A_9A0B, "NvAPI_DRS_FindProfileByName")?),
                create_profile: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, *mut Profile, *mut Handle) -> i32>(get(0xCC17_6068, "NvAPI_DRS_CreateProfile")?),
                delete_profile: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, Handle) -> i32>(get(0x1709_3206, "NvAPI_DRS_DeleteProfile")?),
                create_application: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, Handle, *mut Application) -> i32>(get(0x4347_A9DE, "NvAPI_DRS_CreateApplication")?),
                find_application: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, *const u16, *mut Handle, *mut Application) -> i32>(get(0xEEE5_66B2, "NvAPI_DRS_FindApplicationByName")?),
                set_setting: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, Handle, *mut Setting) -> i32>(get(0x577D_D202, "NvAPI_DRS_SetSetting")?),
                get_setting: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, Handle, u32, *mut Setting) -> i32>(get(0x73BF_8338, "NvAPI_DRS_GetSetting")?),
                get_base_profile: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, *mut Handle) -> i32>(get(0xDA84_66A0, "NvAPI_DRS_GetBaseProfile")?),
                get_profile_info: std::mem::transmute::<*mut c_void, unsafe extern "C" fn(Session, Handle, *mut Profile) -> i32>(get(0x61CD_6FD6, "NvAPI_DRS_GetProfileInfo")?),
            })
        }
    }
}

struct Drs {
    api: Api,
    session: Session,
}

impl Drs {
    fn open() -> Result<Self> {
        let api = Api::load()?;
        let mut session: Session = std::ptr::null_mut();
        let status = unsafe { (api.create_session)(&mut session) };
        if status != OK {
            bail!("NvAPI_DRS_CreateSession failed ({status})");
        }
        let drs = Self { api, session };
        let status = unsafe { (drs.api.load_settings)(drs.session) };
        if status != OK {
            bail!("NvAPI_DRS_LoadSettings failed ({status})");
        }
        Ok(drs)
    }

    fn find_profile(&self, name: &str) -> Result<Option<Handle>> {
        let name = unicode(name);
        let mut handle: Handle = std::ptr::null_mut();
        match unsafe { (self.api.find_profile)(self.session, name.as_ptr(), &mut handle) } {
            OK => Ok(Some(handle)),
            PROFILE_NOT_FOUND => Ok(None),
            status => bail!("NvAPI_DRS_FindProfileByName failed ({status})"),
        }
    }

    fn profile_of(&self, exe: &str) -> Result<Option<(Handle, String)>> {
        let name = unicode(exe);
        let mut handle: Handle = std::ptr::null_mut();
        let mut app = zeroed::<Application>();
        app.version = version::<Application>(1);
        match unsafe { (self.api.find_application)(self.session, name.as_ptr(), &mut handle, &mut *app) } {
            OK => Ok(Some((handle, self.profile_name(handle)?))),
            EXECUTABLE_NOT_FOUND | EXECUTABLE_PATH_IS_AMBIGUOUS => Ok(None),
            status => bail!("NvAPI_DRS_FindApplicationByName({exe}) failed ({status})"),
        }
    }

    fn profile_for_exe(&self, exe: &str) -> Result<Option<(Handle, String)>> {
        if let Some(profile) = self.profile_of(exe)? {
            return Ok(Some(profile));
        }
        match exe_path(exe) {
            Some(path) => self.profile_of(&path),
            None => Ok(None),
        }
    }

    fn base_profile(&self) -> Result<Handle> {
        let mut handle = std::ptr::null_mut();
        match unsafe { (self.api.get_base_profile)(self.session, &mut handle) } {
            OK => Ok(handle),
            status => bail!("NvAPI_DRS_GetBaseProfile failed ({status})"),
        }
    }

    fn profile_name(&self, handle: Handle) -> Result<String> {
        let mut info = zeroed::<Profile>();
        info.version = version::<Profile>(1);
        let status = unsafe { (self.api.get_profile_info)(self.session, handle, &mut *info) };
        if status != OK {
            bail!("NvAPI_DRS_GetProfileInfo failed ({status})");
        }
        Ok(from_unicode(&info.name))
    }

    fn heap(&self, profile: Handle) -> Result<Option<u32>> {
        let mut setting = zeroed::<Setting>();
        setting.version = version::<Setting>(1);
        match unsafe {
            (self.api.get_setting)(self.session, profile, SHADER_HEAP_SETTING, &mut *setting)
        } {
            OK => Ok(Some(u32::from_le_bytes(
                setting.current[..4].try_into().expect("4 bytes"),
            ))),
            SETTING_NOT_FOUND => Ok(None),
            status => bail!("NvAPI_DRS_GetSetting failed ({status})"),
        }
    }

    fn set_dword(&self, profile: Handle, id: u32, value: u32) -> Result<()> {
        let mut setting = zeroed::<Setting>();
        setting.version = version::<Setting>(1);
        setting.id = id;
        setting.kind = NVDRS_DWORD_TYPE;
        setting.current[..4].copy_from_slice(&value.to_le_bytes());
        let status = unsafe { (self.api.set_setting)(self.session, profile, &mut *setting) };
        if status != OK {
            return Err(write_failed("NvAPI_DRS_SetSetting", status));
        }
        Ok(())
    }

    fn set_wstring(&self, profile: Handle, id: u32, value: &str) -> Result<()> {
        let mut setting = zeroed::<Setting>();
        setting.version = version::<Setting>(1);
        setting.id = id;
        setting.kind = NVDRS_WSTRING_TYPE;
        encode_wstring(value, &mut setting.current)?;
        let status = unsafe { (self.api.set_setting)(self.session, profile, &mut *setting) };
        if status != OK {
            return Err(write_failed("NvAPI_DRS_SetSetting", status));
        }
        Ok(())
    }

    fn create_profile(&self, name: &str) -> Result<Handle> {
        let mut profile = zeroed::<Profile>();
        profile.version = version::<Profile>(1);
        profile.name = *unicode(name);
        let mut handle: Handle = std::ptr::null_mut();
        let status = unsafe { (self.api.create_profile)(self.session, &mut *profile, &mut handle) };
        if status != OK {
            return Err(write_failed("NvAPI_DRS_CreateProfile", status));
        }
        Ok(handle)
    }

    fn add_app(&self, profile: Handle, exe: &str) -> Result<()> {
        let mut app = zeroed::<Application>();
        app.version = version::<Application>(1);
        app.app_name = *unicode(exe);
        app.friendly_name = *unicode(exe);
        let status = unsafe { (self.api.create_application)(self.session, profile, &mut *app) };
        if status != OK {
            let call = format!("NvAPI_DRS_CreateApplication({exe})");
            return Err(write_failed(&call, status));
        }
        Ok(())
    }

    fn delete_profile(&self, profile: Handle) -> Result<()> {
        let status = unsafe { (self.api.delete_profile)(self.session, profile) };
        if status != OK {
            return Err(write_failed("NvAPI_DRS_DeleteProfile", status));
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        match unsafe { (self.api.save_settings)(self.session) } {
            OK => Ok(()),
            status => Err(write_failed("NvAPI_DRS_SaveSettings", status)),
        }
    }
}

impl Drop for Drs {
    fn drop(&mut self) {
        unsafe { (self.api.destroy_session)(self.session) };
    }
}

fn describe(value: Option<u32>) -> String {
    match value {
        Some(bytes) => format!("{} MiB (0x{bytes:08X})", bytes >> 20),
        None => "not set (the driver's 512 MiB)".to_owned(),
    }
}

/// Status can be requested for another executable in the same install.
fn exe_path(exe: &str) -> Option<String> {
    let running = std::env::current_exe().ok()?;
    let path = if running.file_name()?.to_str()?.eq_ignore_ascii_case(exe) {
        running
    } else {
        running.with_file_name(exe)
    };
    let path = path.to_str()?;
    Some(path.strip_prefix(r"\\?\").unwrap_or(path).replace('\\', "/"))
}

fn effective_heap(drs: &Drs, exe: &str) -> Result<(Option<u32>, Option<String>)> {
    if let Some((handle, name)) = drs.profile_of(exe)?
        && let Some(bytes) = drs.heap(handle)?
    {
        return Ok((Some(bytes), Some(name)));
    }
    if let Some(path) = exe_path(exe)
        && let Some((handle, name)) = drs.profile_of(&path)?
        && let Some(bytes) = drs.heap(handle)?
    {
        return Ok((Some(bytes), Some(name)));
    }
    let bytes = drs.heap(drs.base_profile()?)?;
    Ok((bytes, bytes.map(|_| "Base Profile".to_owned())))
}

pub fn status(exes: &[String]) -> Result<()> {
    let drs = Drs::open()?;
    for exe in exes {
        let (bytes, name) = effective_heap(&drs, exe)?;
        if let Some(name) = name {
            println!("{exe}: profile \"{name}\", shader heap {}", describe(bytes));
        } else {
            println!("{exe}: shader heap {}", describe(bytes));
        }
    }
    Ok(())
}

/// Read-only query for the startup advisor: returns Some(Some(mb)) for a
/// configured heap, Some(None) for the driver default, and None if unavailable.
fn heap_mb_in(drs: &Drs, exe: &str) -> Option<Option<u32>> {
    let (bytes, _) = effective_heap(drs, exe).ok()?;
    Some(bytes.map(|b| b >> 20))
}

pub fn query_heap_mb(exe: &str) -> Option<Option<u32>> {
    let drs = Drs::open().ok()?;
    heap_mb_in(&drs, exe)
}

pub fn running_heap_mb() -> Option<Option<u32>> {
    let exe = std::env::current_exe().ok()?;
    query_heap_mb(exe.file_name()?.to_str()?)
}

fn query_startup_heaps(exe: &str) -> (Option<Option<u32>>, Option<Option<u32>>) {
    let Ok(drs) = Drs::open() else {
        return (None, None);
    };
    let own = heap_mb_in(&drs, exe);
    let larp = if !exe.eq_ignore_ascii_case("larp.exe") && own == Some(None) {
        heap_mb_in(&drs, "larp.exe")
    } else {
        own
    };
    (own, larp)
}

pub fn startup_shader_heap() -> Option<Option<u32>> {
    let running = std::env::current_exe().ok();
    let exe = running
        .as_deref()
        .and_then(std::path::Path::file_name)
        .and_then(|n| n.to_str())
        .unwrap_or("larp.exe")
        .to_owned();
    let agility_core = running
        .as_deref()
        .and_then(std::path::Path::parent)
        .is_some_and(|d| d.join("D3D12").join("D3D12Core.dll").is_file());
    let (own, larp) = query_startup_heaps(&exe);
    let (warn, line) = shader_heap_report(&exe, own, larp, agility_core);
    if warn {
        tracing::warn!("{line}");
    } else {
        tracing::info!("{line}");
    }
    own
}

pub fn shader_heap_report(
    exe: &str,
    own: Option<Option<u32>>,
    larp: Option<Option<u32>>,
    agility_core: bool,
) -> (bool, String) {
    let renamed = !exe.eq_ignore_ascii_case("larp.exe");
    let (mut warn, mut line) = match own {
        None => (false, format!("NVIDIA shader heap (DRS 0x001ABC0F) for {exe}: no NVIDIA profile store")),
        Some(Some(mb)) if mb >= 2048 => (false, format!("NVIDIA shader heap (DRS 0x001ABC0F) for {exe}: {mb} MiB")),
        Some(Some(mb)) => (true, format!("NVIDIA shader heap (DRS 0x001ABC0F) for {exe}: {mb} MiB, under 2048 MiB")),
        Some(None) => (true, format!("NVIDIA shader heap (DRS 0x001ABC0F) for {exe}: not set, the driver default 512 MiB")),
    };
    if renamed && let (Some(None), Some(Some(mb))) = (own, larp) {
        line.push_str(&format!(
            "; larp.exe has {mb} MiB but the driver matches by file name, so run `{exe} nv-profile` as admin"
        ));
    }
    if !agility_core {
        warn = true;
        line.push_str(&format!(
            "; no D3D12\\D3D12Core.dll beside {exe}: the Agility SDK runtime is not used"
        ));
    }
    (warn, line)
}

pub fn parse_driver_setting(arg: &str) -> std::result::Result<(u32, u32), String> {
    fn dword(s: &str) -> Option<u32> {
        match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => s.parse().ok(),
        }
    }

    let (id, value) = arg.split_once('=').ok_or_else(|| "expected ID=VALUE".to_owned())?;
    let id = dword(id).ok_or_else(|| "expected a decimal or hexadecimal setting ID".to_owned())?;
    let value = dword(value).ok_or_else(|| "expected a decimal or hexadecimal DWORD value".to_owned())?;
    let valid = match id {
        0x1057_EB71 => matches!(value, 0 | 1 | 5), // power
        0x007B_A09E | 0x1083_5000 => value <= 1, // low latency
        0x0005_F543 => value <= 2,
        0x00A8_79CF => matches!(value, 0x6092_5292 | 0x0841_6747 | 0x4781_4940 | 0x1888_8888), // v-sync
        SHADER_DISK_CACHE_MAX_SIZE_SETTING => {
            (MIN_DXCACHE_MB..=MAX_DXCACHE_MB).contains(&value) || value == SHADER_DISK_CACHE_UNLIMITED
        }
        0xB0D3_84C0 | 0xB0CC_0875 => value <= 1, // smooth motion
        _ => false,
    };
    if valid {
        Ok((id, value))
    } else {
        Err(format!("unsupported driver setting {id:#010x}={value:#010x}"))
    }
}

pub fn install(mb: u32, exes: &[String], settings: &[(u32, u32)]) -> Result<()> {
    if !SIZES_MB.contains(&mb) {
        bail!("--mb {mb}: use 1024 or 2048");
    }
    let bytes = bytes_of(mb);
    let drs = Drs::open()?;
    let ours = match drs.find_profile(PROFILE)? {
        Some(handle) => handle,
        None => drs.create_profile(PROFILE)?,
    };
    let dxcache = match dxcache_dir(|name| std::env::var_os(name)) {
        Some(dir) => match prepare_dxcache_dir(&dir) {
            Ok(path) => Some(path),
            Err(e) => {
                println!("NVIDIA DXCache: left as it is ({e:#})");
                None
            }
        },
        None => {
            println!("NVIDIA DXCache: left as it is (LARP_CACHE_DIR is set, or there is no LOCALAPPDATA)");
            None
        }
    };
    let cap = default_dxcache_cap(dxcache.is_some(), settings);
    let run_cache_set = std::env::var_os("LARP_CACHE_DIR").is_some();
    let dwords = driver_dwords(run_cache_set, dxcache.is_some(), settings);
    if run_cache_set && settings.iter().any(|&(id, _)| id == SHADER_DISK_CACHE_MAX_SIZE_SETTING) {
        println!("NVIDIA DXCache size: left as it is (LARP_CACHE_DIR is set)");
    }
    let write = |profile| {
        drs.set_dword(profile, SHADER_HEAP_SETTING, bytes)?;
        for &(id, value) in &dwords {
            drs.set_dword(profile, id, value)?;
        }
        if let Some(path) = &dxcache {
            drs.set_wstring(profile, SHADER_DISK_CACHE_PATH_SETTING, path)?;
        }
        Ok::<_, anyhow::Error>(())
    };
    write(ours)?;
    for exe in exes {
        match drs.profile_for_exe(exe)? {
            Some((_, name)) if name == PROFILE => println!("{exe}: already in \"{PROFILE}\""),
            Some((handle, name)) => {
                write(handle)?;
                println!(
                    "{exe}: is in the profile \"{name}\"; the requested settings are set there (remove will not undo that one)"
                );
            }
            None => {
                drs.add_app(ours, exe)?;
                println!("{exe}: added to \"{PROFILE}\"");
            }
        }
    }
    drs.save()?;
    println!(
        "shader heap set to {mb} MiB. Start the game again for it to apply; `larp nv-profile --remove` takes it away."
    );
    if let Some(path) = &dxcache {
        let mb = cap.map_or_else(|| "the size asked for".to_owned(), |(_, mb)| format!("{mb} MiB"));
        println!("NVIDIA DXCache: {path}, up to {mb}");
    }
    Ok(())
}

pub fn remove(force: bool) -> Result<()> {
    if let Some(refusal) = remove_refusal(|name| std::env::var_os(name), force) {
        bail!(refusal);
    }
    let drs = Drs::open()?;
    match drs.find_profile(PROFILE)? {
        Some(handle) => {
            drs.delete_profile(handle)?;
            drs.save()?;
            println!(
                "removed the profile \"{PROFILE}\"; the driver's own settings apply again"
            );
        }
        None => println!("there is no profile \"{PROFILE}\": nothing to remove"),
    }
    Ok(())
}

fn remove_refusal(var: impl Fn(&str) -> Option<OsString>, force: bool) -> Option<String> {
    let preset = var("LARP_CACHE_DIR").filter(|v| !v.is_empty())?;
    (!force).then(|| {
        format!(
            "LARP_CACHE_DIR is set ({}), so this run belongs to a preset cache; removing the profile \"{PROFILE}\" \
             would change the driver settings every run of this executable uses. Pass --force to remove it anyway",
            preset.to_string_lossy()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_settings_accept_launcher_values_and_reject_other_ids() {
        assert_eq!(parse_driver_setting("0x00AC8497=0xFFFFFFFF").unwrap(), (0x00AC_8497, u32::MAX));
        assert_eq!(parse_driver_setting("0x0005F543=2").unwrap(), (0x0005_F543, 2));
        assert!(parse_driver_setting("0x0005F543=3").is_err());
        assert!(parse_driver_setting("0x001ABC0F=0").is_err());
        assert!(parse_driver_setting("0x00AC8497").is_err());
    }

    #[test]
    fn the_disk_cache_size_takes_four_gib_to_a_tib_or_unlimited() {
        for mb in [MIN_DXCACHE_MB, DEFAULT_DXCACHE_MB, 0x19000, MAX_DXCACHE_MB, SHADER_DISK_CACHE_UNLIMITED] {
            assert_eq!(parse_driver_setting(&format!("0x00AC8497={mb}")), Ok((SHADER_DISK_CACHE_MAX_SIZE_SETTING, mb)));
        }
        for mb in [0, 1, MIN_DXCACHE_MB - 1, MAX_DXCACHE_MB + 1, u32::MAX - 1] {
            assert!(parse_driver_setting(&format!("0x00AC8497={mb}")).is_err(), "{mb}");
        }
    }

    fn env<'a>(set: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| set.iter().find(|(k, _)| *k == name).map(|(_, v)| OsString::from(v))
    }

    #[test]
    fn a_cache_folder_set_for_the_run_leaves_the_drivers_disk_cache_alone() {
        let local = [("LOCALAPPDATA", r"C:\fixture\AppData\Local")];
        assert_eq!(
            dxcache_dir(env(&local)),
            Some(PathBuf::from(r"C:\fixture\AppData\Local").join("larp-epoch3-frontier").join("cache-v06").join("dxcache"))
        );
        let bench = [("LOCALAPPDATA", r"C:\fixture\AppData\Local"), ("LARP_CACHE_DIR", r"D:\bench\cache")];
        assert_eq!(dxcache_dir(env(&bench)), None);
        assert_eq!(dxcache_dir(env(&[("LARP_CACHE_DIR", "")])), None);
        assert_eq!(dxcache_dir(env(&[])), None);
        assert_eq!(dxcache_dir(env(&[("LOCALAPPDATA", "")])), None);
    }

    #[test]
    fn removing_the_profile_under_a_preset_cache_needs_force() {
        let bench = [("LARP_CACHE_DIR", r"D:\bench\cache")];
        let refusal = remove_refusal(env(&bench), false).expect("a preset cache refuses removal");
        assert!(refusal.contains(r"D:\bench\cache") && refusal.contains("--force"), "{refusal}");
        assert_eq!(remove_refusal(env(&bench), true), None);
        assert_eq!(remove_refusal(env(&[("LARP_CACHE_DIR", "")]), false), None);
        assert_eq!(remove_refusal(env(&[("LOCALAPPDATA", r"C:\fixture\AppData\Local")]), false), None);
    }

    #[test]
    fn the_size_comes_with_the_folder_unless_one_is_asked_for() {
        assert_eq!(default_dxcache_cap(true, &[]), Some((SHADER_DISK_CACHE_MAX_SIZE_SETTING, DEFAULT_DXCACHE_MB)));
        assert_eq!(default_dxcache_cap(true, &[(0x0005_F543, 2)]), Some((SHADER_DISK_CACHE_MAX_SIZE_SETTING, 10240)));
        assert_eq!(default_dxcache_cap(true, &[(SHADER_DISK_CACHE_MAX_SIZE_SETTING, u32::MAX)]), None);
        assert_eq!(default_dxcache_cap(false, &[]), None);
    }

    #[test]
    fn a_cache_folder_set_for_the_run_drops_an_asked_for_size_and_keeps_the_rest() {
        let asked = [(0x0005_F543, 2), (SHADER_DISK_CACHE_MAX_SIZE_SETTING, u32::MAX)];
        assert_eq!(driver_dwords(true, false, &asked), [(0x0005_F543, 2)]);
        assert_eq!(driver_dwords(false, false, &asked), asked);
        assert_eq!(driver_dwords(false, true, &asked), asked);
        assert_eq!(
            driver_dwords(false, true, &[(0x0005_F543, 2)]),
            [(0x0005_F543, 2), (SHADER_DISK_CACHE_MAX_SIZE_SETTING, DEFAULT_DXCACHE_MB)]
        );
    }

    #[test]
    fn dxcache_folders_are_local_drive_paths_the_driver_can_take() {
        assert_eq!(normalize_dxcache_dir("c:/fixture/cache/dxcache").unwrap(), (r"C:\fixture\cache\dxcache".to_owned(), 'C'));
        assert_eq!(normalize_dxcache_dir(r"\\?\D:\larp\dxcache").unwrap(), (r"D:\larp\dxcache".to_owned(), 'D'));
        assert_eq!(normalize_dxcache_dir(r"E:\x\").unwrap().0, r"E:\x");
        for bad in [
            "",
            r"\\server\share\dxcache",
            r"\\?\UNC\server\share\dxcache",
            r"C:\",
            r"relative\dxcache",
            r"C:dxcache",
            r"%LOCALAPPDATA%\dxcache",
            r"C:\a\..\b",
            r"C:\a\.\b",
            "C:\\a\0b",
        ] {
            assert!(normalize_dxcache_dir(bad).is_err(), "{bad:?}");
        }
        let at_limit = format!(r"C:\{}", "a".repeat(MAX_DXCACHE_DIR_UTF16 - 3));
        assert_eq!(normalize_dxcache_dir(&at_limit).unwrap().0.encode_utf16().count(), MAX_DXCACHE_DIR_UTF16);
        assert!(normalize_dxcache_dir(&format!("{at_limit}a")).is_err());
    }

    #[test]
    fn a_dxcache_folder_is_written_as_a_nul_terminated_utf16_string() {
        let mut current = [0xAAu8; 4100];
        encode_wstring(r"C:\é", &mut current).unwrap();
        let units: Vec<u16> = r"C:\é".encode_utf16().collect();
        let want: Vec<u8> = units.iter().flat_map(|u| u.to_le_bytes()).collect();
        assert_eq!(&current[..want.len()], &want[..]);
        assert!(current[want.len()..].iter().all(|&b| b == 0));
        assert!(encode_wstring("a\0b", &mut current).is_err());
        assert!(encode_wstring(&"a".repeat(UNICODE_LEN), &mut current).is_err());
        assert!(encode_wstring(&"a".repeat(UNICODE_LEN - 1), &mut current).is_ok());
    }

    #[test]
    fn a_refused_write_asks_for_an_administrator_prompt() {
        let refused = write_failed("NvAPI_DRS_SetSetting", INVALID_USER_PRIVILEGE).to_string();
        assert!(refused.contains("administrator prompt"), "{refused}");
        assert!(refused.starts_with("NvAPI_DRS_SetSetting"), "{refused}");
        let other = write_failed("NvAPI_DRS_SetSetting", SETTING_NOT_FOUND).to_string();
        assert_eq!(other, "NvAPI_DRS_SetSetting failed (-160)");
    }

    #[test]
    fn larp_exe_at_2048_with_agility_is_quiet() {
        let (warn, line) = shader_heap_report("larp.exe", Some(Some(2048)), Some(Some(2048)), true);
        assert!(!warn, "{line}");
        assert!(line.contains("larp.exe: 2048 MiB"), "{line}");
    }

    #[test]
    fn missing_agility_or_default_heap_warns() {
        let (warn, line) = shader_heap_report("larp.exe", Some(Some(2048)), Some(Some(2048)), false);
        assert!(warn, "{line}");
        assert!(line.contains("D3D12Core.dll"), "{line}");
        let (warn2, line2) = shader_heap_report("larp.exe", Some(None), Some(None), true);
        assert!(warn2, "{line2}");
        assert!(line2.contains("512 MiB"), "{line2}");
    }
}
