// The alternate look's settings (menu_background, menu_color, menu_opacity and perf_panel_size: labels,
// descriptions, choices; the theme is given to `larp_gpu::overlay::set_theme`), `LARP_OPLITE_UI=1`.
//! `LARP_OPLITE_UI=1` (off by default): the alternate look's settings as rows of
//! the classic panel's first page, in place of the menu style's row (the
//! classic panel is the one shown, drawn in the alternate look by
//! `larp_gpu::overlay::oplite`): the menu's colour, its background (a
//! colour, or the player's own picture, picked with the shell's Open
//! window), how solid the panels are, and the F9 panel's size. Each is kept
//! in the menu's own file and given to the overlay at once, and at the
//! start ([`start`]).
//!
//! With the switch unset nothing here runs: `super::menu` asks
//! `larp_gpu::overlay::oplite::on` first and goes on as before.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use larp_gpu::overlay::oplite;

use super::{State, menu};

/// One of the alternate look's settings.
pub(super) struct Row {
    /// Its key in the menu's own file.
    key: &'static str,
    label: &'static str,
    about: &'static str,
    /// Which of the overlay's theme choices it sets (`oplite::set_theme`).
    which: usize,
    /// Its choices as shown, with the theme's index of each; the default is the one of index 0.
    choices: &'static [(&'static str, usize)],
}

pub(super) static ROWS: [Row; 4] = [
    Row {
        key: "oplite_menu_color",
        label: "Menu color",
        about: "Colour of the tabs, bars and values in the F10 menu, the compiling panel and the F9 panel.",
        which: oplite::COLOUR,
        choices: &[
            ("magenta", 0),
            ("blue", 1),
            ("cyan", 2),
            ("green", 3),
            ("red", 4),
            ("orange", 5),
            ("purple", 6),
            ("white", 7),
        ],
    },
    Row {
        key: "oplite_menu_background",
        label: "Menu background",
        about: "Background of the F10 menu, the compiling panel and the F9 panel. picture: opens a window to pick your \
                own picture, any size.",
        which: oplite::BACKGROUND,
        choices: &[
            ("dark", 0),
            ("black", 1),
            ("navy", 2),
            ("purple", 3),
            ("green", 4),
            ("red", 5),
            ("gray", 6),
            ("picture", oplite::PICTURE),
        ],
    },
    Row {
        key: "oplite_menu_opacity",
        label: "Panel opacity",
        about: "How solid the F10 menu, the compiling panel and the F9 panel are. Lower lets the game show through.",
        which: oplite::OPACITY_CHOICE,
        choices: &[("100%", 0), ("90%", 1), ("80%", 2), ("70%", 3), ("60%", 4), ("50%", 5), ("40%", 6)],
    },
    Row {
        key: "oplite_perf_panel_size",
        label: "F9 panel size",
        about: "How large the F9 performance panel is drawn. medium is as large on any screen as on a 1440p one.",
        which: oplite::PANEL_SIZE_CHOICE,
        choices: &[("small", 1), ("medium", 0), ("large", 2)],
    },
];

/// The default's place among a row's choices.
fn default_of(row: &Row) -> usize {
    row.choices.iter().position(|c| c.1 == 0).unwrap_or(0)
}

/// The place of the choice kept for `row` (the default when none is kept, or what is kept is none of them).
fn kept(row: &Row, value: Option<&str>) -> usize {
    value.and_then(|v| row.choices.iter().position(|c| c.0 == v.trim())).unwrap_or_else(|| default_of(row))
}

/// At the start (`super::load`): the kept choices given to the overlay, with the switch on.
pub(super) fn start(settings: &Path) {
    if !oplite::on() {
        return;
    }
    let values = super::menu_values(settings);
    for row in &ROWS {
        let at = kept(row, values.get(row.key).map(String::as_str));
        oplite::set_theme(row.which, row.choices[at].1);
    }
}

/// Row `i`'s label and the value as kept, for the classic panel.
pub(super) fn text(s: &State, i: usize) -> (&'static str, &'static str) {
    let row = &ROWS[i];
    (row.label, row.choices[kept(row, menu::value(s, row.key).as_deref())].0)
}

/// Row `i`'s description, for the classic panel.
pub(super) fn about(i: usize) -> &'static str {
    ROWS[i].about
}

/// Row `i` set to its next choice: kept in the menu's own file and given to the overlay at once; the picture as the
/// background opens the shell's Open window first. The note for the panel.
pub(super) fn step(s: &mut State, i: usize) -> String {
    let row = &ROWS[i];
    let at = (kept(row, menu::value(s, row.key).as_deref()) + 1) % row.choices.len();
    let (name, index) = row.choices[at];
    menu::set_value(s, row.key, (at != default_of(row)).then_some(name));
    oplite::set_theme(row.which, index);
    println!("settings       menu: {} -> {name}", row.key);
    if row.which == oplite::BACKGROUND && index == oplite::PICTURE {
        return if pick_picture() {
            "Pick a picture in the window that opened.".to_owned()
        } else {
            "The Open window did not start: background.png beside larp.exe is used if it is there.".to_owned()
        };
    }
    format!("{}: {name}.", row.label)
}

