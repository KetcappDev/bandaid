//! Windows' file and folder pickers, opening a file or folder, the displays, and starting the repository's scripts
//! in a console of their own (as the `.cmd` files run them), with a message back when they end.
//! (The end of a script comes back on a channel instead of a window message.)

use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::Sender;

use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance, CoInitializeEx, CoTaskMemFree};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem,
    SHCreateItemFromParsingName, SIGDN_FILESYSPATH, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, SPI_GETWORKAREA, SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW};
use windows::core::{HSTRING, PCWSTR, w};

/// COM for the pickers (the window's thread, apartment-threaded as Windows' dialogs want it).
pub fn init_com() {
    // SAFETY: once on the main thread before any window; a second call only returns S_FALSE.
    let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
}

/// The picker of a program (`folder` false: `.exe` files) or a folder, opening at `start` (or its folder) when
/// it is there, over the launcher's window. `None` when cancelled.
pub fn pick(folder: bool, title: &str, start: Option<&Path>) -> Option<PathBuf> {
    unsafe {
        let owner: HWND = GetForegroundWindow();
        let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut options = dialog.GetOptions().ok()?;
        options |= FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST;
        if folder {
            options |= FOS_PICKFOLDERS;
        }
        dialog.SetOptions(options).ok()?;
        if !folder {
            let types = [
                COMDLG_FILTERSPEC { pszName: w!("Programs (*.exe)"), pszSpec: w!("*.exe") },
                COMDLG_FILTERSPEC { pszName: w!("All files"), pszSpec: w!("*.*") },
            ];
            let _ = dialog.SetFileTypes(&types);
        }
        let _ = dialog.SetTitle(&HSTRING::from(title));
        let at = start.and_then(|p| if p.is_dir() { Some(p.to_owned()) } else { p.parent().map(Path::to_owned) });
        if let Some(at) = at.filter(|p| p.is_dir()) {
            if let Ok(item) = SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(at.as_os_str()), None) {
                let _ = dialog.SetFolder(&item);
            }
        }
        let owner = if owner.0.is_null() { None } else { Some(owner) };
        dialog.Show(owner).ok()?;
        let item = dialog.GetResult().ok()?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as *const _));
        path.map(PathBuf::from)
    }
}

/// Opens `path` in its program (the log in the text editor, a folder in Explorer).
pub fn open(path: &Path) -> bool {
    let r = unsafe {
        ShellExecuteW(None, w!("open"), &HSTRING::from(path.as_os_str()), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL)
    };
    r.0 as isize > 32
}

/// Starts `command` (a line for cmd.exe) in a console of its own in `dir`; when it ends, sends its exit code
/// (`u32::MAX` if it could not be waited for) with `tag` on `done`, and calls `wake` (a repaint of the window).
pub fn start<T: Send + 'static>(
    command: &str,
    dir: &Path,
    tag: T,
    done: Sender<(T, u32)>,
    wake: impl FnOnce() + Send + 'static,
) -> std::io::Result<()> {
    const CREATE_NEW_CONSOLE: u32 = 0x10;
    let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
    // `/s /c "..."`: cmd takes the line between the outer quotes as it is.
    let mut child = Command::new(shell)
        .raw_arg(format!("/s /c \"{command}\""))
        .current_dir(dir)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()?;
    std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|s| s.code()).map_or(u32::MAX, |c| c as u32);
        let _ = done.send((tag, code));
        wake();
    });
    Ok(())
}

/// The line that runs `script` as the `.cmd` files do: `powershell -NoProfile -ExecutionPolicy Bypass -File`.
pub fn powershell(script: &Path, args: &[&str]) -> String {
    let mut line = format!("powershell -NoProfile -ExecutionPolicy Bypass -File \"{}\"", script.display());
    for a in args {
        line.push(' ');
        line.push_str(a);
    }
    line
}

