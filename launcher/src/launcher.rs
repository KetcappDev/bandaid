//! What the launcher knows and does, without its drawing: the pages and their rows, options.ini, game-dir.txt,
//! the presets and slots, the logs, env.ini, and the start of the game (`scripts\launch.ps1`). Mouse first: a
//! click acts on a row directly; the keyboard moves a focus ring over the same rows.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Instant;

use crate::ini;
use crate::sys;

pub const RESOLUTIONS: [&str; 9] =
    ["default", "1280x720", "1600x900", "1920x1080", "2560x1080", "2560x1440", "3440x1440", "5120x1440", "3840x2160"];
pub const BUDGETS: [&str; 10] = ["default", "1000", "1500", "2000", "2500", "3000", "3500", "4000", "5000", "6000"];
pub const FOLDER_KEYS: [&str; 6] = ["cache_dir", "data_dir", "dlss_dir", "fsr_dir", "streamline_dir", "fresh_save"];
pub const FOLDER_LABELS: [&str; 6] = ["Cache folder", "Data folder", "DLSS folder", "FSR folder", "Streamline folder", "Fresh save"];

/// The presets the PRESETS page loads, by file name in `presets\` (launcher presets,
/// GPL-3.0-or-later, and ours), then the three slots the launcher saves into.
pub const PRESETS: [&str; 9] = ["Ours", "XSX", "Series S", "PS5 Pro", "High End PC", "Low-End (6 GB)", "Slot 1", "Slot 2", "Slot 3"];
/// The first slot in [`PRESETS`].
pub const SLOT0: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum Item {
    Program,
    Runtime,
    FrameRate,
    Resolution,
    DisplayMode,
    Monitor,
    Priority,
    DsTriggers,
    DsLightbar,
    StreamBudget,
    WarmUp,
    MfgUnlocker,
    /// One of `ini::EXTRAS`, by its place there.
    Extra(usize),
    Folder(usize),
    PlayX,
    PlayS,
    SkipIntro,
    Log,
    /// Opens the logs folder.
    Logs,
    /// `larp.exe zip-logs`: the logs and settings in one zip for a bug report.
    ZipLogs,
    /// Opens env.ini (made with its comment when missing).
    EnvIni,
    /// `launch.ps1 -DryRun` in a console: the command and every switch it would start with; starts nothing.
    DryRun,
    /// Loads a preset (`presets\<PRESETS[i]>.ini`).
    Preset(usize),
    /// Saves everything as it stands into `presets\Slot <i+1>.ini`.
    SlotSave(usize),
}

/// The row of `ini::EXTRAS` named `key`.
const fn x(key: &str) -> Item {
    let mut i = 0;
    while i < ini::EXTRAS.len() {
        let (a, b) = (ini::EXTRAS[i].key.as_bytes(), key.as_bytes());
        let mut same = a.len() == b.len();
        let mut j = 0;
        while same && j < a.len() {
            same = a[j] == b[j];
            j += 1;
        }
        if same {
            return Item::Extra(i);
        }
        i += 1;
    }
    panic!("no such row in ini::EXTRAS")
}

/// A page: its tab's name, its icon, a line under its title, and its rows (in
/// the same order; PLAY's two play rows are its two buttons).
pub struct Page {
    pub name: &'static str,
    pub icon: Icon,
    /// (Not drawn: the menu's side panel has no line under a page's name.)
    #[allow(dead_code)]
    pub blurb: &'static str,
    pub items: &'static [Item],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Play,
    Star,
    Cog,
    Monitor,
    Gauge,
    Sun,
    HalfCircle,
    Folder,
    Gamepad,
    Keyboard,
}

pub const PAGES: [Page; 10] = [
    Page {
        name: "PLAY",
        icon: Icon::Play,
        blurb: "Start the game with options.ini and game-dir.txt as they stand.",
        items: &[Item::PlayX, Item::PlayS, Item::SkipIntro, x("movies"), Item::WarmUp, Item::Priority, x("play_set"), x("overlay"), x("menu_look"), x("log_level"), x("gpu_debug"), Item::Log, Item::Logs, Item::ZipLogs, Item::EnvIni, Item::DryRun],
    },
    Page {
        name: "PRESETS",
        icon: Icon::Star,
        blurb: "Load a preset of options and game settings, or keep your own in a slot.",
        items: &[Item::Preset(0), Item::Preset(1), Item::Preset(2), Item::Preset(3), Item::Preset(4), Item::Preset(5), Item::Preset(6), Item::Preset(7), Item::Preset(8), Item::SlotSave(0), Item::SlotSave(1), Item::SlotSave(2)],
    },
    Page {
        name: "GAME",
        icon: Icon::Cog,
        blurb: "The game's program and the D3D12 runtime it needs.",
        items: &[Item::Program, Item::Runtime, x("first_person"), x("nvapi_cvv")],
    },
    Page {
        name: "PICTURE",
        icon: Icon::Monitor,
        blurb: "Frame rate, output size, the window, HDR and the HUD.",
        items: &[Item::FrameRate, Item::Resolution, Item::DisplayMode, Item::Monitor, x("vsync"), x("no_tearing"), x("background_fps"), x("view_distance"), x("hud_placement"), x("hud_scale"), Item::StreamBudget, x("hdr"), x("hdr_auto"), x("hdr_paper_white"), x("hdr_max_nits"), x("hdr_tonemap")],
    },
    Page {
        name: "UPSCALING",
        icon: Icon::Gauge,
        blurb: "Upscaler, its quality and model, and frame generation.",
        items: &[x("upscaler"), x("upscaler_quality"), x("dlss_preset"), x("sharpening"), x("rr_model"), x("frame_generation"), x("frame_generator"), x("fg_backend"), x("fg_target"), x("fg_min_fps"), Item::MfgUnlocker],
    },
    Page {
        name: "RAY TRACING",
        icon: Icon::Sun,
        blurb: "Ray tracing, probes, shadows and texture filtering.",
        items: &[x("rt_experimental"), x("rt_ultra"), x("rt_q3_probes"), x("rr_rt_blend"), x("hair_tile_shadows"), x("weather_fix"), x("aniso_16"), x("kept_textures")],
    },
    Page {
        name: "EFFECTS",
        icon: Icon::HalfCircle,
        blurb: "Exposure, texture detail, vignette and depth of field.",
        items: &[x("exposure"), x("texture_detail"), x("vignette"), x("depth_of_field")],
    },
    Page {
        name: "FOLDERS",
        icon: Icon::Folder,
        blurb: "Where the cache, the saves and the upscalers' files are.",
        items: &[Item::Folder(0), Item::Folder(1), Item::Folder(2), Item::Folder(3), Item::Folder(4), Item::Folder(5)],
    },
    Page {
        name: "CONTROLLER",
        icon: Icon::Gamepad,
        blurb: "A DualSense's triggers, light bar and haptics.",
        items: &[Item::DsTriggers, Item::DsLightbar, x("ds_haptics"), x("ds_haptics_gain"), x("ds_trigger_strength"), x("ds_trigger_rumble")],
    },
    Page {
        name: "KEYBOARD",
        icon: Icon::Keyboard,
        blurb: "Mouse look, the vehicle camera and the button prompts.",
        items: &[x("mouse_sensitivity"), x("mouse_invert"), x("vehicle_camera"), x("prompts")],
    },
];