// ---------------------------------------------------------------- the picture's Open window

/// While the Open window is open; and after it closed, until when every key must have been up (its Enter or Escape
/// may still be down when the game has the focus again).
static PICKING: AtomicBool = AtomicBool::new(false);
static RELEASE: Mutex<Option<Instant>> = Mutex::new(None);
const RELEASE_FOR: Duration = Duration::from_millis(300);

/// The menu's input (`super::menu::input_with_keys`): true while the Open window is open, and after it closed until
/// every key has been up a while; the menu and the title then get nothing. False with the switch off.
pub(super) fn swallow(anything: bool) -> bool {
    if !oplite::on() {
        return false;
    }
    if PICKING.load(Ordering::Acquire) {
        return true;
    }
    let mut until = RELEASE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(at) = *until else { return false };
    let now = Instant::now();
    if anything {
        *until = Some(now + RELEASE_FOR);
        true
    } else if now >= at {
        *until = None;
        false
    } else {
        true
    }
}

/// Opens the shell's Open window for a picture on a thread of its own; the picked file is handed to the overlay
/// (`oplite::set_background_file`), which reads it and draws the menu again. False if the thread did not start.
fn pick_picture() -> bool {
    if PICKING.swap(true, Ordering::AcqRel) {
        return true;
    }
    let owner = game_window();
    let spawned = std::thread::Builder::new().name("larp-oplite-open".into()).spawn(move || {
        let picked = std::panic::catch_unwind(|| open_window(owner)).unwrap_or_else(|_| Err("the Open window failed".to_owned()));
        match picked {
            Ok(Some(path)) => {
                println!("settings       menu: menu background -> {}", path.display());
                oplite::set_background_file(&path);
            }
            Ok(None) => {}
            Err(e) => println!("settings       menu: menu background not picked ({e})"),
        }
        *RELEASE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now() + RELEASE_FOR);
        PICKING.store(false, Ordering::Release);
    });
    if spawned.is_err() {
        PICKING.store(false, Ordering::Release);
        return false;
    }
    true
}

/// The window the Open window belongs to: the foreground window if it is ours (the menu was just used in it), else
/// none.
fn game_window() -> isize {
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    // SAFETY: plain queries; the handle is only passed on.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            return 0;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == GetCurrentProcessId() { hwnd as isize } else { 0 }
    }
}

/// The shell's Open window (`IFileOpenDialog`, as `super::share` opens it for the settings' import): the picture
/// chosen, none if cancelled.
fn open_window(owner: isize) -> Result<Option<PathBuf>, String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FileOpenDialog, IFileOpenDialog,
        SIGDN_FILESYSPATH,
    };
    use windows::core::{HRESULT, w};

    const ERROR_CANCELLED: u32 = 1223;
    // SAFETY: COM on a thread of its own, initialised and uninitialised here;
    // every interface is released before `CoUninitialize`.
    unsafe {
        let init = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        if init.is_err() {
            return Err(format!("COM did not start ({init:?})"));
        }
        let result = (|| -> windows::core::Result<Option<PathBuf>> {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            let options = dialog.GetOptions()?;
            dialog.SetOptions(options | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_FILEMUSTEXIST | FOS_NOCHANGEDIR)?;
            dialog.SetTitle(w!("Pick a menu background"))?;
            let types = [
                COMDLG_FILTERSPEC { pszName: w!("Pictures"), pszSpec: w!("*.png;*.jpg;*.jpeg;*.bmp;*.gif;*.webp") },
                COMDLG_FILTERSPEC { pszName: w!("All files"), pszSpec: w!("*.*") },
            ];
            dialog.SetFileTypes(&types)?;
            let parent = (owner != 0).then(|| HWND(owner as *mut core::ffi::c_void));
            if let Err(e) = dialog.Show(parent) {
                if e.code() == HRESULT::from_win32(ERROR_CANCELLED) {
                    return Ok(None);
                }
                return Err(e);
            }
            let item = dialog.GetResult()?;
            let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let path = PathBuf::from(OsString::from_wide(name.as_wide()));
            CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
            Ok(Some(path))
        })();
        CoUninitialize();
        result.map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_has_its_default_and_reads_back_what_it_keeps() {
        for row in &ROWS {
            assert_eq!(row.choices.iter().filter(|c| c.1 == 0).count(), 1, "{}", row.key);
            for (n, (name, _)) in row.choices.iter().enumerate() {
                assert_eq!(kept(row, Some(name)), n, "{}", row.key);
            }
            assert_eq!(kept(row, Some("nonsense")), default_of(row));
            assert_eq!(kept(row, None), default_of(row));
        }
    }
}
