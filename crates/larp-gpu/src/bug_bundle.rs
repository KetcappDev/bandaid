//! The bug bundle (Ctrl+F12, or the Quick panel's button; never in a bench run): the next frame as shown,
//! the logs' tails, the configs, the newest save and the spawn spot's files, scrubbed of the player's names
//! and zipped to `bug-reports/bug-repro-<UTC date>-<time>.zip` on a thread of its own.
//!
//! The present only reads the frame back and hands the buffer over; the picture is mapped, tone mapped
//! and encoded here. A frame that never comes (60 presents, or [`WATCHDOG`] of wall time) leaves a
//! `screenshot_unavailable.txt` in its place.

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use larp_ingame_ui::bundle::{BundleNotice, COOLDOWN_S, FOLDER, Gate};
use larp_ingame_ui::settings::SettingId;
use windows::Win32::Graphics::Direct3D12::{D3D12_PLACED_SUBRESOURCE_FOOTPRINT, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;

const MAX_ZIP: usize = 16 << 20;
const SUMMARY_ROOM: usize = 256 << 10;
const MARKER_ROOM: usize = 4 << 10;
const MAX_LOG: u64 = 2 << 20;
const MAX_CONFIG: u64 = 1 << 20;
const MAX_SAVE: u64 = 8 << 20;
const COMPANION: u64 = 128 << 10;
const MAX_SPAWN: u64 = 512 << 10;
const SHOT_WIDTH: usize = 1920;
const PRESENTS: u32 = 60;
/// The longest a bundle waits for its frame before saving without it.
pub const WATCHDOG: Duration = Duration::from_secs(5);
const LATE_FRAME: Duration = Duration::from_secs(1);
const SAVE_USER: &str = "0009000000000001";
const GENERIC_NAMES: [&str; 13] =
    ["user", "admin", "root", "test", "game", "play", "larp", "guest", "owner", "home", "data", "logs", "temp"];
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;

pub(crate) static ARM: Arm = Arm::new();
static BUSY: AtomicBool = AtomicBool::new(false);
static GATE: Mutex<Gate> = Mutex::new(Gate::new());
static NOTICE: Mutex<Option<BundleNotice>> = Mutex::new(None);
static SETTINGS_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
static GPU: Mutex<Option<String>> = Mutex::new(None);
static COMMIT: OnceLock<&'static str> = OnceLock::new();
static SAVE_GUARD: OnceLock<fn(&mut dyn FnMut())> = OnceLock::new();

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's settings file; the saves are in the folder beside it.
pub fn set_settings_file(path: PathBuf) {
    *lock(&SETTINGS_FILE) = Some(path);
}

/// Runs a closure while no save is being written: the newest save is read under it.
pub fn set_save_guard(guard: fn(&mut dyn FnMut())) {
    let _ = SAVE_GUARD.set(guard);
}

/// The source commit this build was made from, for the summary.
pub fn set_commit(commit: &'static str) {
    let _ = COMMIT.set(commit);
}

pub(crate) fn note_gpu(name: &str, vram_mb: usize) {
    *lock(&GPU) = Some(format!("{name} ({vram_mb} MB)"));
}

/// Asks for a bug bundle. `false` when refused: in a bench run, while one is being made, or within
/// [`COOLDOWN_S`] seconds of the last.
#[cold]
#[inline(never)]
pub fn request() -> bool {
    let vars = std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()));
    let busy = BUSY.load(Acquire);
    if !admitted(&mut lock(&GATE), crate::overlay::ingame::now(), crate::overlay::ingame::bench(), vars, busy) {
        tracing::info!("bug bundle: not taken (a bench run, one being made, or within {COOLDOWN_S} s of the last)");
        return false;
    }
    start()
}

/// How the bundle asked for last ended, once; `None` while it is still being made.
pub fn take_notice() -> Option<BundleNotice> {
    lock(&NOTICE).take()
}

fn admitted(
    gate: &mut Gate,
    t: f64,
    installed_bench: bool,
    vars: impl IntoIterator<Item = (String, String)>,
    busy: bool,
) -> bool {
    let bench = installed_bench || crate::overlay::ingame::bench_mode(vars);
    gate.admit(t, bench, busy)
}

#[cold]
#[inline(never)]
fn start() -> bool {
    BUSY.store(true, Release);
    *lock(&NOTICE) = None;
    let (tx, rx) = sync_channel(1);
    let request = ARM.arm(tx);
    let spawned = std::thread::Builder::new().name("larp-bug-bundle".into()).spawn(move || {
        let notice = make(request, &rx);
        *lock(&NOTICE) = Some(notice);
        BUSY.store(false, Release);
    });
    if let Err(e) = spawned {
        ARM.disarm();
        BUSY.store(false, Release);
        tracing::warn!(error = %e, "bug bundle: not taken; no thread for it");
        return false;
    }
    tracing::info!("bug bundle: capturing");
    true
}

/// Hands the frame read back at a present that decided for request `request` to that request, while it
/// still waits.
#[cold]
#[inline(never)]
pub(crate) fn take_frame(request: u64, buffer: &ID3D12Resource, footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT) {
    ARM.deliver(request, footprint.Footprint.Format, || {
        let (paper, peak) = crate::hdrshot::active_hdr_nits();
        Shot::Frame { buffer: buffer.clone(), footprint: *footprint, paper, peak }
    });
}

enum Shot {
    Frame { buffer: ID3D12Resource, footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT, paper: f32, peak: f32 },
    Missing(String),
}

pub(crate) struct Arm {
    pub(crate) armed: AtomicBool,
    waited: AtomicU32,
    requests: AtomicU64,
    shot: Mutex<Option<(u64, SyncSender<Shot>)>>,
}

impl Arm {
    const fn new() -> Self {
        Self { armed: AtomicBool::new(false), waited: AtomicU32::new(0), requests: AtomicU64::new(0), shot: Mutex::new(None) }
    }

    /// Arms for a new request and gives its number: never 0, never one given before.
    #[cold]
    #[inline(never)]
    fn arm(&self, tx: SyncSender<Shot>) -> u64 {
        let request = self.requests.fetch_add(1, Relaxed) + 1;
        let mut shot = lock(&self.shot);
        *shot = Some((request, tx));
        self.waited.store(0, Relaxed);
        self.armed.store(true, Release);
        request
    }

    #[cold]
    #[inline(never)]
    fn disarm(&self) {
        let mut shot = lock(&self.shot);
        self.armed.store(false, Release);
        shot.take();
    }

    /// The request this present reads its frame back for, counted against its 60; 0 for none.
    pub(crate) fn wants(&self) -> u64 {
        if self.armed.load(Acquire) { self.counted() } else { 0 }
    }

    #[cold]
    #[inline(never)]
    fn deliver(&self, request: u64, format: DXGI_FORMAT, frame: impl FnOnce() -> Shot) {
        if crate::hdrshot::readable(format) {
            self.hand(request, frame);
        } else {
            self.hand(request, || Shot::Missing(format!("the frame's format ({}) is not one read", format.0)));
        }
    }

    #[cold]
    #[inline(never)]
    fn counted(&self) -> u64 {
        let armed = lock(&self.shot);
        let Some(request) = armed.as_ref().map(|(r, _)| *r) else { return 0 };
        if self.waited.fetch_add(1, Relaxed) < PRESENTS {
            return request;
        }
        drop(armed);
        self.give_up(request, format!("no frame was read back in {PRESENTS} presents"));
        0
    }

    /// Hands `request` its shot and disarms, only while `request` is the one armed: a frame decided for
    /// an earlier request never reaches a later one.
    #[cold]
    #[inline(never)]
    fn hand(&self, request: u64, shot: impl FnOnce() -> Shot) {
        let mut armed = lock(&self.shot);
        if armed.as_ref().is_none_or(|(r, _)| *r != request) {
            return;
        }
        self.armed.store(false, Release);
        if let Some((_, tx)) = armed.take() {
            drop(armed);
            let _ = tx.try_send(shot());
        }
    }

    #[cold]
    #[inline(never)]
    fn give_up(&self, request: u64, why: String) {
        self.hand(request, || Shot::Missing(why));
    }
}

fn wait_for_shot(arm: &Arm, request: u64, rx: &Receiver<Shot>, patience: Duration) -> Shot {
    if let Ok(shot) = rx.recv_timeout(patience) {
        return shot;
    }
    arm.give_up(request, format!("no frame was presented in {} s", patience.as_secs()));
    rx.recv_timeout(LATE_FRAME).unwrap_or_else(|_| Shot::Missing("no frame was presented".into()))
}

/// A frame's picture: the size saved, the size read and the PNG.
struct Picture {
    size: (u32, u32),
    from: (u32, u32),
    png: Vec<u8>,
}