/// The connected displays as Windows numbers them (`\\.\DISPLAY2` is 2), with their sizes, in that order.
pub fn monitors() -> Vec<(u32, i32, i32)> {
    unsafe extern "system" fn each(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> windows::core::BOOL {
        // SAFETY: `data` is the Vec below, alive for the enumeration.
        let found = unsafe { &mut *(data.0 as *mut Vec<(u32, i32, i32)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: a MONITORINFOEXW with its size set.
        if unsafe { GetMonitorInfoW(m, (&raw mut info).cast()) }.as_bool() {
            let n = info.szDevice.iter().position(|c| *c == 0).unwrap_or(info.szDevice.len());
            let name = String::from_utf16_lossy(&info.szDevice[..n]);
            let number = name.to_ascii_uppercase().rsplit_once("DISPLAY").and_then(|(_, d)| d.parse().ok());
            if let Some(number) = number {
                let r = info.monitorInfo.rcMonitor;
                found.push((number, r.right - r.left, r.bottom - r.top));
            }
        }
        true.into()
    }
    let mut found = Vec::new();
    // SAFETY: the callback only writes into `found`.
    let _ = unsafe { EnumDisplayMonitors(None, None, Some(each), LPARAM(&raw mut found as isize)) };
    found.sort_unstable();
    found
}

/// The main display's work area in pixels (the screen less the taskbar), if Windows says.
pub fn work_area() -> Option<(i32, i32)> {
    let mut r = RECT::default();
    // SAFETY: SPI_GETWORKAREA writes one RECT.
    unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, Some((&raw mut r).cast()), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) }
        .ok()?;
    Some((r.right - r.left, r.bottom - r.top))
}

/// The main display's scale (1.0 at 96 DPI).
pub fn system_scale() -> f32 {
    // SAFETY: no arguments.
    let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForSystem() };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

// ---- the window's backdrop (Windows 11 Mica behind the left panel) ----

#[repr(C)]
struct OsVersionInfoW {
    size: u32,
    major: u32,
    minor: u32,
    build: u32,
    platform: u32,
    csd: [u16; 128],
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmSetWindowAttribute(hwnd: isize, attribute: u32, value: *const std::ffi::c_void, size: u32) -> i32;
    fn DwmExtendFrameIntoClientArea(hwnd: isize, margins: *const [i32; 4]) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(key: isize, sub: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut std::ffi::c_void, size: *mut u32) -> i32;
}

/// Windows' build number (RtlGetVersion, which is not shimmed the way GetVersionEx is).
pub fn windows_build() -> u32 {
    let mut info = OsVersionInfoW { size: std::mem::size_of::<OsVersionInfoW>() as u32, major: 0, minor: 0, build: 0, platform: 0, csd: [0; 128] };
    if unsafe { RtlGetVersion(&mut info) } == 0 { info.build } else { 0 }
}

/// "Transparency effects" in Windows' colour settings (HKCU ...\Themes\Personalize EnableTransparency; read only):
/// on unless the value says 0.
pub fn transparency_effects_on() -> bool {
    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const RRF_RT_REG_DWORD: u32 = 0x10;
    let sub: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0".encode_utf16().collect();
    let name: Vec<u16> = "EnableTransparency\0".encode_utf16().collect();
    let mut value: u32 = 1;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, sub.as_ptr(), name.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut value as *mut u32).cast(), &mut size)
    };
    r != 0 || value != 0
}

/// The system backdrop can be had: Windows 11 22H2 (build 22621) or later, with transparency effects on.
pub fn backdrop_supported() -> bool {
    windows_build() >= 22621 && transparency_effects_on()
}

/// Mica behind the window (DWMWA_SYSTEMBACKDROP_TYPE = DWMSBT_MAINWINDOW), dark (DWMWA_USE_IMMERSIVE_DARK_MODE), the
/// frame extended over the client area so it shows where the window's pixels are clear. Only this window's own DWM
/// attributes; no system setting is touched. False when DWM refuses it.
pub fn apply_backdrop(hwnd: isize) -> bool {
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_SYSTEMBACKDROP_TYPE: u32 = 38;
    const DWMSBT_MAINWINDOW: u32 = 2;
    unsafe {
        let dark: u32 = 1;
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&dark as *const u32).cast(), 4);
        if DwmExtendFrameIntoClientArea(hwnd, &[-1, -1, -1, -1]) < 0 {
            return false;
        }
        let kind: u32 = DWMSBT_MAINWINDOW;
        DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, (&kind as *const u32).cast(), 4) >= 0
    }
}