/// The keys shown as a stepped slider: ordered values a drag along a track suits.
const SLIDERS: [&str; 11] = [
    "frame_rate", "exposure", "sharpening", "hdr_paper_white", "hdr_max_nits", "view_distance", "mouse_sensitivity", "ds_haptics_gain",
    "hud_scale", "stream_budget", "kept_textures",
];

/// The colour of a line of help or a note: a problem, a change for the next start, a state that holds now, plain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Fixed,
    Later,
    Now,
    Dim,
}

/// How a row of choices is shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    /// Two values, one of them `off`: a switch; `on` is the other value's place.
    Switch { on: usize },
    /// A few short values side by side.
    Segments,
    /// Ordered values along a track.
    Slider,
    /// A button with the value that opens the list.
    Dropdown,
}

/// What a row's right side holds.
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub enum Control {
    Choice { key: &'static str, values: Vec<(String, String)>, at: usize, default_at: Option<usize>, style: Style },
    /// The launcher's own switch (skip intro).
    Toggle(bool),
    /// A button with this text.
    Action(&'static str),
    /// A folder option: its value is a folder or the word (default, none).
    Folder { i: usize, word: bool, shown: String },
}

/// One row as shown.
pub struct Row {
    #[allow(dead_code)]
    pub item: Item,
    pub label: String,
    pub value: String,
    pub control: Control,
    /// The longer help (options.ini's comment), for the tooltip.
    pub about: String,
    /// A short line of what the row does now.
    pub effect: String,
    pub tone: Tone,
    /// The value is a problem (launch.ps1 would refuse it, or a file is missing).
    pub fixed: bool,
    pub is_default: bool,
}

/// The date `secs` (seconds since 1970, UTC) as "17 Dec 2026".
fn day_text(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    format!("{d} {} {y}", MONTHS[(m - 1) as usize])
}

/// The panel foot's second line.
fn credit() -> String {
    const K: [u8; 4] = [0x5a, 0xc3, 0x17, 0x8e];
    const B: [u8; 25] = [
        0x19, 0xb1, 0x72, 0xea, 0x33, 0xb7, 0x64, 0xb4, 0x7a, 0xaf, 0x76, 0xfc, 0x2a, 0xee, 0x7a, 0xe1, 0x28, 0xa6, 0x3a,
        0xec, 0x3f, 0xb7, 0x63, 0xeb, 0x28,
    ];
    B.iter().enumerate().map(|(i, b)| char::from(std::hint::black_box(*b) ^ K[i % 4])).collect()
}

/// A string field of a small JSON file (`"key": "value"`), without a JSON reader.
fn json_field(text: &str, key: &str) -> Option<String> {
    let at = text.find(&format!("\"{key}\""))? + key.len() + 2;
    let rest = &text[at..];
    let rest = &rest[rest.find(':')? + 1..];
    let start = rest.find('"')? + 1;
    let end = rest[start..].find('"')? + start;
    Some(rest[start..end].to_owned()).filter(|v| !v.trim().is_empty())
}

pub struct Paths {
    pub root: PathBuf,
    pub ini: PathBuf,
    pub game_file: PathBuf,
    pub exe: PathBuf,
    pub runtime: [PathBuf; 2],
    pub log: PathBuf,
    pub launch: PathBuf,
    pub agility: PathBuf,
    pub presets: PathBuf,
    /// The release layout (`<root>\bin\launch.ps1`, larp.exe in bin), not a source tree's (`scripts`, `target\release`).
    pub release: bool,
    pub env: PathBuf,
}

/// The MFG Unlocker's DLL where larp.exe (`exe`) looks for it (`apps/larp/src/mfg.rs` `find`, in its order),
/// or `None`.
fn mfg_dll(exe: &Path) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(bin) = exe.parent() {
        candidates.push(bin.join("winmm.dll"));
        candidates.push(bin.join("mfg").join("winmm.dll"));
        if let Some(root) = bin.parent() {
            candidates.push(root.join("mfg").join("winmm.dll"));
        }
        candidates.push(bin.join("mfg").join("MFGUnlocker.dll"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
        candidates.push(local.join("larp").join("mfg").join("winmm.dll"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

impl Paths {
    /// `root` given (`--root`); else the program's own folder when it holds options.ini or bin\launch.ps1 (a
    /// release: Bandaid.exe at its top, larp.exe and launch.ps1 in bin); else the first folder above the program
    /// holding bin\launch.ps1 or scripts\launch.ps1 (a source tree: the program in target\release); else the folder
    /// it is started in. Nothing depends on the program's own file name.
    pub fn find(root: Option<PathBuf>) -> Self {
        let exe = std::env::current_exe().ok();
        let scripts_of = |d: &Path| ["bin", "scripts"].into_iter().map(|s| d.join(s)).find(|s| s.join("launch.ps1").is_file());
        let own = exe.as_deref().and_then(Path::parent).filter(|d| d.join("options.ini").is_file() || d.join("bin").join("launch.ps1").is_file());
        let root = root
            .or_else(|| own.map(Path::to_owned))
            .or_else(|| exe.as_deref().and_then(|e| e.ancestors().skip(1).find(|d| scripts_of(d).is_some()).map(Path::to_owned)))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let scripts = scripts_of(&root).unwrap_or_else(|| root.join("scripts"));
        let is_release = scripts.file_name().is_some_and(|n| n.eq_ignore_ascii_case("bin"));
        // larp.exe beside the script (a release's bin), else the build's, as launch.ps1 looks for it.
        let release = if is_release || scripts.join("larp.exe").is_file() { scripts.clone() } else { root.join("target").join("release") };
        // The presets beside options.ini; a release that keeps them in bin\presets is read there.
        let presets = if !root.join("presets").is_dir() && scripts.join("presets").is_dir() { scripts.join("presets") } else { root.join("presets") };
        Self {
            release: is_release,
            ini: root.join("options.ini"),
            game_file: root.join("game-dir.txt"),
            exe: release.join("larp.exe"),
            runtime: [release.join("D3D12").join("D3D12Core.dll"), release.join("D3D12").join("d3d12SDKLayers.dll")],
            log: root.join("logs").join("play.log"),
            launch: scripts.join("launch.ps1"),
            agility: scripts.join("agility.ps1"),
            presets,
            env: root.join("env.ini"),
            root,
        }
    }
}

/// `game-dir.txt`'s first line, as launch.ps1 reads it (a byte-order mark and spaces trimmed).
pub fn read_game(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    let line = text.lines().next()?.trim_start_matches('\u{FEFF}').trim().to_owned();
    (!line.is_empty()).then_some(line)
}

/// The program launch.ps1 would start from `named` (a folder: its one `.exe`), or why not.
pub fn resolve_game(named: &str) -> Result<PathBuf, String> {
    let p = PathBuf::from(named);
    if p.is_dir() {
        let programs: Vec<PathBuf> = std::fs::read_dir(&p)
            .map(|d| {
                d.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|f| f.is_file() && f.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")))
                    .collect()
            })
            .unwrap_or_default();
        return match programs.as_slice() {
            [one] => Ok(one.clone()),
            _ => Err("not one .exe in the folder game-dir.txt names: choose the program".into()),
        };
    }
    if p.is_file() { Ok(p) } else { Err("the program game-dir.txt names is not there: choose it again".into()) }
}

pub fn file_name(p: &Path) -> String {
    p.file_name().map_or_else(|| p.display().to_string(), |n| n.to_string_lossy().into_owned())
}

/// A path cut from the left to `max` characters.
pub fn short(path: &str, max: usize) -> String {
    let n = path.chars().count();
    if n <= max { path.to_owned() } else { format!("\u{2026}{}", path.chars().skip(n - max + 1).collect::<String>()) }
}

/// Writes the preset's game settings into settings.ini at `path`: each `key = ` line takes the preset's value,
/// or `default` when `reset` (`game.* = default`) and the preset leaves it out; keys the file
/// lacks are added. The file's byte-order mark and line ends stay. How many settings the preset set.
fn write_settings(path: &Path, game: &[(String, String)], reset: bool) -> std::io::Result<usize> {
    let bytes = std::fs::read(path)?;
    let bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
    let text = String::from_utf8_lossy(if bom { &bytes[3..] } else { &bytes }).into_owned();
    let end = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut seen = std::collections::HashSet::new();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    for line in &mut lines {
        let Some((k, _)) = line.split_once(" = ") else { continue };
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
            continue;
        }
        let k = k.to_owned();
        if let Some((_, v)) = game.iter().find(|(g, _)| *g == k) {
            *line = format!("{k} = {v}");
        } else if reset {
            *line = format!("{k} = default");
        }
        seen.insert(k);
    }
    for (k, v) in game {
        if !seen.contains(k) {
            lines.push(format!("{k} = {v}"));
        }
    }
    let mut out = String::new();
    if bom {
        out.push('\u{FEFF}');
    }
    for l in &lines {
        out.push_str(l);
        out.push_str(end);
    }
    std::fs::write(path, out.as_bytes())?;
    Ok(game.len())
}

pub fn capital(text: &str) -> String {
    let mut c = text.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// What ended: the game's launch, or a script (agility.ps1, zip-logs, the dry run).
#[derive(Clone, Copy, Debug)]
pub enum Ended {
    Game,
    Script(Script),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script {
    Agility,
    ZipLogs,
    DryRun,
}

pub struct Launcher {
    pub paths: Paths,
    pub ini: ini::Ini,
    pub skip_intro: bool,
    /// Each folder option's folder while it is set to default/none, so it can be set back.
    pub folders: [Option<String>; 6],
    /// A line for the foot, its colour, and when it was made.
    pub note: Option<(String, Tone, Instant)>,
    /// The game started from here is running; a script is running.
    pub game_running: bool,
    pub script_running: Option<Script>,
    /// The displays (number, width, height), read at the start and when the window comes back to the front.
    pub monitors: Vec<(u32, i32, i32)>,
    /// Nothing is written or started (the `--shot` pictures).
    pub read_only: bool,
    /// Nothing is started, opened or picked (the pictures, and the click test, which writes into a copy).
    pub no_spawn: bool,
    /// The test modes: what would have been started or opened (command lines, `open <path>`), in order; the
    /// folder or program a picker would have answered (taken once).
    pub spawned: Vec<String>,
    pub test_pick: Option<PathBuf>,
    /// Asks of the window: minimise (the game started), come back (it ended).
    pub minimise: bool,
    pub restore: bool,
    ended_tx: Sender<(Ended, u32)>,
    ended_rx: Receiver<(Ended, u32)>,
    /// Wakes the window when a launch or script ends.
    pub waker: Option<std::sync::Arc<dyn Fn() + Send + Sync>>,
    /// The preset loaded last (its name, and whether it plays as a Series S), kept in `presets\selected.txt`.
    pub preset: Option<(String, bool)>,
}

impl Launcher {
    /// Which build this folder holds, for the left panel's foot: `version.json` beside larp.exe (or at the top)
    /// gives the name and date; else the name alone and larp.exe's date. Read once.
    pub fn release_name(&self) -> (String, String) {
        static NAME: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
        NAME.get_or_init(|| {
            let beside = self.paths.exe.parent().map(|d| d.join("version.json"));
            let json = beside
                .and_then(|f| std::fs::read_to_string(f).ok())
                .or_else(|| std::fs::read_to_string(self.paths.root.join("version.json")).ok())
                .unwrap_or_default();
            let name = json_field(&json, "version").unwrap_or_else(|| if self.paths.release { "Bandaid".into() } else { "Bandaid (source tree)".into() });
            let date = Some(credit()).or_else(|| {
                let when = std::fs::metadata(&self.paths.exe).and_then(|m| m.modified()).ok()?;
                let secs = when.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
                Some(format!("Built {}", day_text(secs)))
            });
            (name, date.unwrap_or_default())
        })
        .clone()
    }

    pub fn new(root: Option<PathBuf>, read_only: bool) -> Self {
        let paths = Paths::find(root);
        let ini = ini::Ini::load(&paths.ini);
        let folders = std::array::from_fn(|i| {
            let v = ini.get(FOLDER_KEYS[i]);
            (!Self::is_word(FOLDER_KEYS[i], &v)).then_some(v)
        });
        let (ended_tx, ended_rx) = channel();
        let preset = std::fs::read_to_string(paths.presets.join("selected.txt")).ok().and_then(|t| {
            let mut lines = t.lines().map(str::trim);
            let name = lines.next().filter(|n| !n.is_empty())?.to_owned();
            Some((name, lines.next().is_some_and(|c| c.eq_ignore_ascii_case("s"))))
        });
        Self {
            preset,
            paths,
            ini,
            skip_intro: true,
            folders,
            note: None,
            game_running: false,
            script_running: None,
            monitors: sys::monitors(),
            read_only,
            no_spawn: read_only,
            spawned: Vec::new(),
            test_pick: None,
            minimise: false,
            restore: false,
            ended_tx,
            ended_rx,
            waker: None,
        }
    }

    /// Play starts the game as the loaded preset's console (a Series X when none is loaded).
    pub fn plays_series_s(&self) -> bool {
        self.preset.as_ref().is_some_and(|p| p.1)
    }

    /// The Play item for the loaded preset's console.
    pub fn play_item(&self) -> Item {
        if self.plays_series_s() { Item::PlayS } else { Item::PlayX }
    }

    /// The page to open at: PLAY, or GAME while the program or the runtime is still missing.
    pub fn first_page(&self) -> usize {
        let missing = !self.paths.exe.is_file() || !self.runtime_ready() || read_game(&self.paths.game_file).is_none();
        if missing { PAGES.iter().position(|p| p.name == "GAME").unwrap_or(0) } else { 0 }
    }

    /// options.ini again (it may have been changed by hand), and the displays.
    pub fn reload(&mut self) {
        self.ini = ini::Ini::load(&self.paths.ini);
        self.monitors = sys::monitors();
    }

    /// `value` is a folder option's word (default, none) rather than a folder.
    pub fn is_word(key: &str, value: &str) -> bool {
        // launch.ps1 takes default and none alike for the upscalers' folders (the ones beside larp.exe).
        let either = matches!(key, "dlss_dir" | "fsr_dir" | "streamline_dir") && (value.eq_ignore_ascii_case("default") || value.eq_ignore_ascii_case("none"));
        either || value.eq_ignore_ascii_case(ini::default_of(key))
    }

    pub fn runtime_ready(&self) -> bool {
        self.paths.runtime.iter().all(|p| p.is_file())
    }

    /// Why the game cannot start as things stand, or the program it starts.
    pub fn ready(&self) -> Result<PathBuf, String> {
        if !self.paths.exe.is_file() {
            return Err(if self.paths.release { "larp.exe is missing from bin".into() } else { "larp.exe is not built (cargo build --release -p larp)".into() });
        }
        if !self.runtime_ready() {
            return Err("the D3D12 runtime is missing (GAME page)".into());
        }
        let named = read_game(&self.paths.game_file).ok_or("no game chosen (GAME page)")?;
        let program = resolve_game(&named)?;
        if let Some(p) = self.ini.problems().into_iter().next() {
            return Err(p);
        }
        Ok(program)
    }

    pub fn set_note(&mut self, text: impl Into<String>, tone: Tone) {
        self.note = Some((text.into(), tone, Instant::now()));
    }

    /// Refused in the picture mode.
    fn writable(&mut self) -> bool {
        if self.read_only {
            self.set_note("Picture mode: nothing is written or started.", Tone::Dim);
        }
        !self.read_only
    }

    /// Refused in the test modes: pickers, Explorer, editors, consoles.
    fn may_spawn(&mut self) -> bool {
        if self.no_spawn {
            self.set_note("Test mode: nothing is opened or started.", Tone::Dim);
        }
        !self.no_spawn
    }

    /// Opens a file or folder in its program, unless in a test mode.
    fn open(&mut self, p: &Path) -> bool {
        if !self.may_spawn() {
            self.spawned.push(format!("open {}", p.display()));
            return true;
        }
        sys::open(p)
    }

    /// Writes `key = value` into options.ini.
    pub fn set_option(&mut self, key: &str, value: &str) {
        if !self.writable() {
            return;
        }
        if let Some(why) = ini::check(key, value) {
            self.set_note(capital(&why), Tone::Fixed);
            return;
        }
        match self.ini.set(key, value) {
            Ok(()) => {}
            Err(e) => self.set_note(format!("options.ini not written: {e}"), Tone::Fixed),
        }
    }

    /// A choice row's key and its values (what options.ini holds, and what the row shows), the value options.ini
    /// holds now added when it is none of them.
    pub fn choices(&self, item: Item) -> Option<(&'static str, Vec<(String, String)>)> {
        let list = |l: &[&str], key: &'static str| {
            let mut v: Vec<(String, String)> = l.iter().map(|s| ((*s).to_owned(), self.shown(item, s))).collect();
            let now = self.ini.get(key);
            if !v.iter().any(|c| c.0.eq_ignore_ascii_case(&now)) {
                let shown = self.shown(item, &now);
                v.push((now, shown));
            }
            Some((key, v))
        };
        match item {
            Item::FrameRate => list(crate::ini::frame_rates(), "frame_rate"),
            Item::Resolution => list(&RESOLUTIONS, "resolution"),
            Item::DisplayMode => list(&["window", "borderless"], "display_mode"),
            Item::Monitor => {
                let numbers = self.monitors.iter().map(|m| m.0.to_string()).collect::<Vec<_>>();
                let mut all = vec!["main"];
                all.extend(numbers.iter().map(String::as_str));
                list(&all, "monitor")
            }
            Item::Priority => list(&["normal", "above", "high"], "priority"),
            Item::DsTriggers => list(&["auto", "on", "off"], "ds_triggers"),
            Item::DsLightbar => list(&["default", "red", "amber", "white", "magenta", "off"], "ds_lightbar"),
            Item::StreamBudget => list(&BUDGETS, "stream_budget"),
            Item::WarmUp => list(&["used", "all"], "warm_up"),
            Item::MfgUnlocker => list(&["off", "on"], "mfg_unlocker"),
            Item::Extra(i) => {
                let e = &ini::EXTRAS[i];
                list(&e.values.iter().map(|v| v.0).collect::<Vec<_>>(), e.key)
            }
            _ => None,
        }
    }

    /// How a row shows the value `raw` .
    fn shown(&self, item: Item, raw: &str) -> String {
        match item {
            Item::StreamBudget if raw != "default" => format!("{raw} MB"),
            Item::Monitor if raw != "main" => match self.monitors.iter().find(|m| m.0.to_string() == raw) {
                Some((n, w, h)) => format!("Display {n} ({w}x{h})"),
                None => format!("Display {raw} (not connected)"),
            },
            Item::Monitor => "Main".into(),
            Item::Priority if raw == "above" => "Above normal".into(),
            Item::FrameRate if raw.eq_ignore_ascii_case("unlimited") => "Unlimited".into(),
            Item::FrameRate => format!("{raw} fps"),
            Item::Extra(i) => ini::EXTRAS[i]
                .values
                .iter()
                .find(|v| v.0.eq_ignore_ascii_case(raw))
                .map_or_else(|| capital(raw), |v| v.1.to_owned()),
            _ => capital(raw),
        }
    }

    /// Sets a choice row to its value at `at` in [`Self::choices`].
    pub fn choose(&mut self, item: Item, at: usize) {
        if let Some((key, list)) = self.choices(item) {
            if let Some((v, _)) = list.get(at) {
                let v = v.clone();
                if !self.ini.get(key).eq_ignore_ascii_case(&v) {
                    self.set_option(key, &v);
                }
            }
        }
    }

    /// A choice row's value one step on (`dir` 1) or back (-1), round.
    pub fn step(&mut self, item: Item, dir: i32) {
        match item {
            Item::SkipIntro => self.skip_intro = !self.skip_intro,
            _ => {
                if let Some((key, list)) = self.choices(item) {
                    let now = self.ini.get(key);
                    let at = list.iter().position(|c| c.0.eq_ignore_ascii_case(&now)).unwrap_or(0) as i32;
                    let next = (at + dir).rem_euclid(list.len() as i32) as usize;
                    self.choose(item, next);
                }
            }
        }
    }

    /// A row back to launch.ps1's default.
    pub fn reset(&mut self, item: Item) {
        match item {
            Item::Folder(i) => {
                let key = FOLDER_KEYS[i];
                let now = self.ini.get(key);
                if !Self::is_word(key, &now) {
                    self.folders[i] = Some(now);
                }
                self.set_option(key, ini::default_of(key));
            }
            Item::SkipIntro => self.skip_intro = true,
            _ => {
                if let Some((key, _)) = self.choices(item) {
                    if !self.ini.get(key).eq_ignore_ascii_case(ini::default_of(key)) {
                        self.set_option(key, ini::default_of(key));
                    }
                }
            }
        }
    }

    /// Every option of a page back to its default (the folders kept unless it is the FOLDERS page). How many
    /// changed.
    pub fn reset_page(&mut self, page: usize) -> usize {
        if !self.writable() {
            return 0;
        }
        let mut n = 0;
        for &item in PAGES[page].items {
            let key = match item {
                Item::Folder(i) => Some(FOLDER_KEYS[i]),
                _ => self.choices(item).map(|c| c.0),
            };
            if let Some(key) = key {
                if !self.ini.get(key).eq_ignore_ascii_case(ini::default_of(key)) {
                    self.reset(item);
                    n += 1;
                }
            }
        }
        n
    }

    /// Every option back to launch.ps1's default, the folders kept.
    pub fn reset_all(&mut self) {
        if !self.writable() {
            return;
        }
        let mut n = 0;
        for key in ini::KEYS.iter().map(|k| k.0).chain(ini::EXTRAS.iter().map(|e| e.key)) {
            if !FOLDER_KEYS.contains(&key) && !self.ini.get(key).eq_ignore_ascii_case(ini::default_of(key)) {
                if let Err(e) = self.ini.set(key, ini::default_of(key)) {
                    self.set_note(format!("options.ini not written: {e}"), Tone::Fixed);
                    return;
                }
                n += 1;
            }
        }
        self.set_note(format!("Every option is back to its default ({n} changed); the folders stay."), Tone::Now);
    }

    /// A folder row set to its folder (the one kept, else a new one picked), or back to its word.
    pub fn folder_mode(&mut self, i: usize, folder: bool) {
        let key = FOLDER_KEYS[i];
        let now = self.ini.get(key);
        let word = Self::is_word(key, &now);
        if folder && word {
            match self.folders[i].clone() {
                Some(f) => self.set_option(key, &f),
                None => self.browse_folder(i),
            }
        } else if !folder && !word {
            self.folders[i] = Some(now);
            self.set_option(key, ini::default_of(key));
        }
    }

    /// The folder a folder row stands for now (its default's, for the cache and data), if there is one.
    pub fn folder_path(&self, i: usize) -> Option<PathBuf> {
        let key = FOLDER_KEYS[i];
        let now = self.ini.get(key);
        if Self::is_word(key, &now) {
            let local = PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("larp");
            return match i {
                0 => Some(local.join("cache")),
                1 => Some(local.join("data")),
                _ => None,
            };
        }
        let p = PathBuf::from(&now);
        Some(if p.is_absolute() { p } else { self.paths.root.join(p) })
    }

    pub fn open_folder(&mut self, i: usize) {
        match self.folder_path(i) {
            Some(p) if p.is_dir() => {
                if !self.open(&p) {
                    self.set_note(format!("{} could not be opened.", p.display()), Tone::Fixed);
                }
            }
            Some(p) => self.set_note(format!("{} is not there (yet).", p.display()), Tone::Fixed),
            None => self.set_note("No folder set.", Tone::Dim),
        }
    }

    /// A folder as launch.ps1 reads it: a relative one is under the launcher's folder.
    pub fn under_root(&self, p: &str) -> PathBuf {
        let p = PathBuf::from(p);
        if p.is_absolute() { p } else { self.paths.root.join(p) }
    }

    /// What a picker answers: the test's answer in the test modes (none: nothing is shown), else the dialog's.
    fn pick(&mut self, folder: bool, title: &str, start: Option<&Path>) -> Option<PathBuf> {
        if self.no_spawn {
            let answer = self.test_pick.take();
            if answer.is_none() {
                self.may_spawn();
            }
            return answer;
        }
        sys::pick(folder, title, start)
    }

    pub fn browse_folder(&mut self, i: usize) {
        if !self.writable() {
            return;
        }
        let key = FOLDER_KEYS[i];
        let now = self.ini.get(key);
        let start = if Self::is_word(key, &now) { self.folders[i].clone() } else { Some(now) };
        let start = start.map(|s| self.under_root(&s));
        let Some(dir) = self.pick(true, FOLDER_LABELS[i], start.as_deref()) else { return };
        let text = dir.display().to_string();
        if text.contains([';', '#']) {
            // launch.ps1 cuts a line at ; or #.
            self.set_note("A folder with ; or # in its name cannot be read back from options.ini.", Tone::Fixed);
            return;
        }
        if i < 2 {
            let inside = |a: &Path, b: &Path| {
                let a = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_owned());
                let b = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_owned());
                a.to_string_lossy().to_lowercase().starts_with(&b.to_string_lossy().to_lowercase())
            };
            if inside(&dir, &self.paths.root) {
                self.set_note("The cache and data folders may not be inside the launcher's folder.", Tone::Fixed);
                return;
            }
        }
        self.folders[i] = Some(text.clone());
        self.set_option(key, &text);
        if self.note.is_none() {
            self.set_note(format!("{}: {text}", FOLDER_LABELS[i]), Tone::Now);
        }
    }

    pub fn browse_program(&mut self) {
        if !self.writable() {
            return;
        }
        let start = read_game(&self.paths.game_file).map(|g| self.under_root(&g));
        let Some(program) = self.pick(false, "The game's program", start.as_deref()) else { return };
        if !program.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")) {
            self.set_note(format!("{} is not a program (.exe)", file_name(&program)), Tone::Fixed);
            return;
        }
        // As configure.ps1 writes it: `Set-Content -Encoding utf8` (Windows PowerShell: a byte-order mark, CRLF).
        let text = format!("\u{FEFF}{}\r\n", program.display());
        match std::fs::write(&self.paths.game_file, text.as_bytes()) {
            Ok(()) => self.set_note("Saved in game-dir.txt.", Tone::Now),
            Err(e) => self.set_note(format!("game-dir.txt not written: {e}"), Tone::Fixed),
        }
    }

    fn spawn(&mut self, line: &str, what: Ended) -> std::io::Result<()> {
        if self.no_spawn {
            self.spawned.push(line.to_owned());
            return Err(std::io::Error::other("test mode: nothing is started"));
        }
        let tx = self.ended_tx.clone();
        let waker = self.waker.clone();
        sys::start(line, &self.paths.root, what, tx, move || {
            if let Some(w) = waker {
                w();
            }
        })
    }

    pub fn launch(&mut self, series_s: bool) {
        if self.game_running {
            self.set_note("The game is already running from here.", Tone::Fixed);
            return;
        }
        if let Err(why) = self.ready() {
            self.set_note(capital(&why), Tone::Fixed);
            return;
        }
        if !self.writable() {
            return;
        }
        let mut args = Vec::new();
        if series_s {
            args.push("-SeriesS");
        }
        if !self.skip_intro {
            args.push("-Intro");
        }
        // As the .cmd files: launch.ps1 in a console; it stays open with a pause only if the launch fails.
        let line = format!("{} || (pause & exit /b 1)", sys::powershell(&self.paths.launch, &args));
        match self.spawn(&line, Ended::Game) {
            Ok(()) => {
                self.game_running = true;
                self.minimise = true;
                self.set_note(format!("Started as Series {}. Log: logs\\play.log", if series_s { 'S' } else { 'X' }), Tone::Now);
            }
            Err(e) => self.set_note(format!("Could not start launch.ps1: {e}"), Tone::Fixed),
        }
    }

    fn run_script(&mut self, script: Script) {
        if self.script_running.is_some() {
            self.set_note("A script is already running in its own window.", Tone::Fixed);
            return;
        }
        if !self.writable() {
            return;
        }
        let (line, what) = match script {
            Script::Agility => (format!("{} & pause", sys::powershell(&self.paths.agility, &[])), "agility.ps1"),
            Script::ZipLogs => {
                if !self.paths.exe.is_file() {
                    self.set_note(if self.paths.release { "larp.exe is missing from bin." } else { "larp.exe is not built." }, Tone::Fixed);
                    return;
                }
                (format!("\"{}\" zip-logs & pause", self.paths.exe.display()), "larp.exe zip-logs")
            }
            Script::DryRun => {
                let mut args = vec!["-DryRun"];
                if !self.skip_intro {
                    args.push("-Intro");
                }
                (format!("{} & pause", sys::powershell(&self.paths.launch, &args)), "launch.ps1 -DryRun")
            }
        };
        match self.spawn(&line, Ended::Script(script)) {
            Ok(()) => {
                self.script_running = Some(script);
                let more = match script {
                    Script::ZipLogs => ": it says where the zip is",
                    Script::DryRun => ": it shows the command and its switches, and starts nothing",
                    Script::Agility => "",
                };
                self.set_note(format!("{what} is running in its own window{more}."), Tone::Now);
            }
            Err(e) => self.set_note(format!("Could not start {what}: {e}"), Tone::Fixed),
        }
    }

    /// The ends of launches and scripts since the last call, taken in.
    pub fn poll(&mut self) {
        while let Ok((what, code)) = self.ended_rx.try_recv() {
            match what {
                Ended::Game => {
                    self.game_running = false;
                    if code == 0 {
                        self.set_note("The game ended. Log: logs\\play.log", Tone::Now);
                    } else {
                        self.set_note("The launch ended with an error: see its console and logs\\play.log", Tone::Fixed);
                    }
                    self.ini = ini::Ini::load(&self.paths.ini);
                    self.restore = true;
                }
                Ended::Script(s) => {
                    self.script_running = None;
                    if s == Script::Agility {
                        if self.runtime_ready() {
                            self.set_note("The D3D12 runtime is in place.", Tone::Now);
                        } else {
                            self.set_note("agility.ps1 did not put the runtime in place: see its window.", Tone::Fixed);
                        }
                    }
                }
            }
        }
    }

    /// The game's settings.ini (the F10 menu's file) in the data folder options.ini names, or larp's own
    /// (`%LOCALAPPDATA%\larp\data`, as `larp-core` `config.rs` `default_dir`).
    fn settings_ini(&self) -> Option<PathBuf> {
        let named = self.ini.get("data_dir");
        let data = if named.eq_ignore_ascii_case("default") {
            PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("larp").join("data")
        } else if Path::new(&named).is_absolute() {
            PathBuf::from(named)
        } else {
            self.paths.root.join(named)
        };
        Some(data.join("7952987A").join("settings.ini"))
    }

    pub fn preset_file(&self, i: usize) -> PathBuf {
        self.paths.presets.join(format!("{}.ini", PRESETS[i]))
    }

    /// The first comment line of a preset file (what it is), if it has one.
    pub fn preset_blurb(&self, i: usize) -> Option<String> {
        let text = std::fs::read_to_string(self.preset_file(i)).ok()?;
        text.lines()
            .map(|l| l.trim_start_matches('\u{FEFF}').trim())
            .find(|l| l.starts_with(';') || l.starts_with('#'))
            .map(|l| l.trim_start_matches([';', '#']).trim().to_owned())
            .filter(|l| !l.is_empty())
    }

    /// Loads `presets\<name>.ini`, in the launcher preset form: `launcher.<key> = value` lines set
    /// options.ini (the keys this launcher has; `launcher.streamline = on` is the Streamline backend), the other
    /// `key = value` lines are the game's settings (settings.ini, the F10 menu's), and `game.* = default` sets
    /// every other setting there back to the game's default. A preset sets what it lists; the folders stay.
    pub fn load_preset(&mut self, i: usize) {
        let file = self.preset_file(i);
        let Ok(text) = std::fs::read_to_string(&file) else {
            let what = if i >= SLOT0 { "Empty: save into it first." } else { "Its file is missing from presets." };
            self.set_note(format!("{}: {what}", PRESETS[i]), Tone::Fixed);
            return;
        };
        if !self.writable() {
            return;
        }
        let mut options = 0usize;
        let mut skipped = Vec::new();
        let mut game: Vec<(String, String)> = Vec::new();
        let mut game_reset = false;
        let mut series_s = false;
        for line in text.lines() {
            let code = line.split([';', '#']).next().unwrap_or("").trim().trim_start_matches('\u{FEFF}');
            let Some((k, v)) = code.split_once('=') else { continue };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().trim_matches('"').to_owned());
            if k == "game.*" {
                game_reset = v.eq_ignore_ascii_case("default");
            } else if k == "launcher.*" {
                // Every option back to its default first (the folders stay).
                if v.eq_ignore_ascii_case("default") {
                    for key in ini::KEYS.iter().map(|k| k.0).chain(ini::EXTRAS.iter().map(|e| e.key)) {
                        if !FOLDER_KEYS.contains(&key) && !self.ini.get(key).eq_ignore_ascii_case(ini::default_of(key)) {
                            let _ = self.ini.set(key, ini::default_of(key));
                        }
                    }
                }
            } else if k == "launcher._console" {
                series_s = v.eq_ignore_ascii_case("s");
            } else if let Some(key) = k.strip_prefix("launcher.") {
                let (key, v) = if key == "streamline" {
                    ("fg_backend", if v.eq_ignore_ascii_case("on") { "streamline".to_owned() } else { "native".to_owned() })
                } else {
                    (key, v)
                };
                let known = ini::KEYS.iter().any(|k| k.0 == key) || ini::extra(key).is_some();
                if !known || FOLDER_KEYS.contains(&key) || ini::check(key, &v).is_some() {
                    skipped.push(key.to_owned());
                    continue;
                }
                if self.ini.set(key, &v).is_ok() {
                    options += 1;
                }
            } else if !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
                game.push((k, v));
            }
        }
        let name = PRESETS[i].to_owned();
        let _ = std::fs::write(self.paths.presets.join("selected.txt"), format!("{name}\r\n{}\r\n", if series_s { 's' } else { 'x' }));
        self.preset = Some((name, series_s));
        let mut said = format!("{} loaded: {options} options", PRESETS[i]);
        if !game.is_empty() || game_reset {
            match self.settings_ini().map(|p| (write_settings(&p, &game, game_reset), p)) {
                Some((Ok(n), _)) => said += &format!(", {n} game settings"),
                Some((Err(e), p)) => said += &format!("; game settings not written ({}: {e}): start the game once first", p.display()),
                None => said += "; no data folder for the game settings",
            }
        }
        if !skipped.is_empty() {
            said += &format!("; not for this launcher: {}", skipped.join(", "));
        }
        self.set_note(said, Tone::Now);
    }

    /// Saves options.ini's values (the folders left out) and the game's settings.ini as they stand into
    /// `presets\Slot <i+1>.ini`, which PRESETS loads back.
    pub fn save_slot(&mut self, i: usize) {
        if !self.writable() {
            return;
        }
        let mut out = "; Saved by the launcher: options.ini's values and the game's settings as they stood.\r\nlauncher.* = default\r\n".to_owned();
        out += &format!("launcher._console = {}\r\n", if self.plays_series_s() { 's' } else { 'x' });
        for key in ini::KEYS.iter().map(|k| k.0).chain(ini::EXTRAS.iter().map(|e| e.key)) {
            if !FOLDER_KEYS.contains(&key) {
                out += &format!("launcher.{key} = {}\r\n", self.ini.get(key));
            }
        }
        let mut game = 0usize;
        if let Some(text) = self.settings_ini().and_then(|p| std::fs::read_to_string(p).ok()) {
            out += "game.* = default\r\n";
            for line in text.lines() {
                let t = line.trim_start_matches('\u{FEFF}');
                if let Some((k, v)) = t.split_once(" = ") {
                    if !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
                        out += &format!("{k} = {}\r\n", v.trim());
                        game += 1;
                    }
                }
            }
        }
        let file = self.preset_file(SLOT0 + i);
        let _ = std::fs::create_dir_all(&self.paths.presets);
        match std::fs::write(&file, out.as_bytes()) {
            Ok(()) => self.set_note(format!("Saved into {}: the options and {game} game settings.", PRESETS[SLOT0 + i]), Tone::Now),
            Err(e) => self.set_note(format!("{} not written: {e}", file.display()), Tone::Fixed),
        }
    }

    pub fn open_presets(&mut self) {
        if !self.writable() {
            return;
        }
        let _ = std::fs::create_dir_all(&self.paths.presets);
        if !self.open(&self.paths.presets.clone()) {
            self.set_note("The presets folder could not be opened.", Tone::Fixed);
        }
    }

    fn open_env(&mut self) {
        if !self.writable() {
            return;
        }
        if !self.paths.env.is_file() {
            let text = "; env.ini: LARP_ switches for the game's program, one NAME=value a line, set last at each launch\r\n\
                        ; (over options.ini and play-set.txt). An empty value takes a switch away: LARP_DEFER=\r\n";
            if let Err(e) = std::fs::write(&self.paths.env, text) {
                self.set_note(format!("env.ini not written: {e}"), Tone::Fixed);
                return;
            }
        }
        if !self.open(&self.paths.env.clone()) {
            self.set_note("env.ini could not be opened.", Tone::Fixed);
        }
    }

    /// A row's button or a click on the row.
    pub fn activate(&mut self, item: Item) {
        match item {
            Item::Program => self.browse_program(),
            Item::Runtime => self.run_script(Script::Agility),
            Item::Folder(i) => self.browse_folder(i),
            Item::PlayX => self.launch(false),
            Item::PlayS => self.launch(true),
            Item::Logs => {
                if !self.writable() {
                    return;
                }
                let dir = self.paths.log.parent().map(Path::to_owned).unwrap_or_else(|| self.paths.root.clone());
                let _ = std::fs::create_dir_all(&dir);
                if !self.open(&dir) {
                    self.set_note("The logs folder could not be opened.", Tone::Fixed);
                }
            }
            Item::ZipLogs => self.run_script(Script::ZipLogs),
            Item::DryRun => self.run_script(Script::DryRun),
            Item::EnvIni => self.open_env(),
            Item::Preset(i) => self.load_preset(i),
            Item::SlotSave(i) => self.save_slot(i),
            Item::Log => {
                if !self.paths.log.is_file() {
                    self.set_note("No log yet: it is written at each launch.", Tone::Fixed);
                } else if !self.open(&self.paths.log.clone()) {
                    self.set_note("The log could not be opened.", Tone::Fixed);
                }
            }
            _ => self.step(item, 1),
        }
    }

    /// The row of `item` as it stands.
    pub fn row(&self, item: Item) -> Row {
        let later = "Saved in options.ini at once: used at the next start.";
        let action = |label: &str, button: &'static str, about: String, effect: String, tone: Tone, fixed: bool, value: String| Row {
            item,
            label: label.to_owned(),
            value,
            control: Control::Action(button),
            about,
            effect,
            tone,
            fixed,
            is_default: true,
        };
        match item {
            Item::Program => {
                let named = read_game(&self.paths.game_file);
                let (value, fixed, effect) = match named.as_deref().map(resolve_game) {
                    None => ("Not chosen".to_owned(), true, "Choose the game's program to play.".to_owned()),
                    Some(Ok(p)) => (short(&file_name(&p), 40), false, short(&p.display().to_string(), 70)),
                    Some(Err(e)) => ("Not found".to_owned(), true, capital(&e)),
                };
                action(
                    "Game program",
                    "Browse",
                    "The game's program (its .exe), kept in game-dir.txt in the launcher's folder; scripts\\launch.ps1 reads it. Browse opens a file picker at its folder.".into(),
                    effect,
                    if fixed { Tone::Fixed } else { Tone::Dim },
                    fixed,
                    value,
                )
            }
            Item::Runtime => {
                let ready = self.runtime_ready();
                let running = self.script_running == Some(Script::Agility);
                let value = if running { "Fetching\u{2026}" } else if ready { "Ready" } else { "Missing" };
                action(
                    "D3D12 runtime",
                    if ready { "Fetch again" } else { "Fetch" },
                    "Microsoft's D3D12 Agility SDK runtime 1.620.2 (D3D12Core.dll, d3d12SDKLayers.dll) in D3D12 beside larp.exe (bin\\D3D12 in a release, target\\release\\D3D12 in a source tree); without it the game stops at its start. Fetch runs agility.ps1 beside launch.ps1, which downloads it from nuget.org and checks each file's SHA-256 and Microsoft signature; safe to run again.".into(),
                    if ready { "Ready: both files are in place.".into() } else { "Missing: the game cannot start without it.".into() },
                    if ready { Tone::Now } else { Tone::Fixed },
                    !ready,
                    value.into(),
                )
            }
            Item::Folder(i) => {
                let key = FOLDER_KEYS[i];
                let now = self.ini.get(key);
                let word = Self::is_word(key, &now);
                let shown = if word { capital(&now) } else { short(&now, 48) };
                // Relative: under the launcher's folder, as launch.ps1 reads it.
                let missing = !word && !self.under_root(&now).is_dir();
                let no_saves = i == 5 && !word && !missing && !self.under_root(&now).join("7952987A").join("saves").is_dir();
                // fresh_save rewrites the saves in the data folder, so launch.ps1 refuses it with larp's shared one.
                let shared_data = i == 5 && !word && Self::is_word("data_dir", &self.ini.get("data_dir"));
                let (effect, tone, fixed) = if missing && i >= 2 {
                    ("That folder is not there.".to_owned(), Tone::Fixed, true)
                } else if no_saves {
                    ("No 7952987A\\saves in that folder: launch.ps1 refuses it.".to_owned(), Tone::Fixed, true)
                } else if shared_data {
                    ("Needs a Data folder of its own: launch.ps1 refuses it with the default one.".to_owned(), Tone::Fixed, true)
                } else {
                    (later.to_owned(), Tone::Later, false)
                };
                Row {
                    item,
                    label: FOLDER_LABELS[i].into(),
                    value: shown.clone(),
                    control: Control::Folder { i, word, shown },
                    about: if word { self.ini.help(key) } else { format!("{now}. {}", self.ini.help(key)) },
                    effect,
                    tone,
                    fixed,
                    is_default: word,
                }
            }
            Item::PlayX | Item::PlayS => {
                let s = item == Item::PlayS;
                let ready = self.ready();
                action(
                    if s { "Play as Series S" } else { "Play as Series X" },
                    "Play",
                    format!(
                        "Starts the game as {} does: launch.ps1 in a console of its own, with options.ini and game-dir.txt as they stand. The game sees a Series {}{}. The launcher minimises and comes back when the game ends.",
                        if s { "Play Series S.cmd" } else { "Play.cmd" },
                        if s { 'S' } else { 'X' },
                        if s { " (less memory, the Series S's picture)" } else { "" },
                    ),
                    match &ready {
                        Ok(_) => "Ready. The log is logs\\play.log, written anew at each launch.".into(),
                        Err(e) => capital(e),
                    },
                    if ready.is_ok() { Tone::Now } else { Tone::Fixed },
                    ready.is_err(),
                    if self.game_running { "Running\u{2026}".into() } else { "Play".into() },
                )
            }
            Item::SkipIntro => Row {
                item,
                label: "Skip intro".into(),
                value: if self.skip_intro { "On".into() } else { "Off".into() },
                control: Control::Toggle(self.skip_intro),
                about: "Starts at the game's menus, past its intro video (as Play.cmd does). Off: the intro plays, as Play.cmd -Intro.".into(),
                effect: "For the next launch from here.".into(),
                tone: Tone::Dim,
                fixed: false,
                is_default: self.skip_intro,
            },
            Item::Logs => action(
                "Logs folder",
                "Open",
                "The logs folder beside the launcher: play.log of the last launch.".into(),
                "Opens it in Explorer.".into(),
                Tone::Dim,
                false,
                "logs".into(),
            ),
            Item::ZipLogs => action(
                "Logs for a bug report",
                "Zip",
                "Runs larp.exe zip-logs: the game's logs, crash notes and settings in one zip, for a bug report. It says where the zip is.".into(),
                "Starts it in its own window.".into(),
                Tone::Dim,
                false,
                if self.script_running == Some(Script::ZipLogs) { "Working\u{2026}".into() } else { String::new() },
            ),
            Item::EnvIni => action(
                "Extra switches",
                "Open",
                "env.ini beside the launcher: LARP_ switches for the game's program, one NAME=value a line, set last at each launch, over options.ini and the play set. An empty value takes a switch away. Opens it (made when missing).".into(),
                if self.paths.env.is_file() { "env.ini: opens in the text editor.".into() } else { "env.ini is not made yet: made and opened.".into() },
                Tone::Dim,
                false,
                "env.ini".into(),
            ),
            Item::DryRun => action(
                "Check the launch",
                "Dry run",
                "Runs launch.ps1 -DryRun in a console of its own: it reads options.ini, game-dir.txt, play-set.txt and env.ini as a launch would, prints the command and every LARP_ switch it would start with, and starts nothing.".into(),
                "Shows the switches a launch would set; starts nothing.".into(),
                Tone::Dim,
                false,
                if self.script_running == Some(Script::DryRun) { "Working\u{2026}".into() } else { String::new() },
            ),
            Item::Log => action(
                "Log",
                "Open",
                "logs\\play.log in the launcher's folder: what the game's program writes as the game runs (its output and errors), written anew at each launch.".into(),
                if self.paths.log.is_file() { "Opens in the text editor.".into() } else { "Not written yet.".into() },
                Tone::Dim,
                false,
                "logs\\play.log".into(),
            ),
            Item::Preset(i) => {
                let there = self.preset_file(i).is_file();
                let slot = i >= SLOT0;
                action(
                    PRESETS[i],
                    "Load",
                    if slot {
                        format!("Loads what was saved into {}: options.ini's values and the game's settings (F10) as they stood.", PRESETS[i])
                    } else {
                        format!("Loads presets\\{}.ini: the options and game settings (F10) it lists; with launcher.* = default the other options go back to their defaults (the folders stay), with game.* = default the other game settings too. The game settings go into settings.ini in the data folder, so the game must have started once.", PRESETS[i])
                    },
                    if there { "Loads it: used at the next start.".into() } else if slot { "Empty.".into() } else { "Missing from presets.".into() },
                    if there { Tone::Later } else { Tone::Fixed },
                    !there,
                    if there { "Load".into() } else if slot { "Empty".into() } else { "Missing".into() },
                )
            }
            Item::SlotSave(i) => action(
                &format!("Save into {}", PRESETS[SLOT0 + i]),
                "Save",
                format!("Saves options.ini's values (not the folders) and the game's settings (F10) as they stand into presets\\{}.ini, which Load brings back.", PRESETS[SLOT0 + i]),
                if self.preset_file(SLOT0 + i).is_file() { "Saves over what is there.".into() } else { "Saves.".into() },
                Tone::Dim,
                false,
                "Save".into(),
            ),
            _ => {
                let (key, values) = self.choices(item).expect("a choice row");
                let now = self.ini.get(key);
                let at = values.iter().position(|c| c.0.eq_ignore_ascii_case(&now)).unwrap_or(0);
                let default_at = values.iter().position(|c| c.0.eq_ignore_ascii_case(ini::default_of(key)));
                let bad = ini::check(key, &now);
                let label = match item {
                    Item::FrameRate => "Frame rate",
                    Item::Resolution => "Resolution",
                    Item::DisplayMode => "Display mode",
                    Item::Monitor => "Display",
                    Item::Priority => "Process priority",
                    Item::DsTriggers => "Adaptive triggers",
                    Item::DsLightbar => "Light bar",
                    Item::WarmUp => "Pipeline warm-up",
                    Item::MfgUnlocker => "MFG Unlocker",
                    Item::Extra(i) => ini::EXTRAS[i].label,
                    _ => "Stream budget",
                };
                let effect = match (&bad, item) {
                    (Some(b), _) => capital(b),
                    (None, Item::MfgUnlocker) => match mfg_dll(&self.paths.exe) {
                        Some(found) => format!("winmm.dll found: {}. {later}", short(&found.display().to_string(), 60)),
                        None => "winmm.dll not found: get it from github.com/dashdogy/MFG-Unlocker and put it in bin\\mfg. Without it, on changes nothing.".into(),
                    },
                    (None, _) => later.to_owned(),
                };
                let style = style_of(key, &values);
                Row {
                    item,
                    label: label.into(),
                    value: values[at].1.clone(),
                    control: Control::Choice { key, values, at, default_at, style },
                    about: self.ini.help(key),
                    effect,
                    tone: if bad.is_some() { Tone::Fixed } else { Tone::Later },
                    fixed: bad.is_some(),
                    is_default: now.eq_ignore_ascii_case(ini::default_of(key)),
                }
            }
        }
    }
}

/// How a choice row of `key` with `values` is drawn.
fn style_of(key: &str, values: &[(String, String)]) -> Style {
    if values.len() == 2 {
        if let Some(off) = values.iter().position(|v| v.0.eq_ignore_ascii_case("off")) {
            return Style::Switch { on: 1 - off };
        }
    }
    if SLIDERS.contains(&key) {
        return Style::Slider;
    }
    let total: usize = values.iter().map(|v| v.1.chars().count()).sum();
    if values.len() <= 4 && total <= 30 && values.iter().all(|v| v.1.chars().count() <= 13) {
        return Style::Segments;
    }
    Style::Dropdown
}