fn picture(shot: Shot) -> Result<Picture, String> {
    let Shot::Frame { buffer, footprint, paper, peak } = shot else {
        let Shot::Missing(why) = shot else { unreachable!() };
        return Err(why);
    };
    let f = footprint.Footprint;
    let (w, h, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
    if w == 0 || h == 0 || pitch < w * 4 {
        return Err(format!("the frame read back was {w} x {h}"));
    }
    let mut data = std::ptr::null_mut();
    let rgb = unsafe {
        buffer.Map(0, None, Some(&mut data)).map_err(|e| format!("the frame could not be mapped ({e})"))?;
        let rows = std::slice::from_raw_parts(data.cast::<u8>().add(footprint.Offset as usize), pitch * (h - 1) + w * 4);
        let rgb = crate::hdrshot::sdr_picture(rows, w, h, pitch, f.Format, paper, peak, SHOT_WIDTH);
        buffer.Unmap(0, None);
        rgb
    };
    let (sw, sh, rgb) = rgb.ok_or_else(|| format!("the frame's format ({}) is not one read", f.Format.0))?;
    Ok(Picture { size: (sw, sh), from: (f.Width, f.Height), png: crate::capture::png_bytes(sw, sh, &rgb) })
}

fn make(request: u64, rx: &Receiver<Shot>) -> BundleNotice {
    let shot = wait_for_shot(&ARM, request, rx, WATCHDOG);
    let env = |k: &str| std::env::var_os(k).map(|v| v.to_string_lossy().into_owned());
    let look: &Look = &on_disk;
    let places = Places::find(&env, look);
    let scrub = Scrub::from_env(&env);
    let when = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut zip = Zip::new(MAX_ZIP - SUMMARY_ROOM - MARKER_ROOM);
    let shot = picture(shot);
    collect(&mut zip, &places, &scrub, shot.as_ref(), look);
    let mut vars: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .filter(|(k, _)| k.starts_with("LARP_"))
        .collect();
    vars.sort();
    let summary = fitted_summary(&zip, vars.len(), |kept| summary(when, &shot, &vars[..kept], vars.len(), &scrub, &zip));
    zip.put_first(summary);
    let bytes = zip.finish(when);
    let written = if bytes.len() > MAX_ZIP {
        Err(std::io::Error::other("the bundle passed its cap"))
    } else {
        write_atomic(&places.out, when, &bytes, look)
    };
    match written {
        Ok(path) => {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            tracing::info!(file = %name, "bug bundle: saved");
            let notice = BundleNotice::saved(&name);
            if places.default_out { notice } else { notice.outside_default() }
        }
        Err(e) => {
            tracing::warn!(error = %e, "bug bundle: not saved");
            BundleNotice::failed()
        }
    }
}

fn collect(zip: &mut Zip, places: &Places, scrub: &Scrub, shot: Result<&Picture, &String>, look: &Look) {
    match shot {
        Ok(p) => {
            if !zip.add("screenshot.png", &p.png) {
                let why = format!(
                    "The screenshot ({} x {}) was left out: the bundle would pass {} MiB.\r\n",
                    p.size.0,
                    p.size.1,
                    MAX_ZIP >> 20
                );
                zip.add("screenshot_omitted.txt", why.as_bytes());
            }
        }
        Err(why) => {
            zip.add("screenshot_unavailable.txt", format!("No screenshot: {why}.\r\n").as_bytes());
        }
    }
    let mut taken: Vec<PathBuf> = Vec::new();
    for (name, candidates) in places.logs(look) {
        let mut why = Some("none found".to_owned());
        for path in candidates {
            if taken.iter().any(|t| same_file(t, &path)) {
                why = Some("the same file as a log above".into());
                break;
            }
            match text_of(&path, MAX_LOG, look) {
                Ok(text) => {
                    zip.add(name, scrub.text(&text).as_bytes());
                    taken.push(path);
                    why = None;
                    break;
                }
                Err(e) => why = Some(format!("not read ({e})")),
            }
        }
        if let Some(why) = why {
            zip.note(format!("{name}: {why}"));
        }
    }
    for (name, path) in [
        ("config/options.ini", places.beside_root("options.ini", look)),
        ("config/env.ini", places.beside_root("env.ini", look)),
        ("config/settings.ini", places.settings.clone().filter(|p| is_file(p, look))),
    ] {
        match path {
            Some(path) => zip.add_text(name, &path, MAX_CONFIG, scrub, look),
            None => zip.note(format!("{name}: none found")),
        }
    }
    match spawn_spot_file(places.spawn_spot.clone(), &places.root, &places.exe_dir, look) {
        Some(json) => {
            zip.add_text("state/spawn_spot.json", &json, MAX_SPAWN, scrub, look);
            let log = json.with_file_name("spawn_spot.log");
            if is_file(&log, look) {
                zip.add_text("state/spawn_spot.log", &log, MAX_SPAWN, scrub, look);
            }
        }
        None => zip.note("state/spawn_spot.json: none found".into()),
    }
    let saves = places.settings.as_deref().and_then(Path::parent).map(|d| d.join("saves").join(SAVE_USER));
    let mut picked = Err(SaveSkip::NoneFound);
    let mut pick = || picked = saves.as_deref().map_or(Err(SaveSkip::NoneFound), |d| pick_save(d, scrub, look));
    match SAVE_GUARD.get() {
        Some(guard) => guard(&mut pick),
        None => pick(),
    }
    let skipped = match picked {
        Ok(files) => {
            let files: Vec<(String, Vec<u8>)> = files.into_iter().map(|(rel, bytes)| (format!("save/{rel}"), bytes)).collect();
            zip.add_all(&files).err().map(str::to_owned)
        }
        Err(skip) => Some(skip.reason()),
    };
    if let Some(why) = skipped {
        zip.add_marker("save/skipped.txt", format!("The newest save was left out: {why}.\r\n").as_bytes());
        zip.note(format!("save: skipped ({why})"));
    }
}

/// The summary as it fits beside the bundle's other files under 16 MiB: the `LARP_` variables cut, and
/// said so, until it does.
fn fitted_summary(zip: &Zip, vars: usize, build: impl Fn(usize) -> String) -> Entry {
    let mut kept = vars;
    loop {
        let entry = Entry::new("summary.txt", build(kept).as_bytes());
        if zip.size + entry.room() <= MAX_ZIP {
            return entry;
        }
        if kept == 0 {
            return Entry::new("summary.txt", b"Bug bundle\r\nThe summary was left out: the bundle would pass its cap.\r\n");
        }
        kept /= 2;
    }
}

/// The summary, scrubbed whole: `vars` the `LARP_` variables kept of `all`.
fn summary(
    when: u64,
    shot: &Result<Picture, String>,
    vars: &[(String, String)],
    all: usize,
    scrub: &Scrub,
    zip: &Zip,
) -> String {
    let mut s = String::new();
    let mut line = |text: String| {
        s.push_str(&text);
        s.push_str("\r\n");
    };
    let (y, mo, d, h, mi, se) = utc(when);
    line("Bug bundle".into());
    line(format!("Saved (UTC): {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{se:02}"));
    line(format!("Build: commit {} (crate {})", COMMIT.get().copied().unwrap_or("unknown"), env!("CARGO_PKG_VERSION")));
    line(format!("GPU: {}", lock(&GPU).clone().unwrap_or_else(|| "unknown".into())));
    match crate::overlay::ingame::bundle_view() {
        Some((settings, display, stats)) => {
            line(format!(
                "Output: {} x {}, {} Hz, HDR {}",
                display.width,
                display.height,
                display.refresh_hz,
                if display.hdr { "on" } else { "off" }
            ));
            line(format!(
                "Frame rate: {:.1} FPS, {:.2} ms a frame, 1% low {:.1} FPS",
                stats.fps, stats.frame_ms, stats.low1_fps
            ));
            line(String::new());
            line("Settings".into());
            for id in SettingId::ALL {
                line(format!("  {}: {}", id.spec().label, settings.label(id)));
            }
        }
        None => line("Output and settings: the in-game overlay is off this run (see config/settings.ini)".into()),
    }
    line(String::new());
    match shot {
        Ok(p) if zip.has("screenshot.png") => line(format!(
            "Screenshot: {} x {} (the frame was {} x {})",
            p.size.0, p.size.1, p.from.0, p.from.1
        )),
        Ok(p) => line(format!(
            "Screenshot: left out, the bundle would pass {} MiB (the frame was {} x {})",
            MAX_ZIP >> 20,
            p.from.0,
            p.from.1
        )),
        Err(why) => line(format!("Screenshot: none ({why})")),
    }
    line(String::new());
    line("LARP_ environment".into());
    for (k, v) in vars {
        line(format!("  {k}={v}"));
    }
    if all > vars.len() {
        line(format!("  {} more left out, the bundle would pass {} MiB", all - vars.len(), MAX_ZIP >> 20));
    }
    line(String::new());
    line("Contents".into());
    for name in zip.names() {
        line(format!("  {name}"));
    }
    for note in &zip.notes {
        line(format!("  {note}"));
    }
    scrub.text(&s)
}

/// Where a bundle's files are looked for and where it is saved.
struct Places {
    exe_dir: PathBuf,
    root: PathBuf,
    settings: Option<PathBuf>,
    out: PathBuf,
    default_out: bool,
    std_err: Option<PathBuf>,
    std_out: Option<PathBuf>,
    log_file: Option<PathBuf>,
    spawn_spot: Option<PathBuf>,
}

impl Places {
    fn find(env: &dyn Fn(&str) -> Option<String>, look: &Look) -> Self {
        let exe = std::env::current_exe().unwrap_or_default();
        let exe_dir = exe.parent().map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let root = exe_dir.parent().map_or_else(|| exe_dir.clone(), Path::to_path_buf);
        let settings = lock(&SETTINGS_FILE).clone().or_else(|| {
            let configured = larp_core::Config::load().ok().map(|c| c.data_dir);
            let explicit = env("LARP_DATA_DIR").filter(|v| !v.trim().is_empty()).map(PathBuf::from);
            let dirs: Vec<PathBuf> = [explicit, configured, Some(root.join("data"))].into_iter().flatten().collect();
            newest_title_settings(&dirs, look)
        });
        let out = out_dir(env("LARP_BUG_REPORTS"), &root);
        Self {
            default_out: out == root.join(FOLDER),
            exe_dir,
            settings,
            out,
            std_err: redirected(STD_ERROR),
            std_out: redirected(STD_OUTPUT),
            log_file: log_file(env("LARP_LOG_FILE")),
            spawn_spot: env("LARP_SPAWN_SPOT_FILE").map(PathBuf::from),
            root,
        }
    }

    /// Each log's files to try in turn, the first read taken: standard error where it is a file, its
    /// `LARP_LOG_FILE` copy, a play log found; then standard output where it is a file, a play log found;
    /// then the system log in the install root's `logs` folder and the executable's, each one that is there.
    fn logs(&self, look: &Look) -> [(&'static str, Vec<PathBuf>); 3] {
        let err = [self.std_err.clone(), self.log_file.clone(), self.log("play.log.err", look)];
        let out = [self.std_out.clone(), self.log("play.log", look)];
        let system = [&self.root, &self.exe_dir].map(|d| d.join("logs").join("system.log")).into_iter().filter(|p| look(p).is_ok());
        [
            ("logs/play.log.err", err.into_iter().flatten().collect()),
            ("logs/play.log", out.into_iter().flatten().collect()),
            ("logs/system.log", system.collect()),
        ]
    }

    fn log(&self, file: &str, look: &Look) -> Option<PathBuf> {
        [self.root.join("logs"), self.root.clone(), self.exe_dir.join("logs"), self.exe_dir.clone()]
            .into_iter()
            .map(|d| d.join(file))
            .find(|p| is_file(p, look))
    }

    fn beside_root(&self, file: &str, look: &Look) -> Option<PathBuf> {
        [self.root.join(file), self.exe_dir.join(file)].into_iter().find(|p| is_file(p, look))
    }
}

/// `LARP_LOG_FILE` as the log copies it: an absolute path, no `..`, outside the source tree.
fn log_file(value: Option<String>) -> Option<PathBuf> {
    value
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && !climbs(p) && larp_core::ensure_outside_repo(p).is_ok())
}

/// Whether two paths name one file.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
        _ => a.as_os_str().eq_ignore_ascii_case(b.as_os_str()),
    }
}

const STD_OUTPUT: u32 = -11i32 as u32;
const STD_ERROR: u32 = -12i32 as u32;

/// The file this process's standard output or error is written to, when it is one: where a launcher
/// that keeps the log put it.
#[cfg(windows)]
fn redirected(stream: u32) -> Option<PathBuf> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> isize;
        fn GetFileType(file: isize) -> u32;
        fn GetFinalPathNameByHandleW(file: isize, path: *mut u16, len: u32, flags: u32) -> u32;
    }
    const FILE_TYPE_DISK: u32 = 1;
    let mut path = vec![0u16; 2048];
    let len = unsafe {
        let file = GetStdHandle(stream);
        if file == 0 || file == -1 || GetFileType(file) != FILE_TYPE_DISK {
            return None;
        }
        GetFinalPathNameByHandleW(file, path.as_mut_ptr(), path.len() as u32, 0)
    } as usize;
    (len > 0 && len < path.len()).then(|| PathBuf::from(String::from_utf16_lossy(&path[..len])))
}

#[cfg(not(windows))]
fn redirected(_: u32) -> Option<PathBuf> {
    None
}

/// `LARP_BUG_REPORTS` when set, else `<install root>/bug-reports`.
fn out_dir(explicit: Option<String>, root: &Path) -> PathBuf {
    explicit
        .filter(|v| !v.trim().is_empty())
        .map(PathBuf::from)
        .filter(|p| !climbs(p))
        .unwrap_or_else(|| root.join(FOLDER))
}

/// Whether `path` has a `..` in it: never followed out of where it was given.
fn climbs(path: &Path) -> bool {
    path.components().any(|c| matches!(c, Component::ParentDir))
}

/// What a bundle needs to know of a path, as `symlink_metadata` sees it.
#[derive(Clone, Copy, Debug)]
struct Kind {
    link: bool,
    dir: bool,
    file: bool,
    len: u64,
    modified: SystemTime,
}

/// How the bundle looks at a path; a test marks folders as links through it.
type Look = dyn Fn(&Path) -> std::io::Result<Kind>;

fn on_disk(path: &Path) -> std::io::Result<Kind> {
    let meta = std::fs::symlink_metadata(path)?;
    Ok(Kind {
        link: refused(&meta),
        dir: meta.is_dir(),
        file: meta.is_file(),
        len: meta.len(),
        modified: meta.modified().unwrap_or(UNIX_EPOCH),
    })
}

/// Whether `path` and every folder above it are plain: no `..`, no link or other reparse point.
fn plain(path: &Path, look: &Look) -> bool {
    !climbs(path) && path.ancestors().filter(|a| !a.as_os_str().is_empty()).all(|a| look(a).is_ok_and(|k| !k.link))
}

fn is_file(path: &Path, look: &Look) -> bool {
    look(path).is_ok_and(|k| k.file && !k.link)
}

/// The plain folders in `dir`, when `dir` is plain itself.
fn plain_dirs(dir: &Path, look: &Look) -> Vec<PathBuf> {
    if !plain(dir, look) {
        return Vec::new();
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten().map(|e| e.path()).filter(|p| look(p).is_ok_and(|k| k.dir && !k.link)).collect()
}

/// `path` opened to read, when it and every folder above it are plain and it is a file; read through
/// this handle, never by its path again.
fn open_plain(path: &Path, look: &Look) -> std::io::Result<File> {
    if !plain(path, look) {
        return Err(std::io::Error::other("behind a link, a reparse point or a `..`"));
    }
    let file = open_unfollowed(path)?;
    let meta = file.metadata()?;
    if refused(&meta) || !meta.is_file() {
        return Err(std::io::Error::other("a link or not a file"));
    }
    Ok(file)
}

#[cfg(windows)]
fn open_unfollowed(path: &Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    File::options().read(true).custom_flags(FILE_FLAG_OPEN_REPARSE_POINT).open(path)
}

#[cfg(not(windows))]
fn open_unfollowed(path: &Path) -> std::io::Result<File> {
    File::open(path)
}

/// Whether `name` is a title's data folder: eight hex digits.
fn title_dir_name(name: &str) -> bool {
    name.len() == 8 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The settings file of the title last played among `dirs`' title folders.
fn newest_title_settings(dirs: &[PathBuf], look: &Look) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for sub in dirs.iter().flat_map(|d| plain_dirs(d, look)) {
        if !sub.file_name().is_some_and(|n| title_dir_name(&n.to_string_lossy())) {
            continue;
        }
        let file = sub.join("settings.ini");
        let at = [file.clone(), sub.join("saves")].iter().filter_map(|p| look(p).ok()).map(|k| k.modified).max();
        if let Some(at) = at
            && best.as_ref().is_none_or(|(b, _)| at > *b)
        {
            best = Some((at, file));
        }
    }
    best.map(|(_, p)| p)
}

/// The spawn spot's file: `LARP_SPAWN_SPOT_FILE`, else `mods/spawn_spot.json` under the install root or
/// beside the executable.
fn spawn_spot_file(explicit: Option<PathBuf>, root: &Path, exe_dir: &Path, look: &Look) -> Option<PathBuf> {
    explicit
        .filter(|p| !p.as_os_str().is_empty() && !climbs(p))
        .into_iter()
        .chain([root.join("mods").join("spawn_spot.json"), exe_dir.join("mods").join("spawn_spot.json")])
        .find(|p| is_file(p, look))
}

/// Why the newest save was left out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveSkip {
    NoneFound,
    TooLarge,
    Privacy,
    Unreadable,
    Manifest(ErrorKind),
}

impl SaveSkip {
    fn reason(self) -> String {
        match self {
            SaveSkip::NoneFound => "none found".into(),
            SaveSkip::TooLarge => "too large".into(),
            SaveSkip::Privacy => "privacy filter".into(),
            SaveSkip::Unreadable => "it could not be read whole".into(),
            SaveSkip::Manifest(kind) => format!("its manifest could not be read ({kind})"),
        }
    }
}

const MANIFEST: &str = "manifest";

/// A save version's files: each path inside the bundle's save folder, `/` between parts, and its bytes.
type Snapshot = Vec<(String, Vec<u8>)>;

/// A container's newest complete committed version, with the configuration folder it is in and its size.
struct Committed {
    config: PathBuf,
    at: SystemTime,
    dir: PathBuf,
    files: Vec<String>,
    size: u64,
}

/// The save under `user` (`<configuration>/<container>/v<N>`) as the game loads it: in the configuration
/// holding the newest complete committed version, every container's version of 128 KiB or less and the
/// newest one over that. Each is its manifest and every blob it names, read whole, and all are taken
/// together or not at all: never over 8 MiB together or when any of them names the player. Only read: a
/// `v<N>.new` being written, a deleted container and older versions stay as they are. A manifest that
/// could not be read is the reason given when no save is.
fn pick_save(user: &Path, scrub: &Scrub, look: &Look) -> Result<Snapshot, SaveSkip> {
    let mut found = Vec::new();
    let mut failed = None;
    for config in plain_dirs(user, look) {
        for container in containers(&config, look) {
            match committed(&container, look) {
                Ok(Some((at, dir, files, size))) => found.push(Committed { config: config.clone(), at, dir, files, size }),
                Ok(None) => {}
                Err(skip) => failed = failed.or(Some(skip)),
            }
        }
    }
    let active = found.iter().max_by_key(|c| c.at).map(|c| c.config.clone()).ok_or(failed.unwrap_or(SaveSkip::NoneFound))?;
    found.retain(|c| c.config == active);
    let main = found.iter().filter(|c| c.size > COMPANION).max_by_key(|c| c.at).map(|c| c.dir.clone());
    found.retain(|c| c.size <= COMPANION || main.as_ref() == Some(&c.dir));
    found.sort_by(|a, b| a.dir.cmp(&b.dir));
    if found.iter().map(|c| c.size).sum::<u64>() > MAX_SAVE {
        return Err(SaveSkip::TooLarge);
    }
    let mut names = Vec::new();
    for c in &found {
        let rel = c.dir.strip_prefix(user).ok().filter(|r| safe_rel(r)).ok_or(SaveSkip::NoneFound)?;
        let rel = rel.components().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/");
        names.extend(c.files.iter().map(|f| (format!("{rel}/{f}"), c.dir.join(f))));
    }
    if names.iter().any(|(n, _)| scrub.text(n) != *n) {
        return Err(SaveSkip::Privacy);
    }
    let mut out = Vec::with_capacity(names.len());
    let mut total = 0;
    for (name, path) in names {
        let mut bytes = Vec::new();
        let f = open_plain(&path, look).map_err(|_| SaveSkip::Unreadable)?;
        f.take(MAX_SAVE + 1).read_to_end(&mut bytes).map_err(|_| SaveSkip::Unreadable)?;
        total += bytes.len() as u64;
        if total > MAX_SAVE {
            return Err(SaveSkip::TooLarge);
        }
        if scrub.binary_hit(&bytes) {
            return Err(SaveSkip::Privacy);
        }
        out.push((name, bytes));
    }
    Ok(out)
}

/// The containers in a configuration folder: never a deleted one (`.gone`), which is left as it is.
fn containers(config: &Path, look: &Look) -> Vec<PathBuf> {
    let mut dirs = plain_dirs(config, look);
    dirs.retain(|d| d.extension().is_none_or(|e| !e.eq_ignore_ascii_case("gone")));
    dirs
}

/// The folder a container named `name` is kept in: the name with every byte but letters, digits, `-` and
/// `_` as `%XX`, cut to 100, then `~` and the name's 64-bit FNV-1a in 16 hex digits.
fn container_folder(name: &str) -> String {
    let hash = name.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
    let mut readable: String = name
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect();
    readable.truncate(100);
    format!("{readable}~{hash:016x}")
}

/// A container's newest complete committed version: a `v<N>` folder (never `v<N>.new`) whose manifest
/// reads, names the container this folder is for (any case) and whose every blob it names is a file
/// there. Its newest time, its folder, its files and their total size from the same lookups; a manifest
/// there but unreadable is an error.
fn committed(container: &Path, look: &Look) -> Result<Option<(SystemTime, PathBuf, Vec<String>, u64)>, SaveSkip> {
    let mut versions: Vec<(u64, PathBuf)> = plain_dirs(container, look)
        .into_iter()
        .filter_map(|d| Some((version_number(&d.file_name()?.to_string_lossy())?, d)))
        .collect();
    versions.sort_unstable_by_key(|v| std::cmp::Reverse(v.0));
    let folder = container.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for (_, dir) in versions {
        let manifest = match read_manifest(&dir.join(MANIFEST), look) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(SaveSkip::Manifest(e.kind())),
        };
        let Some(names) = manifest_names(&manifest) else { continue };
        if !container_folder(&names[0]).eq_ignore_ascii_case(&folder) {
            continue;
        }
        let files: Vec<String> = std::iter::once(MANIFEST.to_owned()).chain((0..names.len() - 2).map(|i| i.to_string())).collect();
        let kinds: Option<Vec<Kind>> = files.iter().map(|f| look(&dir.join(f)).ok().filter(|k| k.file && !k.link)).collect();
        let Some(kinds) = kinds else { continue };
        let size = kinds.iter().try_fold(0u64, |total, k| total.checked_add(k.len));
        if let (Some(at), Some(size)) = (kinds.iter().map(|k| k.modified).max(), size) {
            return Ok(Some((at, dir, files, size)));
        }
    }
    Ok(None)
}

fn read_manifest(path: &Path, look: &Look) -> std::io::Result<Vec<u8>> {
    look(path)?;
    let mut bytes = Vec::new();
    open_plain(path, look)?.take(MAX_SAVE).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// `v<N>`'s number: no sign, no leading zero.
fn version_number(name: &str) -> Option<u64> {
    let digits = name.strip_prefix('v')?;
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// A manifest's strings, each a u32 length (LE) and its UTF-8: the container's name, its display name,
/// then each blob's name.
fn manifest_names(bytes: &[u8]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while !rest.is_empty() {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let len = u32::from_le_bytes(*len) as usize;
        out.push(String::from_utf8(tail.get(..len)?.to_vec()).ok()?);
        rest = &tail[len..];
    }
    (out.len() >= 2).then_some(out)
}

fn refused(meta: &std::fs::Metadata) -> bool {
    refused_kind(meta.file_type().is_symlink(), attributes(meta))
}

/// Whether a file is never read: a link or any other reparse point.
fn refused_kind(symlink: bool, attributes: u32) -> bool {
    symlink || attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(windows)]
fn attributes(meta: &std::fs::Metadata) -> u32 {
    std::os::windows::fs::MetadataExt::file_attributes(meta)
}

#[cfg(not(windows))]
fn attributes(_: &std::fs::Metadata) -> u32 {
    0
}

/// Whether `rel` stays inside the folder it is relative to.
fn safe_rel(rel: &Path) -> bool {
    rel.components().all(|c| matches!(c, Component::Normal(_))) && rel.components().next().is_some()
}

/// The last `cap` bytes of a text file as text (UTF-8, or UTF-16 with its byte order mark), from the
/// first whole line when cut.
fn read_tail(mut f: File, cap: u64) -> std::io::Result<String> {
    let len = f.metadata()?.len();
    let mut head = [0u8; 2];
    let bom = if len >= 2 && f.read_exact(&mut head).is_ok() { head } else { [0, 0] };
    let utf16 = matches!(bom, [0xFF, 0xFE] | [0xFE, 0xFF]);
    let mut start = len.saturating_sub(cap);
    if utf16 {
        start = (start.max(2) + 1) & !1;
    }
    f.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::with_capacity((len - start) as usize);
    f.take(len - start).read_to_end(&mut bytes)?;
    let text = match bom {
        [0xFF, 0xFE] => String::from_utf16_lossy(&bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()),
        [0xFE, 0xFF] => String::from_utf16_lossy(&bytes.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect::<Vec<_>>()),
        _ => String::from_utf8_lossy(bytes.strip_prefix(b"\xEF\xBB\xBF".as_slice()).unwrap_or(&bytes)).into_owned(),
    };
    let cut = start > if utf16 { 2 } else { 0 };
    Ok(match (cut, text.find('\n')) {
        (true, Some(nl)) => text[nl + 1..].to_owned(),
        _ => text,
    })
}

/// Takes the player's names out of text: the profile folder, any user folder's name, the computer's
/// name, and the account name where it is distinctive enough to find.
struct Scrub {
    homes: Vec<String>,
    host: Option<String>,
    canary: Option<String>,
}

impl Scrub {
    fn from_env(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let mut homes: Vec<String> = Vec::new();
        for key in ["USERPROFILE", "HOME", "HOMEPATH"] {
            let Some(v) = get(key).map(|v| v.trim().trim_end_matches(['\\', '/']).to_owned()) else { continue };
            if v.len() < 3 || bare_root(&v) {
                continue;
            }
            for form in [v.clone(), v.replace('\\', "/"), v.replace('/', "\\"), v.replace(['/', '\\'], "\\\\")] {
                if !homes.iter().any(|h| h.eq_ignore_ascii_case(&form)) {
                    homes.push(form);
                }
            }
        }
        homes.sort_by_key(|h| std::cmp::Reverse(h.len()));
        let host = get("COMPUTERNAME").map(|v| v.trim().to_owned()).filter(|v| v.len() >= 2);
        let canary = ["USERNAME", "USER"]
            .into_iter()
            .filter_map(get)
            .map(|v| v.trim().to_owned())
            .find(|v| canary_ok(v));
        Self { homes, host, canary }
    }

    fn text(&self, s: &str) -> String {
        let mut s = scrub_user_dirs(&replace_homes(s, &self.homes));
        if let Some(host) = &self.host {
            s = replace_ci(&s, host, "<HOST>");
        }
        if let Some(name) = &self.canary {
            s = replace_ci(&s, name, "<USER>");
        }
        s
    }

    /// Whether `bytes` hold the profile folder or the account name, as ASCII or UTF-16 LE, in any case.
    fn binary_hit(&self, bytes: &[u8]) -> bool {
        self.homes.iter().chain(&self.canary).any(|needle| {
            let ascii = needle.as_bytes().to_vec();
            let wide: Vec<u8> = needle.encode_utf16().flat_map(u16::to_le_bytes).collect();
            contains_ci(bytes, &ascii) || contains_ci(bytes, &wide)
        })
    }
}

/// Whether an account name is scrubbed wherever it shows: four characters or more and not a common word.
fn canary_ok(name: &str) -> bool {
    name.chars().count() >= 4 && !GENERIC_NAMES.iter().any(|g| g.eq_ignore_ascii_case(name))
}

fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w.eq_ignore_ascii_case(needle))
}

/// `hay` with every `needle` (ASCII letters in any case) replaced by `with`.
fn replace_ci(hay: &str, needle: &str, with: &str) -> String {
    if needle.is_empty() {
        return hay.to_owned();
    }
    if !needle.is_ascii() {
        return hay.replace(needle, with);
    }
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    let mut out = String::with_capacity(hay.len());
    let (mut i, mut copied) = (0, 0);
    while i + n.len() <= h.len() {
        if h[i..i + n.len()].eq_ignore_ascii_case(n) {
            out.push_str(&hay[copied..i]);
            out.push_str(with);
            i += n.len();
            copied = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&hay[copied..]);
    out
}

/// `hay` with every home (ASCII letters in any case) and the rest of the folder name it ends in replaced by
/// `<HOME>`, short of the next home on its line or a `;` that starts another path, and never a home of one
/// folder that only takes a `Users` or `home` folder.
fn replace_homes(hay: &str, homes: &[String]) -> String {
    let h = hay.as_bytes();
    let home_at = |at: usize| homes.iter().any(|home| matches_at(h, at, home.as_bytes()));
    let mut out = String::with_capacity(hay.len());
    let (mut i, mut copied) = (0, 0);
    while i < h.len() {
        let end = homes
            .iter()
            .filter(|home| matches_at(h, i, home.as_bytes()))
            .map(|home| (home, home_end(h, i + home.len(), &home_at)))
            .find(|(home, end)| !only_a_root(home, h, i, *end))
            .map(|(_, end)| end);
        let Some(end) = end else {
            i += 1;
            continue;
        };
        out.push_str(&hay[copied..i]);
        out.push_str("<HOME>");
        i = end;
        copied = end;
    }
    out.push_str(&hay[copied..]);
    out
}

fn matches_at(b: &[u8], at: usize, needle: &[u8]) -> bool {
    b.get(at..at + needle.len()).is_some_and(|w| w.eq_ignore_ascii_case(needle))
}

fn home_end(b: &[u8], from: usize, home_at: &dyn Fn(usize) -> bool) -> usize {
    let end = user_name_end(b, from);
    let path_after = |j: usize| {
        let next = (j + 1..b.len()).find(|&k| !matches!(b[k], b' ' | b'\t')).unwrap_or(b.len());
        home_at(next) || path_starts(b, next)
    };
    match (from..end).find(|&j| (b[j] == b';' && path_after(j)) || home_at(j)) {
        Some(stop) => (from..stop).rev().find(|&j| !b[j].is_ascii_whitespace()).map_or(from, |j| j + 1),
        None => end,
    }
}

fn path_starts(b: &[u8], at: usize) -> bool {
    let drive = b.get(at).is_some_and(u8::is_ascii_alphabetic) && b.get(at + 1) == Some(&b':');
    b.get(if drive { at + 2 } else { at }).is_some_and(|&c| is_sep(c))
}

fn only_a_root(home: &str, b: &[u8], start: usize, end: usize) -> bool {
    let folder = (start..end).rev().find(|&j| is_sep(b[j])).map_or(start, |j| j + 1);
    folder_names(home).count() == 1 && std::str::from_utf8(&b[folder..end]).is_ok_and(root_folder)
}

fn root_folder(name: &str) -> bool {
    ["users", "home"].iter().any(|root| name.eq_ignore_ascii_case(root))
}

fn folder_names(path: &str) -> impl Iterator<Item = &str> {
    let rest = path.strip_prefix(|c: char| c.is_ascii_alphabetic()).and_then(|r| r.strip_prefix(':')).unwrap_or(path);
    rest.split(['\\', '/']).filter(|f| !f.is_empty())
}

fn bare_root(path: &str) -> bool {
    let mut folders = folder_names(path);
    folders.next().is_some_and(root_folder) && folders.next().is_none()
}

fn is_sep(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// After a separator at `i`: the end of a `Users` or `home` folder and the separators after it.
fn user_folder_end(b: &[u8], i: usize) -> Option<usize> {
    let mut j = i;
    while j < b.len() && is_sep(b[j]) {
        j += 1;
    }
    for word in [b"users".as_slice(), b"home".as_slice()] {
        let mut k = j + word.len();
        if k < b.len() && b[j..k].eq_ignore_ascii_case(word) && is_sep(b[k]) {
            while k < b.len() && is_sep(b[k]) {
                k += 1;
            }
            return Some(k);
        }
    }
    None
}

/// Where the folder name starting at `start` ends: at the next separator on its line, apostrophes,
/// commas and spaces taken with it; for the path's last folder, at the line's end, a double quote or the
/// text's end, never sooner, so a name's own punctuation never leaves part of it showing.
fn user_name_end(b: &[u8], start: usize) -> usize {
    let end = (start..b.len()).find(|&j| is_sep(b[j]) || matches!(b[j], b'\r' | b'\n' | b'"' | 0)).unwrap_or(b.len());
    if end < b.len() && is_sep(b[end]) {
        return end;
    }
    (start..end).rev().find(|&j| !b[j].is_ascii_whitespace()).map_or(start, |j| j + 1)
}

/// Every folder name just inside a `Users` or `home` folder, either slash and any case, as `<USER>`.
fn scrub_user_dirs(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let (mut i, mut copied) = (0, 0);
    while i < b.len() {
        if is_sep(b[i])
            && let Some(start) = user_folder_end(b, i)
        {
            let end = user_name_end(b, start);
            if end > start && &s[start..end] != "<USER>" {
                out.push_str(&s[copied..start]);
                out.push_str("<USER>");
                copied = end;
                i = end;
                continue;
            }
            i = start.max(i + 1);
            continue;
        }
        i += 1;
    }
    out.push_str(&s[copied..]);
    out
}

/// A zip being put together: each file deflated (or stored where that is smaller), under a size cap.
struct Zip {
    entries: Vec<Entry>,
    notes: Vec<String>,
    size: usize,
    cap: usize,
}

struct Entry {
    name: String,
    method: u16,
    crc: u32,
    raw_len: u32,
    data: Vec<u8>,
}

impl Entry {
    fn new(name: &str, raw: &[u8]) -> Self {
        let mut out = vec![0u8; zlib_rs::compress_bound(raw.len()) + 64];
        let config = zlib_rs::DeflateConfig {
            level: 6,
            method: zlib_rs::Method::Deflated,
            window_bits: -15,
            mem_level: 8,
            strategy: zlib_rs::Strategy::Default,
        };
        let (deflated, rc) = zlib_rs::compress_slice(&mut out, raw, config);
        let (method, data) = if rc == zlib_rs::ReturnCode::Ok && deflated.len() < raw.len() {
            (8, deflated.to_vec())
        } else {
            (0, raw.to_vec())
        };
        Self { name: name.to_owned(), method, crc: zlib_rs::crc32::crc32(0, raw), raw_len: raw.len() as u32, data }
    }

    fn room(&self) -> usize {
        30 + 46 + 2 * self.name.len() + self.data.len()
    }
}

impl Zip {
    fn new(cap: usize) -> Self {
        Self { entries: Vec::new(), notes: Vec::new(), size: 22, cap }
    }

    fn add(&mut self, name: &str, raw: &[u8]) -> bool {
        if !countable(self.entries.len(), 1) {
            self.note(format!("{name}: left out, the bundle already lists as many files as a zip can"));
            return false;
        }
        let entry = Entry::new(name, raw);
        if self.size + entry.room() > self.cap {
            self.note(format!("{name}: left out, the bundle would pass {} MiB", MAX_ZIP >> 20));
            return false;
        }
        self.size += entry.room();
        self.entries.push(entry);
        true
    }

    /// Every file or none: `files` together under the cap and the count a zip lists, else why not.
    fn add_all(&mut self, files: &[(String, Vec<u8>)]) -> Result<(), &'static str> {
        if !countable(self.entries.len(), files.len()) {
            return Err("it has more files than a zip lists");
        }
        let entries: Vec<Entry> = files.iter().map(|(name, raw)| Entry::new(name, raw)).collect();
        let room: usize = entries.iter().map(Entry::room).sum();
        if self.size + room > self.cap {
            return Err("the bundle would pass its 16 MiB");
        }
        self.size += room;
        self.entries.extend(entries);
        Ok(())
    }

    /// A marker in the room kept back for one beyond the cap, so it is never left out.
    fn add_marker(&mut self, name: &str, raw: &[u8]) -> bool {
        self.cap += MARKER_ROOM;
        let added = self.add(name, raw);
        self.cap -= MARKER_ROOM;
        added
    }

    fn has(&self, name: &str) -> bool {
        self.entries.iter().any(|e| e.name == name)
    }

    fn add_text(&mut self, name: &str, path: &Path, cap: u64, scrub: &Scrub, look: &Look) {
        match text_of(path, cap, look) {
            Ok(text) => {
                self.add(name, scrub.text(&text).as_bytes());
            }
            Err(e) => self.note(format!("{name}: not read ({e})")),
        }
    }

    fn put_first(&mut self, entry: Entry) {
        self.size += entry.room();
        self.entries.insert(0, entry);
    }

    fn note(&mut self, note: String) {
        self.notes.push(note);
    }

    fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }

    fn finish(&self, when: u64) -> Vec<u8> {
        let (time, date) = dos_time(when);
        let mut out = Vec::with_capacity(self.size);
        let mut central = Vec::new();
        for e in &self.entries {
            let offset = out.len() as u32;
            let fixed = |v: &mut Vec<u8>| {
                v.extend_from_slice(&20u16.to_le_bytes());
                v.extend_from_slice(&(1u16 << 11).to_le_bytes());
                v.extend_from_slice(&e.method.to_le_bytes());
                v.extend_from_slice(&time.to_le_bytes());
                v.extend_from_slice(&date.to_le_bytes());
                v.extend_from_slice(&e.crc.to_le_bytes());
                v.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
                v.extend_from_slice(&e.raw_len.to_le_bytes());
                v.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
                v.extend_from_slice(&0u16.to_le_bytes());
            };
            out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            fixed(&mut out);
            out.extend_from_slice(e.name.as_bytes());
            out.extend_from_slice(&e.data);
            central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            central.extend_from_slice(&20u16.to_le_bytes());
            fixed(&mut central);
            central.extend_from_slice(&[0; 6]);
            central.extend_from_slice(&0u32.to_le_bytes());
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(e.name.as_bytes());
        }
        let at = out.len() as u32;
        let count = self.entries.len() as u16;
        out.extend_from_slice(&central);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&(central.len() as u32).to_le_bytes());
        out.extend_from_slice(&at.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }
}

/// Whether a zip of `entries` files takes `more` and still lists them all with its summary: the count a
/// zip without its 64-bit records holds is 65,535.
fn countable(entries: usize, more: usize) -> bool {
    entries + more < usize::from(u16::MAX)
}

/// A text file's last `cap` bytes as text, read only through a plain path.
fn text_of(path: &Path, cap: u64, look: &Look) -> std::io::Result<String> {
    open_plain(path, look).and_then(|f| read_tail(f, cap))
}

/// Seconds since 1970 as a UTC date and time.
fn utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d, (rem / 3600) as u32, (rem / 60 % 60) as u32, (rem % 60) as u32)
}

fn dos_time(secs: u64) -> (u16, u16) {
    let (y, mo, d, h, mi, s) = utc(secs);
    let year = (y.clamp(1980, 2107) - 1980) as u16;
    (((h << 11) | (mi << 5) | (s / 2)) as u16, (year << 9) | ((mo << 5) | d) as u16)
}

/// `bug-repro-YYYYMMDD-HHMMSS` for `secs` (UTC).
fn base_name(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = utc(secs);
    format!("bug-repro-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

/// Writes `bytes` as a new bundle in `dir`, a plain folder outside the source tree: to a `.tmp` beside
/// it made only if no other run's is there, then moved to its name only if that is free, a `-2`, `-3`...
/// after the name when the second's is taken. Never writes over another bundle or another run's `.tmp`.
fn write_atomic(dir: &Path, secs: u64, bytes: &[u8], look: &Look) -> std::io::Result<PathBuf> {
    larp_core::ensure_outside_repo(dir).map_err(std::io::Error::other)?;
    make_plain_dir(dir, look)?;
    let base = base_name(secs);
    for n in 1..10_000 {
        let path = if n == 1 { dir.join(format!("{base}.zip")) } else { dir.join(format!("{base}-{n}.zip")) };
        if look(&path).is_ok() {
            continue;
        }
        let tmp = path.with_extension("zip.tmp");
        let mut file = match File::options().write(true).create_new(true).open(&tmp) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let written = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        match written.and_then(|()| publish(&tmp, &path)) {
            Ok(()) => return Ok(path),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                if e.kind() != ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
        }
    }
    Err(std::io::Error::other("no free name"))
}

/// Makes `dir` a folder at a time: the folders already there, and every one above them, are checked to be
/// plain before any is made, and each made is checked to be a plain folder; the whole path once more after.
fn make_plain_dir(dir: &Path, look: &Look) -> std::io::Result<()> {
    let refused = || std::io::Error::other("the folder is behind a link, a reparse point or a `..`");
    let missing: Vec<&Path> = dir
        .ancestors()
        .take_while(|a| !a.as_os_str().is_empty() && look(a).is_err_and(|e| e.kind() == ErrorKind::NotFound))
        .collect();
    let there = dir.ancestors().nth(missing.len()).filter(|a| !a.as_os_str().is_empty());
    if climbs(dir) || there.is_some_and(|t| !plain(t, look) || !look(t).is_ok_and(|k| k.dir)) {
        return Err(refused());
    }
    for made in missing.into_iter().rev() {
        match std::fs::create_dir(made) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        if !look(made).is_ok_and(|k| k.dir && !k.link) {
            return Err(refused());
        }
    }
    if !plain(dir, look) || !look(dir)?.dir {
        return Err(refused());
    }
    Ok(())
}

/// Moves `from` to `to` unless `to` is there already.
#[cfg(windows)]
fn publish(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<u16>>();
    let (from, to) = (wide(from), wide(to));
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } != 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(windows))]
fn publish(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::hard_link(from, to)?;
    std::fs::remove_file(from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 32) as u8
            })
            .collect()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("larp-bug-bundle-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |k: &str| map.get(k).cloned()
    }

    fn player() -> Scrub {
        Scrub::from_env(&env_of(&[
            ("USERPROFILE", r"C:\Users\Quintessa"),
            ("HOMEPATH", r"\Users\Quintessa"),
            ("USERNAME", "Quintessa"),
            ("COMPUTERNAME", "RIG-7731"),
        ]))
    }

    struct Read {
        name: String,
        method: u16,
        crc: u32,
        raw: Vec<u8>,
    }

    fn unzip(zip: &[u8]) -> Vec<Read> {
        let u16_at = |at: usize| u16::from_le_bytes([zip[at], zip[at + 1]]);
        let u32_at = |at: usize| u32::from_le_bytes(zip[at..at + 4].try_into().unwrap());
        let eocd = zip.len() - 22;
        assert_eq!(u32_at(eocd), 0x0605_4b50);
        let count = u16_at(eocd + 10) as usize;
        assert_eq!(u16_at(eocd + 8) as usize, count);
        let (cd_len, cd_at) = (u32_at(eocd + 12) as usize, u32_at(eocd + 16) as usize);
        assert_eq!(cd_at + cd_len, eocd);
        let mut at = cd_at;
        let mut out = Vec::new();
        for _ in 0..count {
            assert_eq!(u32_at(at), 0x0201_4b50);
            assert_ne!(u16_at(at + 8) & (1 << 11), 0);
            let method = u16_at(at + 10);
            let crc = u32_at(at + 16);
            let (csize, usize_) = (u32_at(at + 20) as usize, u32_at(at + 24) as usize);
            let nlen = u16_at(at + 28) as usize;
            let local = u32_at(at + 42) as usize;
            let name = String::from_utf8(zip[at + 46..at + 46 + nlen].to_vec()).unwrap();
            assert_eq!(u32_at(local), 0x0403_4b50);
            assert_eq!(&zip[local + 30..local + 30 + nlen], name.as_bytes());
            assert_eq!(u32_at(local + 14), crc);
            let data = &zip[local + 30 + nlen..local + 30 + nlen + csize];
            let raw = if method == 8 {
                let mut buf = vec![0u8; usize_];
                let (got, rc) = zlib_rs::decompress_slice(&mut buf, data, zlib_rs::InflateConfig { window_bits: -15 });
                assert_eq!(rc, zlib_rs::ReturnCode::Ok, "{name}");
                got.to_vec()
            } else {
                assert_eq!(method, 0);
                data.to_vec()
            };
            assert_eq!(raw.len(), usize_, "{name}");
            out.push(Read { name, method, crc, raw });
            at += 46 + nlen;
        }
        out
    }

    #[test]
    fn a_zip_round_trips_every_file_byte_for_byte_with_its_crc() {
        let text = "INFO a line that repeats\r\n".repeat(400);
        let noise = noise(5000);
        let files: Vec<(&str, Vec<u8>)> =
            vec![("logs/play.log", text.into_bytes()), ("save/slot 1/data.bin", noise), ("empty.txt", Vec::new())];
        let mut zip = Zip::new(MAX_ZIP);
        for (name, raw) in &files {
            assert!(zip.add(name, raw));
        }
        zip.put_first(Entry::new("summary.txt", b"Bug bundle\r\n"));
        let bytes = zip.finish(1_765_826_700);
        assert!(bytes.len() <= zip.size);
        let read = unzip(&bytes);
        let names: Vec<&str> = read.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["summary.txt", "logs/play.log", "save/slot 1/data.bin", "empty.txt"]);
        assert_eq!(read[0].raw, b"Bug bundle\r\n");
        for (r, (_, raw)) in read[1..].iter().zip(&files) {
            assert_eq!(&r.raw, raw, "{}", r.name);
            assert_eq!(r.crc, zlib_rs::crc32::crc32(0, raw), "{}", r.name);
        }
        assert_eq!(read[1].method, 8, "text deflates");
        assert_eq!(read[2].method, 0, "noise is stored");
    }

    #[test]
    fn files_past_the_cap_are_left_out_and_said_so() {
        let mut zip = Zip::new(4096);
        let noise = noise(3000);
        assert!(zip.add("screenshot.png", &noise));
        assert!(!zip.add("save/big.bin", &noise));
        assert!(zip.add("logs/play.log", b"short"));
        assert_eq!(zip.names().collect::<Vec<_>>(), ["screenshot.png", "logs/play.log"]);
        assert!(zip.notes.iter().any(|n| n.starts_with("save/big.bin: left out")));
        assert!(zip.finish(0).len() <= 4096);
    }

    #[test]
    fn dates_and_names_are_utc_and_never_collide() {
        assert_eq!(utc(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc(1_765_826_700), (2025, 12, 15, 19, 25, 0));
        assert_eq!(utc(951_825_599), (2000, 2, 29, 11, 59, 59));
        assert_eq!(base_name(1_765_826_700), "bug-repro-20251215-192500");
        let (time, date) = dos_time(1_765_826_700);
        assert_eq!((time >> 11, (time >> 5) & 63, (time & 31) * 2), (19, 25, 0));
        assert_eq!((date >> 9, (date >> 5) & 15, date & 31), (45, 12, 15));

        let dir = scratch("names");
        let a = write_atomic(&dir, 1_765_826_700, b"one", &on_disk).unwrap();
        let b = write_atomic(&dir, 1_765_826_700, b"two", &on_disk).unwrap();
        let c = write_atomic(&dir, 1_765_826_700, b"three", &on_disk).unwrap();
        let names: Vec<String> = [&a, &b, &c].iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["bug-repro-20251215-192500.zip", "bug-repro-20251215-192500-2.zip", "bug-repro-20251215-192500-3.zip"]);
        assert_eq!(std::fs::read(&a).unwrap(), b"one");
        assert_eq!(std::fs::read(&c).unwrap(), b"three");
        let left: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        assert!(left.iter().all(|n| n.ends_with(".zip")), "{left:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_scrub_takes_out_profile_paths_user_folders_the_host_and_a_distinctive_name() {
        let s = player();
        let cases = [
            (r"loaded C:\Users\Quintessa\larp\bin\larp.exe", r"loaded <HOME>\larp\bin\larp.exe"),
            (r"D:\Users\Someone Else\Saved Games\x", r"D:\Users\<USER>\Saved Games\x"),
            (r"json C:\\Users\\Other\\AppData", r"json C:\\Users\\<USER>\\AppData"),
            ("linux /home/deck/.local/x", "linux /home/<USER>/.local/x"),
            ("host RIG-7731 and rig-7731.local", "host <HOST> and <HOST>.local"),
            ("hello quintessa, bye Quintessa", "hello <USER>, bye <USER>"),
            (r"C:\Users\", r"C:\Users\"),
            ("nothing private here: C:\\Games\\larp", "nothing private here: C:\\Games\\larp"),
        ];
        for (raw, want) in cases {
            assert_eq!(s.text(raw), want, "{raw}");
        }
        let slashed = |t: &str| t.replace('\\', "/");
        for (raw, want) in [
            (r"loaded c:\users\QUINTESSA\larp\options.ini", r"loaded <HOME>\larp\options.ini"),
            (r"mac \USERS\other.name\Library\x", r"mac \USERS\<USER>\Library\x"),
        ] {
            assert_eq!(s.text(&slashed(raw)), slashed(want), "{raw}");
        }
    }

    #[test]
    fn only_a_distinctive_account_name_is_hunted_everywhere() {
        for (name, ok) in [("Quintessa", true), ("Kai", false), ("USER", false), ("admin", false), ("Temp", false), ("Bo Li", true)] {
            assert_eq!(canary_ok(name), ok, "{name}");
        }
        let short = Scrub::from_env(&env_of(&[("USERNAME", "Kai")]));
        assert_eq!(short.text("Kaiju attack, kai ok"), "Kaiju attack, kai ok");
        let generic = Scrub::from_env(&env_of(&[("USERNAME", "Admin"), ("USER", "player42")]));
        assert_eq!(generic.text("admin player42"), "admin <USER>");
    }

    #[test]
    fn a_save_holding_the_profile_or_name_in_any_case_or_width_is_caught() {
        let s = player();
        let wide = |t: &str| t.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        let mut hits: Vec<Vec<u8>> = vec![
            b"\x00\x01quintessa\x00".to_vec(),
            wide(r"C:\USERS\QUINTESSA\Saved"),
            wide("Quintessa"),
            b"path=\\users\\quintessa\\x".to_vec(),
        ];
        hits.push([vec![0xAA; 100], wide("qUiNtEsSa"), vec![0xBB; 100]].concat());
        for bytes in &hits {
            assert!(s.binary_hit(bytes), "{bytes:?}");
        }
        let misses: Vec<Vec<u8>> = vec![
            b"C:\\Games\\larp :/ :\\".to_vec(),
            wide(r"C:\Users\Someone\x :/ :\"),
            b"Quintess".to_vec(),
            Vec::new(),
        ];
        for bytes in &misses {
            assert!(!s.binary_hit(bytes), "{bytes:?}");
        }
    }

    fn manifest(name: &str, blobs: &[&str]) -> Vec<u8> {
        [name, "Display"].iter().chain(blobs).flat_map(|s| [(s.len() as u32).to_le_bytes().to_vec(), s.as_bytes().to_vec()].concat()).collect()
    }

    fn blob_names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("blob{i}")).collect()
    }

    fn version_in(folder: &Path, name: &str, number: &str, blobs: &[&[u8]], with_manifest: bool) -> PathBuf {
        let dir = folder.join(number);
        std::fs::create_dir_all(&dir).unwrap();
        for (i, blob) in blobs.iter().enumerate() {
            std::fs::write(dir.join(i.to_string()), blob).unwrap();
        }
        if with_manifest {
            let names = blob_names(blobs.len());
            let names: Vec<&str> = names.iter().map(String::as_str).collect();
            std::fs::write(dir.join(MANIFEST), manifest(name, &names)).unwrap();
        }
        dir
    }

    fn version(config: &Path, name: &str, number: &str, blobs: &[&[u8]], with_manifest: bool) -> PathBuf {
        version_in(&config.join(container_folder(name)), name, number, blobs, with_manifest)
    }

    const SLOT: &str = "slot~6a771618f6fe31d1";

    fn age(dir: &Path, by: Duration) {
        let t = SystemTime::now() - by;
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            File::options().write(true).open(e.path()).unwrap().set_modified(t).unwrap();
        }
    }

    #[test]
    fn the_newest_complete_committed_version_is_taken_whole_and_staging_is_left_alone() {
        let user = scratch("save-version");
        let s = player();
        assert_eq!(pick_save(&user.join("missing"), &s, &on_disk), Err(SaveSkip::NoneFound));
        assert_eq!(pick_save(&user, &s, &on_disk), Err(SaveSkip::NoneFound));
        let config = user.join("default");
        let v2 = version(&config, "slot", "v2", &[b"world state", b"player state"], true);
        age(&v2, Duration::from_secs(120));
        let staged = version(&config, "slot", "v3.new", &[b"half written", b"half"], true);
        let torn = version(&config, "slot", "v4", &[b"blob zero only"], false);
        std::fs::write(torn.join(MANIFEST), manifest("slot", &["blob0", "blob1"])).unwrap();
        let old = version(&user.join("older"), "other", "v1", &[b"older"], true);
        age(&old, Duration::from_secs(3600));

        let got = pick_save(&user, &s, &on_disk).unwrap();
        let want: Snapshot = vec![
            (format!("default/{SLOT}/v2/manifest"), manifest("slot", &["blob0", "blob1"])),
            (format!("default/{SLOT}/v2/0"), b"world state".to_vec()),
            (format!("default/{SLOT}/v2/1"), b"player state".to_vec()),
        ];
        assert_eq!(got, want, "v4 lacks a blob, v3.new is being written and the other configuration is older");
        assert!(staged.join(MANIFEST).is_file() && torn.is_dir() && old.is_dir(), "nothing is cleaned up");

        let mut zip = Zip::new(MAX_ZIP);
        let files: Vec<(String, Vec<u8>)> = got.into_iter().map(|(n, b)| (format!("save/{n}"), b)).collect();
        assert_eq!(zip.add_all(&files), Ok(()));
        let read = unzip(&zip.finish(0));
        assert_eq!(read.iter().map(|r| (r.name.clone(), r.raw.clone())).collect::<Vec<_>>(), files);

        std::fs::write(v2.join("1"), [b"name=".as_slice(), b"QUINTESSA"].concat()).unwrap();
        assert_eq!(pick_save(&user, &s, &on_disk), Err(SaveSkip::Privacy), "one blob naming the player skips it all");
        std::fs::write(v2.join("1"), b"player state").unwrap();
        let big = File::create(v2.join("0")).unwrap();
        big.set_len(MAX_SAVE - 4).unwrap();
        drop(big);
        assert_eq!(pick_save(&user, &s, &on_disk), Err(SaveSkip::TooLarge), "8 MiB counts the whole version");

        let mut tight = Zip::new(4096);
        assert_eq!(tight.add_all(&[("save/a".into(), noise(3000)), ("save/b".into(), noise(3000))]), Err("the bundle would pass its 16 MiB"));
        assert_eq!(tight.names().count(), 0, "a version goes in whole or not at all");
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn small_containers_go_with_the_newest_large_one_of_the_newest_configuration() {
        let dir = scratch("save-companions");
        let places = places_in(&dir);
        let user = dir.join("data").join("1234abcd").join("saves").join(SAVE_USER);
        let config = user.join("default");
        let fill = |kib: usize| vec![b'x'; kib << 10];
        let older = version(&config, "older", "v3", &[&fill(200)], true);
        let newer = version(&config, "newer", "v7", &[&fill(220)], true);
        let medium = version(&config, "medium", "v2", &[&fill(8)], true);
        version(&config, "small", "v1", &[&fill(2)], true);
        let elsewhere = version(&user.join("previous"), "elsewhere", "v1", &[b"state"], true);
        for (folder, by) in [(&older, 3600), (&newer, 600), (&medium, 1800), (&elsewhere, 7200)] {
            age(folder, Duration::from_secs(by));
        }
        let got = pick_save(&user, &player(), &on_disk).unwrap();
        let files = |name: &str, number: &str| [MANIFEST, "0"].map(|f| format!("default/{}/{number}/{f}", container_folder(name)));
        let want = [files("medium", "v2"), files("newer", "v7"), files("small", "v1")].concat();
        let names: Vec<&String> = got.iter().map(|(n, _)| n).collect();
        assert_eq!(names, want.iter().collect::<Vec<_>>(), "the 200 KiB container is older than the 220 KiB one and the other configuration older still");
        let mut zip = Zip::new(MAX_ZIP);
        collect(&mut zip, &places, &player(), Err(&"none".to_owned()), &on_disk);
        let saved: Vec<(String, Vec<u8>)> =
            unzip(&zip.finish(0)).into_iter().filter(|r| r.name.starts_with("save/")).map(|r| (r.name, r.raw)).collect();
        let drop_in: Vec<(String, Vec<u8>)> = want.iter().map(|n| (format!("save/{n}"), std::fs::read(user.join(n)).unwrap())).collect();
        assert_eq!(saved, drop_in, "every file at the path it is loaded from, byte for byte");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_system_log_is_taken_scrubbed_from_the_install_root_then_beside_the_executable() {
        let dir = scratch("system-log");
        let places = places_in(&dir);
        let read = |places: &Places, look: &Look| {
            let mut zip = Zip::new(MAX_ZIP);
            collect(&mut zip, places, &player(), Err(&"none".to_owned()), look);
            unzip(&zip.finish(0)).into_iter().find(|r| r.name == "logs/system.log").map(|r| String::from_utf8(r.raw).unwrap())
        };
        assert_eq!(read(&places, &on_disk), None);
        let beside = places.exe_dir.join("logs");
        std::fs::create_dir_all(&beside).unwrap();
        std::fs::write(beside.join("system.log"), "INFO beside C:\\Users\\Quintessa\\larp\n").unwrap();
        assert_eq!(read(&places, &on_disk).as_deref(), Some("INFO beside <HOME>\\larp\n"));
        let root = places.root.join("logs");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("system.log"), "INFO root on RIG-7731 for quintessa\n").unwrap();
        assert_eq!(read(&places, &on_disk).as_deref(), Some("INFO root on <HOST> for <USER>\n"));
        assert_eq!(
            read(&places, &linked(vec![root.clone()])).as_deref(),
            Some("INFO beside <HOME>\\larp\n"),
            "a refused install copy falls back to the one beside the executable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_large_container_whose_blob_cannot_be_looked_up_again_is_never_taken_as_small() {
        let user = scratch("save-size-lookup");
        let config = user.join("default");
        let fill = |kib: usize| vec![b'x'; kib << 10];
        let older = version(&config, "older", "v3", &[&fill(200)], true);
        let newer = version(&config, "newer", "v7", &[&fill(220)], true);
        age(&older, Duration::from_secs(3600));
        age(&newer, Duration::from_secs(600));
        let want: Vec<String> = [MANIFEST, "0"].map(|f| format!("default/{}/v7/{f}", container_folder("newer"))).to_vec();
        for nth in [1, 2] {
            let blob = older.join("0");
            let seen = std::cell::Cell::new(0);
            let failing = move |p: &Path| {
                if p == blob {
                    seen.set(seen.get() + 1);
                    if seen.get() == nth {
                        return Err(std::io::Error::other("lookup failed"));
                    }
                }
                on_disk(p)
            };
            let got = pick_save(&user, &player(), &failing).unwrap();
            let names: Vec<&String> = got.iter().map(|(n, _)| n).collect();
            assert_eq!(names, want.iter().collect::<Vec<_>>(), "only lookup {nth} of the 200 KiB blob fails");
        }
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn a_container_named_for_the_player_is_left_out() {
        let user = scratch("save-named");
        version(&user.join("default"), "quintessa_slot", "v1", &[b"plain"], true);
        assert_eq!(pick_save(&user, &player(), &on_disk), Err(SaveSkip::Privacy));
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn a_container_folder_is_named_as_the_save_module_names_it() {
        for (name, folder) in [
            ("slot", "slot~6a771618f6fe31d1"),
            ("other", "other~0a24ad61c2562a55"),
            ("quintessa_slot", "quintessa_slot~57be80bc5438f251"),
            ("a b/c.d", "a%20b%2Fc%2Ed~4d6e6b9eb7a610c6"),
        ] {
            assert_eq!(container_folder(name), folder, "{name}");
        }
        assert_eq!(container_folder(&"x".repeat(150)).len(), 100 + 1 + 16);
        let upper = scratch("save-upper");
        let folder = upper.join("SLOT~6A771618F6FE31D1");
        version_in(&folder, "slot", "v1", &[b"state"], true);
        assert!(matches!(committed(&folder, &on_disk), Ok(Some(_))), "the name is matched in any case");
        let _ = std::fs::remove_dir_all(&upper);
    }

    #[test]
    fn a_deleted_or_misfiled_container_never_stands_in_for_the_live_one() {
        let user = scratch("save-live");
        let config = user.join("default");
        let live = version(&config, "slot", "v1", &[b"live"], true);
        age(&live, Duration::from_secs(3600));
        let gone = config.join(format!("{SLOT}.gone"));
        version_in(&gone, "slot", "v2", &[b"deleted"], true);
        version_in(&config.join(container_folder("other")), "slot", "v3", &[b"misfiled"], true);
        version_in(&config.join("slot~0000000000000000"), "slot", "v4", &[b"misfiled"], true);

        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let looked = seen.clone();
        let recording = move |p: &Path| {
            lock(&looked).push(p.to_path_buf());
            on_disk(p)
        };
        let got = pick_save(&user, &player(), &recording).unwrap();
        let want: Snapshot = vec![
            (format!("default/{SLOT}/v1/manifest"), manifest("slot", &["blob0"])),
            (format!("default/{SLOT}/v1/0"), b"live".to_vec()),
        ];
        assert_eq!(got, want, "the newer deleted and misfiled containers are passed over");
        let inside: Vec<PathBuf> = lock(&seen).iter().filter(|p| p.starts_with(&gone) && **p != gone).cloned().collect();
        assert!(inside.is_empty(), "nothing in a deleted container is looked at: {inside:?}");
        assert!(gone.join("v2").join("0").is_file(), "a deleted container is left as it is");
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn a_manifest_there_but_unreadable_is_the_reason_given() {
        let user = scratch("save-manifest");
        let v1 = version(&user.join("default"), "slot", "v1", &[b"state"], true);
        let skip = pick_save(&user, &player(), &linked(vec![v1.join(MANIFEST)])).unwrap_err();
        assert_eq!(skip, SaveSkip::Manifest(ErrorKind::Other));
        assert!(skip.reason().starts_with("its manifest could not be read ("), "{}", skip.reason());
        std::fs::remove_file(v1.join(MANIFEST)).unwrap();
        assert_eq!(pick_save(&user, &player(), &on_disk), Err(SaveSkip::NoneFound), "a manifest not there is no save");
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn a_save_with_more_files_than_a_zip_lists_is_left_out_whole() {
        assert!(countable(0, 65_534));
        assert!(!countable(0, 65_535));
        assert!(countable(10, 65_524));
        assert!(!countable(10, 65_525));
        let mut zip = Zip::new(MAX_ZIP);
        assert!(zip.add("screenshot.png", b"x"));
        let over = vec![(String::new(), Vec::new()); usize::from(u16::MAX) - 1];
        assert_eq!(zip.add_all(&over), Err("it has more files than a zip lists"));
        assert_eq!(zip.names().count(), 1, "none of it goes in");
        let most: Vec<(String, Vec<u8>)> = (0..usize::from(u16::MAX) - 2).map(|i| (format!("save/{i}"), Vec::new())).collect();
        assert_eq!(zip.add_all(&most), Ok(()));
        zip.put_first(Entry::new("summary.txt", b"Bug bundle\r\n"));
        assert_eq!(unzip(&zip.finish(0)).len(), usize::from(u16::MAX), "every file is listed with the summary");
    }

    #[test]
    fn the_skipped_save_marker_fits_however_full_the_bundle_is() {
        let dir = scratch("marker");
        let places = places_in(&dir);
        let config = dir.join("data").join("1234abcd").join("saves").join(SAVE_USER).join("default");
        version(&config, "slot", "v1", &[&noise(3000)], true);
        let cap = MAX_ZIP - SUMMARY_ROOM - MARKER_ROOM;
        let mut zip = Zip::new(cap);
        let filler = "logs/filler.bin";
        assert!(zip.add(filler, &noise(cap - zip.size - (30 + 46 + 2 * filler.len()))));
        assert_eq!(zip.size, cap);
        collect(&mut zip, &places, &player(), Err(&"none".to_owned()), &on_disk);
        assert!(zip.has("save/skipped.txt"), "{:?}", zip.notes);
        assert!(zip.notes.iter().any(|n| n == "save: skipped (the bundle would pass its 16 MiB)"), "{:?}", zip.notes);
        let entry = fitted_summary(&zip, 0, |_| summary(0, &Err("none".into()), &[], 0, &player(), &zip));
        zip.put_first(entry);
        let bytes = zip.finish(0);
        assert!(bytes.len() <= MAX_ZIP, "{} bytes", bytes.len());
        let read = unzip(&bytes);
        let marker = read.iter().find(|r| r.name == "save/skipped.txt").unwrap();
        assert_eq!(marker.raw, b"The newest save was left out: the bundle would pass its 16 MiB.\r\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn links_reparse_points_and_climbing_paths_are_refused() {
        assert!(refused_kind(true, 0));
        assert!(refused_kind(false, FILE_ATTRIBUTE_REPARSE_POINT));
        assert!(refused_kind(false, FILE_ATTRIBUTE_REPARSE_POINT | 0x20));
        assert!(!refused_kind(false, 0x20));
        assert!(!refused_kind(false, 0x10));
        assert!(safe_rel(Path::new("slot0/data.bin")));
        assert!(!safe_rel(Path::new("../data.bin")));
        assert!(!safe_rel(Path::new("slot0/../../x")));
        assert!(!safe_rel(Path::new("/abs/x")));
        assert!(!safe_rel(Path::new("")));
    }

    #[test]
    fn a_log_keeps_its_last_two_mebibytes_from_a_whole_line() {
        let dir = scratch("tail");
        let path = dir.join("play.log");
        let lines: Vec<String> = (0..120_000).map(|i| format!("INFO line {i:06} of the log")).collect();
        std::fs::write(&path, lines.join("\r\n") + "\r\n").unwrap();
        let tail = read_tail(File::open(&path).unwrap(), MAX_LOG).unwrap();
        assert!(tail.len() as u64 <= MAX_LOG);
        assert!(tail.len() as u64 > MAX_LOG - 64);
        assert!(tail.starts_with("INFO line "), "{}", &tail[..40]);
        assert!(tail.ends_with("INFO line 119999 of the log\r\n"));
        let first: usize = tail[10..16].parse().unwrap();
        assert_eq!(tail, lines[first..].join("\r\n") + "\r\n");

        let short = dir.join("short.log");
        std::fs::write(&short, "\u{FEFF}first\r\nsecond\r\n").unwrap();
        assert_eq!(read_tail(File::open(&short).unwrap(), MAX_LOG).unwrap(), "first\r\nsecond\r\n");

        let wide = dir.join("wide.log");
        let text: String = (0..3000).map(|i| format!("wide {i:04}\r\n")).collect();
        let bytes: Vec<u8> = [0xFF, 0xFE].into_iter().chain(text.encode_utf16().flat_map(u16::to_le_bytes)).collect();
        std::fs::write(&wide, &bytes).unwrap();
        let got = read_tail(File::open(&wide).unwrap(), 1001).unwrap();
        assert!(got.starts_with("wide ") && got.ends_with("wide 2999\r\n"), "{got:?}");
        assert!(text.ends_with(&got));
        assert_eq!(read_tail(File::open(&wide).unwrap(), 1 << 20).unwrap(), text);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_spawn_spot_file_comes_from_its_variable_then_the_mods_folders() {
        let dir = scratch("spawn");
        let (root, exe) = (dir.join("root"), dir.join("root").join("bin"));
        std::fs::create_dir_all(exe.join("mods")).unwrap();
        assert_eq!(spawn_spot_file(None, &root, &exe, &on_disk), None);
        let beside_exe = exe.join("mods").join("spawn_spot.json");
        std::fs::write(&beside_exe, "{}").unwrap();
        assert_eq!(spawn_spot_file(None, &root, &exe, &on_disk), Some(beside_exe.clone()));
        std::fs::create_dir_all(root.join("mods")).unwrap();
        let in_root = root.join("mods").join("spawn_spot.json");
        std::fs::write(&in_root, "{}").unwrap();
        assert_eq!(spawn_spot_file(None, &root, &exe, &on_disk), Some(in_root.clone()));
        let named = dir.join("pinned.json");
        std::fs::write(&named, "{}").unwrap();
        assert_eq!(spawn_spot_file(Some(named.clone()), &root, &exe, &on_disk), Some(named));
        assert_eq!(spawn_spot_file(Some(dir.join("gone.json")), &root, &exe, &on_disk), Some(in_root));
        assert_eq!(spawn_spot_file(Some(PathBuf::new()), &root, &exe, &on_disk), Some(root.join("mods").join("spawn_spot.json")));
        let climbing = exe.join("mods").join("..").join("..").join("..").join("pinned.json");
        assert!(climbing.is_file());
        assert_eq!(spawn_spot_file(Some(climbing), &root, &exe, &on_disk), Some(root.join("mods").join("spawn_spot.json")));

        let mut zip = Zip::new(MAX_ZIP);
        let log = dir.join("spawn_spot.log");
        std::fs::write(&log, "x".repeat(MAX_SPAWN as usize + 10) + "\nwarped from C:\\Users\\Quintessa\\larp\n").unwrap();
        zip.add_text("state/spawn_spot.log", &log, MAX_SPAWN, &player(), &on_disk);
        let read = unzip(&zip.finish(0));
        assert_eq!(read[0].raw, b"warped from <HOME>\\larp\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_output_folder_and_title_folders_are_found_without_a_fixed_title() {
        let root = Path::new("C:/Games/larp");
        assert_eq!(out_dir(None, root), root.join("bug-reports"));
        assert_eq!(out_dir(Some("  ".into()), root), root.join("bug-reports"));
        assert_eq!(out_dir(Some("D:/reports".into()), root), PathBuf::from("D:/reports"));
        assert_eq!(out_dir(Some("D:/reports/../../elsewhere".into()), root), root.join("bug-reports"));
        for (name, ok) in [("0A1b2C3d", true), ("0a1b2c3", false), ("0a1b2c3dd", false), ("0a1b2c3g", false)] {
            assert_eq!(title_dir_name(name), ok, "{name}");
        }
        let dir = scratch("titles");
        for t in ["1234abcd", "deadbeef"] {
            std::fs::create_dir_all(dir.join(t)).unwrap();
            std::fs::write(dir.join(t).join("settings.ini"), "[x]").unwrap();
        }
        std::fs::create_dir_all(dir.join("not-a-title")).unwrap();
        let now = SystemTime::now();
        File::options().write(true).open(dir.join("1234abcd").join("settings.ini")).unwrap().set_modified(now).unwrap();
        File::options()
            .write(true)
            .open(dir.join("deadbeef").join("settings.ini"))
            .unwrap()
            .set_modified(now - Duration::from_secs(3600))
            .unwrap();
        assert_eq!(
            newest_title_settings(&[dir.join("nowhere"), dir.clone()], &on_disk),
            Some(dir.join("1234abcd").join("settings.ini"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bench_run_never_starts_a_bundle() {
        let mut gate = Gate::new();
        let none: [(String, String); 0] = [];
        let bench_var = |k: &str| [(k.to_owned(), "1".to_owned())];
        assert!(!admitted(&mut gate, 10.0, false, bench_var("LARP_BENCH_SCENE"), false));
        assert!(!admitted(&mut gate, 20.0, false, bench_var("LARP_INPUT_SCRIPT"), false));
        assert!(!admitted(&mut gate, 30.0, true, none.clone(), false));
        assert!(admitted(&mut gate, 40.0, false, bench_var("LARP_HDR"), false));
        assert!(!admitted(&mut gate, 41.0, false, none.clone(), false));
        assert!(!admitted(&mut gate, 50.0, false, none.clone(), true));
        assert!(admitted(&mut gate, 60.0, false, none, false));
    }

    #[test]
    fn a_frame_that_never_comes_gives_up_after_sixty_presents() {
        let arm = Arm::new();
        let (tx, rx) = sync_channel(1);
        let request = arm.arm(tx);
        assert_ne!(request, 0);
        for _ in 0..PRESENTS {
            assert_eq!(arm.wants(), request);
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(arm.wants(), 0);
        assert!(!arm.armed.load(Relaxed));
        let Ok(Shot::Missing(why)) = rx.try_recv() else { panic!("no fallback") };
        assert!(why.contains("60 presents"), "{why}");
        assert!(lock(&arm.shot).is_none());
    }

    #[test]
    fn the_wall_clock_watchdog_saves_without_a_frame() {
        let arm = Arm::new();
        let (tx, rx) = sync_channel(1);
        let request = arm.arm(tx);
        let started = std::time::Instant::now();
        let Shot::Missing(why) = wait_for_shot(&arm, request, &rx, Duration::from_millis(50)) else { panic!("a frame") };
        assert!(started.elapsed() < LATE_FRAME + Duration::from_secs(1));
        assert!(why.contains("no frame was presented"), "{why}");
        assert!(!arm.armed.load(Relaxed));
        let Err(missing) = picture(Shot::Missing(why.clone())) else { panic!("a picture") };
        assert_eq!(missing, why);
    }

    #[test]
    fn a_read_back_frame_becomes_a_shrunk_png() {
        use windows::Win32::Graphics::Dxgi::Common::*;
        let (w, h, pitch) = (8usize, 2usize, 40usize);
        let mut rows = vec![0u8; pitch * h];
        for y in 0..h {
            for x in 0..w {
                let at = y * pitch + x * 4;
                rows[at..at + 4].copy_from_slice(&[10, 20, if x < 4 { 200 } else { 100 }, 255]);
            }
        }
        let (sw, sh, rgb) = crate::hdrshot::sdr_picture(&rows, w, h, pitch, DXGI_FORMAT_B8G8R8A8_UNORM, 203.0, 1000.0, 4).unwrap();
        assert_eq!((sw, sh), (4, 1));
        assert_eq!(rgb, [200, 20, 10, 200, 20, 10, 100, 20, 10, 100, 20, 10]);
        let (_, _, same) = crate::hdrshot::sdr_picture(&rows, w, h, pitch, DXGI_FORMAT_R8G8B8A8_UNORM, 203.0, 1000.0, 8).unwrap();
        assert_eq!(&same[..3], &[10, 20, 200]);
        assert!(crate::hdrshot::sdr_picture(&rows, w, h, pitch, DXGI_FORMAT_R16G16B16A16_FLOAT, 203.0, 1000.0, 8).is_none());
        let paper = crate::hdr::pq_word([255, 255, 255], 203.0);
        let hdr: Vec<u8> = (0..4).flat_map(|_| paper.to_le_bytes()).collect();
        let (_, _, white) = crate::hdrshot::sdr_picture(&hdr, 4, 1, 16, DXGI_FORMAT_R10G10B10A2_UNORM, 203.0, 1000.0, 8).unwrap();
        assert!(white.iter().all(|&c| (150..=200).contains(&c)), "paper white near half: {white:?}");

        let png = crate::capture::png_bytes(sw, sh, &rgb);
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 4);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 1);
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn the_summary_names_what_is_inside_and_keeps_names_out() {
        let s = player();
        let mut zip = Zip::new(MAX_ZIP);
        zip.add("logs/play.log", b"x");
        zip.note("save: skipped (privacy filter)".into());
        let vars = vec![("LARP_DATA_DIR".to_owned(), r"C:\Users\Quintessa\larp\data".to_owned())];
        let text = summary(1_765_826_700, &Err("no frame was presented in 5 s".into()), &vars, vars.len(), &s, &zip);
        for want in [
            "Saved (UTC): 2025-12-15 19:25:00",
            "Screenshot: none (no frame was presented in 5 s)",
            r"LARP_DATA_DIR=<HOME>\larp\data",
            "  logs/play.log",
            "  save: skipped (privacy filter)",
            "Build: commit ",
            "GPU: ",
        ] {
            assert!(text.contains(want), "{want} in {text}");
        }
        assert!(!text.to_ascii_lowercase().contains("quintessa"));
    }

    #[test]
    fn a_bundle_asked_for_after_a_present_decided_waits_for_the_next_present() {
        use crate::hdrshot::{Reads, decide};
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
        let arm = Arm::new();
        let decided = decide(0, false, &arm);
        let (tx, rx) = sync_channel(1);
        let request = arm.arm(tx);
        assert_eq!(decided, Reads::default(), "the list may go ahead, so nothing is read back from it");
        assert!(arm.armed.load(Relaxed) && rx.try_recv().is_err(), "the bundle still waits");
        assert_eq!(arm.waited.load(Relaxed), 0);

        let next = decide(0, false, &arm);
        assert_eq!(next, Reads { now: true, scene: false, shot: false, bundle_gen: request });
        arm.deliver(next.bundle_gen, DXGI_FORMAT_R16G16B16A16_FLOAT, || unreachable!("an unread format is never mapped"));
        let Ok(Shot::Missing(why)) = rx.try_recv() else { panic!("no fallback for an unread format") };
        assert!(why.contains("format (10)"), "{why}");
        assert!(!arm.armed.load(Relaxed));
        assert_eq!(decide(0, false, &arm), Reads::default());

        for stage in 0..=4 {
            for wanted in [false, true] {
                let armed = Arm::new();
                armed.arm(sync_channel(1).0);
                for arm in [&Arm::new(), &armed] {
                    let r = decide(stage, wanted, arm);
                    assert!(r.now || !(r.shown() || r.scene), "{stage} {wanted} {r:?}: a read back is never sent ahead");
                }
            }
        }
    }

    fn places_in(dir: &Path) -> Places {
        let root = dir.join("root");
        Places {
            exe_dir: root.join("bin"),
            root: root.clone(),
            settings: Some(dir.join("data").join("1234abcd").join("settings.ini")),
            out: root.join(FOLDER),
            default_out: true,
            std_err: None,
            std_out: None,
            log_file: None,
            spawn_spot: None,
        }
    }

    fn linked(marked: Vec<PathBuf>) -> impl Fn(&Path) -> std::io::Result<Kind> {
        move |p: &Path| {
            let mut k = on_disk(p)?;
            k.link |= marked.iter().any(|m| m == p);
            Ok(k)
        }
    }

    fn collected(places: &Places, look: &Look) -> (Vec<String>, Vec<String>) {
        let mut zip = Zip::new(MAX_ZIP);
        collect(&mut zip, places, &player(), Err(&"none".to_owned()), look);
        (zip.names().map(str::to_owned).collect(), zip.notes.clone())
    }

    #[test]
    fn a_frame_decided_for_a_request_that_timed_out_never_reaches_the_next() {
        use crate::hdrshot::decide;
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT};
        let arm = Arm::new();
        let (tx_a, rx_a) = sync_channel(1);
        let a = arm.arm(tx_a);
        let for_a = decide(0, false, &arm);
        assert_eq!(for_a.bundle_gen, a);
        let Shot::Missing(why) = wait_for_shot(&arm, a, &rx_a, Duration::from_millis(10)) else { panic!("a frame for A") };
        assert!(why.contains("no frame was presented"), "{why}");

        let (tx_b, rx_b) = sync_channel(1);
        let b = arm.arm(tx_b);
        assert_ne!(a, b);
        arm.deliver(for_a.bundle_gen, DXGI_FORMAT_B8G8R8A8_UNORM, || unreachable!("A's late frame is never built for B"));
        arm.give_up(a, "A again".into());
        assert!(rx_b.try_recv().is_err(), "B still waits");
        assert!(arm.armed.load(Relaxed));

        let for_b = decide(0, false, &arm);
        assert_eq!(for_b.bundle_gen, b);
        arm.deliver(for_b.bundle_gen, DXGI_FORMAT_R16G16B16A16_FLOAT, || unreachable!("an unread format is never mapped"));
        let Ok(Shot::Missing(why)) = rx_b.try_recv() else { panic!("B got nothing") };
        assert!(why.contains("format (10)"), "{why}");
        assert!(!arm.armed.load(Relaxed));
        assert!(rx_a.try_recv().is_err());
    }

    #[test]
    fn a_link_on_any_folder_above_a_file_keeps_it_out_end_to_end() {
        let dir = scratch("linked");
        let places = places_in(&dir);
        let (root, title) = (places.root.clone(), dir.join("data").join("1234abcd"));
        for d in [root.join("logs"), root.join("mods"), title.clone()] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(root.join("logs").join("play.log"), "INFO ok\n").unwrap();
        std::fs::write(root.join("mods").join("spawn_spot.json"), "{}").unwrap();
        std::fs::write(title.join("settings.ini"), "[x]\n").unwrap();
        let saves = title.join("saves").join(SAVE_USER);
        version(&saves.join("default"), "slot", "v1", &[b"state"], true);
        let save = format!("save/default/{SLOT}/v1/0");
        let all = ["logs/play.log", "config/settings.ini", "state/spawn_spot.json", save.as_str()];
        let (names, _) = collected(&places, &on_disk);
        for want in all {
            assert!(names.iter().any(|n| n == want), "{want} in {names:?}");
        }
        for (link, gone) in [
            (root.join("logs"), &["logs/play.log"][..]),
            (root.join("logs").join("play.log"), &["logs/play.log"][..]),
            (root.join("mods"), &["state/spawn_spot.json"][..]),
            (title.join("saves"), &[save.as_str()][..]),
            (saves.join("default").join(SLOT).join("v1"), &[save.as_str()][..]),
            (title.clone(), &["config/settings.ini", save.as_str()][..]),
            (dir.clone(), &all[..]),
        ] {
            let (names, notes) = collected(&places, &linked(vec![link.clone()]));
            for g in gone {
                assert!(!names.iter().any(|n| n == g), "{g} taken through {link:?}");
            }
            for kept in all.iter().filter(|a| !gone.contains(a)) {
                assert!(names.iter().any(|n| n == kept), "{kept} lost to {link:?}");
            }
            assert!(!notes.is_empty(), "{link:?}");
        }
        let out = places.out.clone();
        assert!(write_atomic(&out, 1, b"zip", &linked(vec![root.clone()])).is_err());
        assert!(write_atomic(&out, 1, b"zip", &linked(vec![out.clone()])).is_err());
        assert!(write_atomic(&out.join("..").join("elsewhere"), 1, b"zip", &on_disk).is_err());
        assert!(write_atomic(&out, 1, b"zip", &on_disk).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "needs an elevated Windows shell for real links, and PowerShell"]
    fn a_real_junction_is_refused_and_a_real_bundle_unzips_with_the_system_reader() {
        let dir = scratch("junction");
        let target = dir.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let log = target.join("play.log");
        std::fs::write(&log, "INFO behind the junction\n").unwrap();
        let mklink = |args: &[&str], link: &Path, to: &Path| {
            let made = std::process::Command::new("cmd").args(["/c", "mklink"]).args(args).arg(link).arg(to).output().unwrap();
            assert!(made.status.success(), "{made:?}");
        };
        let (junction, file_link) = (dir.join("junction"), dir.join("file-link.log"));
        mklink(&["/J"], &junction, &target);
        mklink(&[], &file_link, &log);
        assert!(on_disk(&junction).unwrap().link && on_disk(&file_link).unwrap().link, "both are reparse points");
        let blind = |p: &Path| on_disk(p).map(|k| Kind { link: false, ..k });
        assert!(open_plain(&log, &on_disk).is_ok() && open_plain(&junction.join("play.log"), &blind).is_ok());
        assert!(open_plain(&junction.join("play.log"), &on_disk).is_err(), "the walk refuses the junction above the file");
        assert!(open_plain(&file_link, &on_disk).is_err(), "the walk refuses the file link");
        assert!(open_plain(&file_link, &blind).is_err(), "the handle opened on the link itself refuses it");
        assert!(make_plain_dir(&dir.join("plain").join("deeper"), &on_disk).is_ok());
        assert!(make_plain_dir(&junction.join("made").join("deeper"), &on_disk).is_err());
        assert!(write_atomic(&junction.join("out"), 1, b"zip", &on_disk).is_err());
        let left: Vec<_> = std::fs::read_dir(&target).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, ["play.log"], "nothing was made behind the junction");

        let places = places_in(&dir);
        std::fs::create_dir_all(places.root.join("logs")).unwrap();
        std::fs::write(places.root.join("logs").join("play.log"), "INFO a real bundle\r\n").unwrap();
        std::fs::write(places.root.join("logs").join("system.log"), "INFO the system log\r\n").unwrap();
        let mut zip = Zip::new(MAX_ZIP);
        collect(&mut zip, &places, &player(), Err(&"none".to_owned()), &on_disk);
        let bytes = zip.finish(1_700_000_000);
        let path = write_atomic(&places.out, 1_700_000_000, &bytes, &on_disk).unwrap();
        let out = dir.join("unzipped");
        let script = format!(
            "$ErrorActionPreference = 'Stop'; Add-Type -AssemblyName System.IO.Compression.FileSystem; \
             [System.IO.Compression.ZipFile]::ExtractToDirectory('{}', '{}')",
            path.display(),
            out.display()
        );
        let expanded = std::process::Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script]).output().unwrap();
        assert!(expanded.status.success(), "{expanded:?}");
        let read = unzip(&bytes);
        assert!(read.iter().any(|r| r.name == "logs/system.log"), "{:?}", read.iter().map(|r| &r.name).collect::<Vec<_>>());
        for r in &read {
            let raw = std::fs::read(out.join(&r.name)).unwrap();
            assert_eq!(raw, r.raw, "{}", r.name);
            assert_eq!(zlib_rs::crc32::crc32(0, &raw), r.crc, "{}", r.name);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_output_folder_is_checked_before_any_of_it_is_made() {
        let dir = scratch("out-first");
        let parent = dir.join("reports");
        std::fs::create_dir_all(&parent).unwrap();
        let child = parent.join("bug-reports").join("today");
        assert!(write_atomic(&child, 1, b"zip", &linked(vec![parent.clone()])).is_err());
        assert!(!parent.join("bug-reports").exists(), "nothing is made under a linked folder");

        let tree = dir.join("source");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::write(tree.join(larp_core::policy::ROOT_MARKER), "").unwrap();
        let inside = tree.join("bug-reports");
        assert!(write_atomic(&inside, 1, b"zip", &on_disk).is_err());
        assert!(!inside.exists(), "nothing is made inside a source tree");

        let made = write_atomic(&child, 1, b"zip", &on_disk).unwrap();
        assert_eq!(std::fs::read(&made).unwrap(), b"zip");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundles_at_once_and_another_run_s_files_never_write_over_each_other() {
        let dir = scratch("race");
        let secs = 1_765_826_700;
        let base = base_name(secs);
        let theirs = dir.join(format!("{base}.zip.tmp"));
        std::fs::write(&theirs, b"another run").unwrap();
        std::fs::write(dir.join(format!("{base}-2.zip")), b"kept").unwrap();
        let mine = write_atomic(&dir, secs, b"mine", &on_disk).unwrap();
        assert_eq!(mine, dir.join(format!("{base}-3.zip")));
        assert_eq!(std::fs::read(&theirs).unwrap(), b"another run");
        assert_eq!(std::fs::read(dir.join(format!("{base}-2.zip"))).unwrap(), b"kept");

        let loose = dir.join("loose.tmp");
        std::fs::write(&loose, b"new").unwrap();
        assert_eq!(publish(&loose, &mine).map_err(|e| e.kind()), Err(ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read(&mine).unwrap(), b"mine");

        let shared = dir.as_path();
        let runs: Vec<PathBuf> = std::thread::scope(|scope| {
            let started: Vec<_> = (0..8)
                .map(|i| scope.spawn(move || write_atomic(shared, secs, format!("run {i}").as_bytes(), &on_disk).unwrap()))
                .collect();
            started.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let distinct: std::collections::HashSet<&PathBuf> = runs.iter().collect();
        assert_eq!(distinct.len(), 8, "{runs:?}");
        for (i, path) in runs.iter().enumerate() {
            assert_eq!(std::fs::read(path).unwrap(), format!("run {i}").as_bytes());
        }
        let tmps: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".zip.tmp"))
            .collect();
        assert_eq!(tmps, [format!("{base}.zip.tmp")]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_user_folder_ending_a_path_a_line_or_a_quoted_value_is_scrubbed() {
        let s = player();
        let slashed = |t: &str| t.replace('\\', "/");
        for (raw, want) in [
            ("linux /home/deck", "linux /home/<USER>"),
            ("open /home/deck\r\nnext", "open /home/<USER>\r\nnext"),
            (r#"{"dir": "D:\\Users\\Other"}"#, r#"{"dir": "D:\\Users\\<USER>"}"#),
            (r"'C:\Users\Other'", r"'C:\Users\<USER>"),
            (r"D:\Users\Someone Else", r"D:\Users\<USER>"),
            (r"moved to D:\Users\Other, then on", r"moved to D:\Users\<USER>"),
            ("gone: /home/deck: no such file\nnext line", "gone: /home/<USER>\nnext line"),
            ("at /home/deck.\r\nnext", "at /home/<USER>\r\nnext"),
            (r"D:\Users\O'Connor\Saved Games", r"D:\Users\<USER>\Saved Games"),
            (r"D:\Users\O'Connor", r"D:\Users\<USER>"),
            (r"D:\Users\Smith, Jane", r"D:\Users\<USER>"),
            (r"D:\Users\<USER>\x and D:\Users\<USER>", r"D:\Users\<USER>\x and D:\Users\<USER>"),
        ] {
            assert_eq!(s.text(raw), want, "{raw}");
        }
        assert_eq!(s.text(&slashed(r"mac \Users\other.name")), slashed(r"mac \Users\<USER>"));
        let custom = Scrub::from_env(&env_of(&[("USERPROFILE", r"D:\Profiles\Quintessa")]));
        assert_eq!(custom.text(r#"{"save": "D:\\Profiles\\Quintessa\\larp"}"#), r#"{"save": "<HOME>\\larp"}"#);
        assert_eq!(custom.text(r"D:\Profiles\Quintessa\larp"), r"<HOME>\larp");
        assert!(custom.binary_hit(br#""D:\\Profiles\\Quintessa""#));
        let roots = Scrub::from_env(&env_of(&[("HOME", "/home"), ("HOMEPATH", r"\Users")]));
        assert_eq!(roots.text("/home/Smith"), "/home/<USER>");
        assert_eq!(roots.text(r"D:\Users\Smith"), r"D:\Users\<USER>");
        assert!(!roots.binary_hit(br"/home/x C:\Users\x"));
    }

    #[test]
    fn the_whole_summary_is_scrubbed_keys_included() {
        let s = player();
        let zip = Zip::new(MAX_ZIP);
        let vars = vec![("LARP_QUINTESSA_SLOT".to_owned(), "1".to_owned())];
        let text = summary(0, &Err("none".into()), &vars, vars.len(), &s, &zip);
        assert!(text.contains("LARP_<USER>_SLOT=1"), "{text}");
        assert!(!text.to_ascii_lowercase().contains("quintessa"));
    }

    #[test]
    fn the_log_file_copy_comes_before_a_guessed_log_and_no_file_is_taken_twice() {
        let dir = scratch("logfile");
        let mut places = places_in(&dir);
        std::fs::create_dir_all(places.root.join("logs")).unwrap();
        std::fs::write(places.root.join("logs").join("play.log.err"), "INFO an older run\n").unwrap();
        let mirror = dir.join("run.log");
        std::fs::write(&mirror, "INFO this run\n").unwrap();
        let pairs = [("LARP_LOG_FILE", mirror.to_str().unwrap())];
        let env = env_of(&pairs);
        places.log_file = log_file(env("LARP_LOG_FILE"));
        assert_eq!(places.log_file, Some(mirror.clone()));
        for bad in ["", "  ", "relative.log"] {
            assert_eq!(log_file(Some(bad.into())), None, "{bad:?}");
        }
        assert_eq!(log_file(Some(dir.join("x").join("..").join("run.log").to_string_lossy().into_owned())), None);
        let guessed = places.root.join("logs").join("play.log.err");
        assert_eq!(places.logs(&on_disk)[0], ("logs/play.log.err", vec![mirror.clone(), guessed]));

        places.std_out = Some(mirror.clone());
        let mut zip = Zip::new(MAX_ZIP);
        collect(&mut zip, &places, &player(), Err(&"none".to_owned()), &on_disk);
        let read = unzip(&zip.finish(0));
        let logs: Vec<(&str, &[u8])> =
            read.iter().filter(|r| r.name.starts_with("logs/")).map(|r| (r.name.as_str(), r.raw.as_slice())).collect();
        assert_eq!(logs, [("logs/play.log.err", b"INFO this run\n".as_slice())]);
        assert!(zip.notes.iter().any(|n| n == "logs/play.log: the same file as a log above"), "{:?}", zip.notes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_file_copy_that_is_not_there_falls_back_to_the_play_log() {
        let dir = scratch("logfile-missing");
        let mut places = places_in(&dir);
        std::fs::create_dir_all(places.root.join("logs")).unwrap();
        let guessed = places.root.join("logs").join("play.log.err");
        std::fs::write(&guessed, "INFO the play log\n").unwrap();
        let missing = dir.join("never-made.log");
        places.log_file = log_file(Some(missing.to_string_lossy().into_owned()));
        assert_eq!(places.log_file, Some(missing.clone()), "a path not made yet passes the checks");
        assert_eq!(places.logs(&on_disk)[0].1, [missing, guessed]);
        let mut zip = Zip::new(MAX_ZIP);
        collect(&mut zip, &places, &player(), Err(&"none".to_owned()), &on_disk);
        let read = unzip(&zip.finish(0));
        let logs: Vec<(&str, &[u8])> =
            read.iter().filter(|r| r.name.starts_with("logs/")).map(|r| (r.name.as_str(), r.raw.as_slice())).collect();
        assert_eq!(logs, [("logs/play.log.err", b"INFO the play log\n".as_slice())]);
        assert!(!zip.notes.iter().any(|n| n.starts_with("logs/play.log.err")), "{:?}", zip.notes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn bundled(scrub: &Scrub, tag: &str, lines: &[String], values: &[&str]) -> (String, String) {
        let dir = scratch(tag);
        let mut places = places_in(&dir);
        let log = dir.join("err.log");
        std::fs::write(&log, lines.join("\r\n") + "\r\n").unwrap();
        places.std_err = Some(log);
        let mut zip = Zip::new(MAX_ZIP);
        collect(&mut zip, &places, scrub, Err(&"none".to_owned()), &on_disk);
        let vars: Vec<(String, String)> = values.iter().enumerate().map(|(i, v)| (format!("LARP_{i}"), (*v).to_owned())).collect();
        let entry = fitted_summary(&zip, vars.len(), |kept| summary(0, &Err("none".into()), &vars[..kept], vars.len(), scrub, &zip));
        zip.put_first(entry);
        let read = unzip(&zip.finish(0));
        let text = |name: &str| String::from_utf8(read.iter().find(|r| r.name == name).unwrap().raw.clone()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        (text("logs/play.log.err"), text("summary.txt"))
    }

    fn assert_bundled(scrub: &Scrub, tag: &str, values: &[&str], want: &[&str], gone: &[&str]) {
        let lines: Vec<String> = values.iter().map(|v| format!("at {v}")).chain(["next line kept".into()]).collect();
        let (log, summary) = bundled(scrub, tag, &lines, values);
        let scrubbed: Vec<String> = want.iter().map(|w| format!("at {w}")).chain(["next line kept".into()]).collect();
        assert_eq!(log, scrubbed.join("\r\n") + "\r\n", "{tag}");
        for (i, want) in want.iter().enumerate() {
            let line = format!("  LARP_{i}={want}");
            assert!(summary.lines().any(|l| l == line), "{line} in {summary}");
        }
        for (name, whole) in [("log", &log), ("summary", &summary)] {
            for part in gone {
                assert!(!whole.to_ascii_lowercase().contains(part), "{part} in the {name} for {tag}");
            }
            assert_eq!(&scrub.text(whole), whole, "a second scrub of the {name} changes nothing for {tag}");
        }
    }

    #[test]
    fn a_user_folder_with_an_apostrophe_or_a_comma_never_shows_part_of_the_name() {
        let paths = [
            r"D:\Users\O'Connor\Saved Games",
            r"D:\Users\O'Connor",
            r"D:\Users\Smith, Jane",
            concat!("file:///D:/", "Users", "/Smith"),
            r"D:\Data\Users\Smith",
        ];
        let everywhere = [
            r"D:\Users\<USER>\Saved Games",
            r"D:\Users\<USER>",
            r"D:\Users\<USER>",
            concat!("file:///D:/", "Users", "/<USER>"),
            r"D:\Data\Users\<USER>",
        ];
        let profiles = [
            (player(), everywhere),
            (
                Scrub::from_env(&env_of(&[("USERPROFILE", r"D:\Users\Smith")])),
                [r"D:\Users\<USER>\Saved Games", r"D:\Users\<USER>", "<HOME>", "file:///<HOME>", r"D:\Data\Users\<USER>"],
            ),
            (
                Scrub::from_env(&env_of(&[("HOMEPATH", r"\Users\O")])),
                [r"D:<HOME>\Saved Games", "D:<HOME>", r"D:\Users\<USER>", concat!("file:///D:/", "Users", "/<USER>"), r"D:\Data\Users\<USER>"],
            ),
            (Scrub::from_env(&env_of(&[("HOMEPATH", r"\Users")])), everywhere),
            (Scrub::from_env(&env_of(&[("HOMEPATH", r"\Use")])), everywhere),
        ];
        for (n, (scrub, want)) in profiles.iter().enumerate() {
            assert_bundled(scrub, &format!("odd-names-{n}"), &paths, want, &["connor", "smith", "jane"]);
        }
    }

    #[test]
    fn a_profile_named_twice_on_one_line_keeps_both_names_out() {
        let scrub = Scrub::from_env(&env_of(&[("USERPROFILE", r"D:\Profiles\Quintessa")]));
        let values = [
            r"D:\Profiles\Quintessa;D:\Profiles\Quintessa\larp",
            r"D:\Profiles\Quintessa D:\Profiles\Quintessa\larp",
            r"D:\Profiles\Quintessa D:/Profiles/Quintessa/larp",
            r"D:\\Profiles\\Quintessa;D:\\Profiles\\Quintessa\\larp",
        ];
        let want = [r"<HOME>;<HOME>\larp", r"<HOME> <HOME>\larp", "<HOME> <HOME>/larp", r"<HOME>;<HOME>\\larp"];
        assert_bundled(&scrub, "named-twice", &values, &want, &["quintessa"]);

        let scrub = Scrub::from_env(&env_of(&[("USERPROFILE", r"D:\Users\Smith")]));
        let values = [r"D:\Users\Smith;Jane\Saved Games", r"D:\Users\Smith;Jane", r"D:\Users\Smith;C:\Users\Other"];
        let want = [r"<HOME>\Saved Games", "<HOME>", r"<HOME>;C:\Users\<USER>"];
        assert_bundled(&scrub, "semicolon-in-a-name", &values, &want, &["smith", "jane", "other"]);
    }

    #[test]
    fn a_profile_ending_in_a_home_folder_is_scrubbed_and_keeps_a_save_out() {
        let scrub = Scrub::from_env(&env_of(&[
            ("USERPROFILE", r"D:\Profiles\Kai\Home"),
            ("HOMEPATH", r"\Profiles\Kai\Home"),
            ("USERNAME", "Kai"),
        ]));
        let values = [r"D:\Profiles\Kai\Home", r"D:\Profiles\Kai\Home\larp", r"E:\Profiles\Kai\Home\x"];
        assert_bundled(&scrub, "nested-profile", &values, &["<HOME>", r"<HOME>\larp", r"E:<HOME>\x"], &["kai"]);
        let quoted = Scrub::from_env(&env_of(&[
            ("USERPROFILE", r"D:\Profiles\'Kai'\Home"),
            ("HOMEPATH", r"\Profiles\'Kai'\Home"),
            ("USERNAME", "Kai"),
        ]));
        let values = [r"D:\Profiles\'Kai'\Home", r"D:\Profiles\'Kai'\Home\larp", r"E:\Profiles\'Kai'\Home\x"];
        assert_bundled(&quoted, "quoted-nested-profile", &values, &["<HOME>", r"<HOME>\larp", r"E:<HOME>\x"], &["kai"]);

        let user = scratch("save-nested-profile");
        let v1 = version(&user.join("default"), "slot", "v1", &[b"plain"], true);
        assert!(pick_save(&user, &scrub, &on_disk).is_ok());
        let wide = |t: &str| t.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<u8>>();
        for blob in [br"path=D:\Profiles\Kai\Home\x".to_vec(), wide(r"D:\PROFILES\KAI\HOME")] {
            std::fs::write(v1.join("0"), &blob).unwrap();
            assert_eq!(pick_save(&user, &scrub, &on_disk), Err(SaveSkip::Privacy), "{blob:?}");
        }
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn a_file_past_the_count_a_zip_lists_is_left_out_before_it_is_packed() {
        let mut zip = Zip::new(MAX_ZIP);
        let most: Vec<(String, Vec<u8>)> = (0..usize::from(u16::MAX) - 1).map(|i| (format!("f{i}"), Vec::new())).collect();
        assert_eq!(zip.add_all(&most), Ok(()));
        let size = zip.size;
        assert!(!zip.add("late.txt", b"late"));
        assert!(!zip.add("huge.bin", &vec![7u8; MAX_ZIP]));
        assert_eq!(zip.names().count(), usize::from(u16::MAX) - 1);
        assert_eq!(zip.size, size);
        assert_eq!(
            zip.notes,
            [
                "late.txt: left out, the bundle already lists as many files as a zip can",
                "huge.bin: left out, the bundle already lists as many files as a zip can",
            ]
        );
    }

    #[test]
    fn a_bundle_never_passes_sixteen_mebibytes_and_says_what_it_left_out() {
        let dir = scratch("cap");
        let places = places_in(&dir);
        let s = player();
        let mut zip = Zip::new(MAX_ZIP - SUMMARY_ROOM);
        assert!(zip.add("logs/filler.bin", &noise(MAX_ZIP - SUMMARY_ROOM - (1 << 20))));
        let shot: Result<Picture, String> = Ok(Picture { size: (1920, 1080), from: (3840, 2160), png: noise(2 << 20) });
        collect(&mut zip, &places, &s, shot.as_ref(), &on_disk);
        let table = noise(3000 * 512);
        let vars: Vec<(String, String)> = table
            .chunks(512)
            .enumerate()
            .map(|(i, c)| (format!("LARP_TABLE_{i:04}"), c.iter().map(|b| format!("{b:02x}")).collect()))
            .collect();
        let entry = fitted_summary(&zip, vars.len(), |kept| summary(0, &shot, &vars[..kept], vars.len(), &s, &zip));
        zip.put_first(entry);
        let bytes = zip.finish(0);
        assert!(bytes.len() <= MAX_ZIP, "{} bytes", bytes.len());
        assert_eq!(bytes.len(), zip.size);
        let read = unzip(&bytes);
        let names: Vec<&str> = read.iter().map(|r| r.name.as_str()).collect();
        assert!(names.contains(&"screenshot_omitted.txt") && !names.contains(&"screenshot.png"), "{names:?}");
        let marker = read.iter().find(|r| r.name == "screenshot_omitted.txt").unwrap();
        assert!(String::from_utf8_lossy(&marker.raw).contains("left out"));
        let text = String::from_utf8(read[0].raw.clone()).unwrap();
        assert_eq!(read[0].name, "summary.txt");
        assert!(text.contains("Screenshot: left out, the bundle would pass 16 MiB (the frame was 3840 x 2160)"), "{text}");
        assert!(!text.contains("Screenshot: 1920 x 1080"));
        let shown = text.lines().filter(|l| l.starts_with("  LARP_TABLE_")).count();
        assert!(shown > 0 && shown < vars.len(), "{shown}");
        assert!(text.contains(&format!("  {} more left out, the bundle would pass 16 MiB", vars.len() - shown)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
