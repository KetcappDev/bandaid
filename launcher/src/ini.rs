//! `options.ini` as `scripts\launch.ps1` reads it: `key = value` lines, `;` or `#` starts a comment, a key left
//! out keeps launch.ps1's default. Read whole and written back whole, with only the value of a changed line
//! replaced: its comments, blank lines, spacing, line ends and byte-order mark stay as they were.
//!
//! The rows cover ray tracing, HDR detail, DualSense detail, frame generation pacing, DLSS preset, view distance
//! and display sync, each setting the switch launch.ps1 maps it to.

use std::path::{Path, PathBuf};

/// The keys launch.ps1 takes, with its defaults for a key left out.
pub const KEYS: [(&str, &str); 16] = [
    ("frame_rate", "60"),
    ("resolution", "default"),
    ("display_mode", "window"),
    ("monitor", "main"),
    ("priority", "high"),
    ("ds_triggers", "auto"),
    ("ds_lightbar", "default"),
    ("stream_budget", "default"),
    ("warm_up", "used"),
    ("mfg_unlocker", "off"),
    ("cache_dir", "default"),
    ("data_dir", "default"),
    ("dlss_dir", "none"),
    ("fsr_dir", "none"),
    ("streamline_dir", "none"),
    ("fresh_save", "off"),
];

/// A row of the launcher that sets one of the game's switches at the start (`scripts\launch.ps1`'s `$extra`
/// table holds the same keys and what each value sets).
pub struct Extra {
    pub key: &'static str,
    pub label: &'static str,
    pub default: &'static str,
    /// What options.ini holds, and what the row shows for it.
    pub values: &'static [(&'static str, &'static str)],
}

const ON_OFF_DEFAULT: &[(&str, &str)] = &[("default", "Default"), ("on", "On"), ("off", "Off")];

pub const EXTRAS: [Extra; 49] = [
    Extra { key: "first_person", label: "First person", default: "default", values: &[("default", "Default (F10)"), ("off", "Off"), ("on", "On")] },
    Extra { key: "nvapi_cvv", label: "Card memory the CPU sees", default: "off", values: &[("off", "Off"), ("on", "On (NVAPI)")] },
    // PICTURE
    Extra { key: "hdr", label: "HDR", default: "off", values: &[("off", "Off (SDR)"), ("on", "HDR10")] },
    Extra { key: "hdr_auto", label: "Windows HDR switched by the game", default: "off", values: &[("off", "Off (leave it)"), ("on", "On")] },
    Extra { key: "hdr_paper_white", label: "HDR paper white", default: "150", values: &[("80", "80 nits"), ("100", "100 nits"), ("150", "150 nits"), ("200", "200 nits"), ("250", "250 nits"), ("300", "300 nits"), ("400", "400 nits")] },
    Extra { key: "hdr_max_nits", label: "HDR peak brightness", default: "display", values: &[("display", "The display's"), ("400", "400 nits"), ("600", "600 nits"), ("800", "800 nits"), ("1000", "1000 nits"), ("1500", "1500 nits"), ("2000", "2000 nits"), ("4000", "4000 nits")] },
    Extra { key: "hdr_tonemap", label: "HDR tone mapping", default: "game", values: &[("game", "The game's"), ("renodrt", "RenoDRT"), ("renodx", "RenoDX"), ("psychov", "PsychoV"), ("aces", "ACES"), ("dice", "DICE"), ("reinhard", "Reinhard"), ("off", "Off")] },
    Extra { key: "hud_placement", label: "HUD placement", default: "default", values: &[("default", "Default (F10)"), ("centered", "Centered"), ("edges", "Radar at the screen's edge")] },
    Extra { key: "hud_scale", label: "HUD scale", default: "default", values: &[("default", "Default (F10)"), ("50%", "50%"), ("75%", "75%"), ("100%", "100%"), ("125%", "125%"), ("150%", "150%")] },
    Extra { key: "vsync", label: "V-Sync", default: "default", values: ON_OFF_DEFAULT },
    Extra { key: "no_tearing", label: "No tearing", default: "default", values: ON_OFF_DEFAULT },
    Extra { key: "background_fps", label: "Frame rate in the background", default: "default", values: &[("default", "Default"), ("off", "Paused"), ("10", "10"), ("15", "15"), ("30", "30"), ("60", "60")] },
    Extra { key: "view_distance", label: "View distance", default: "1.00", values: &[("0.75", "0.75x"), ("1.00", "1.00x (the game's)"), ("1.25", "1.25x"), ("1.50", "1.50x"), ("2.00", "2.00x")] },
    // UPSCALING
    Extra { key: "upscaler", label: "Upscaler", default: "default", values: &[("default", "Default (F10)"), ("dlss", "NVIDIA DLSS"), ("dlss-rr", "DLSS Ray Reconstruction"), ("fsr", "AMD FSR"), ("dittosr", "DittoSR"), ("off", "Off")] },
    Extra { key: "upscaler_quality", label: "Upscaler quality", default: "default", values: &[("default", "Default (F10)"), ("dlaa", "DLAA (native)"), ("ultra-quality", "Ultra quality"), ("quality", "Quality"), ("balanced", "Balanced"), ("performance", "Performance"), ("ultra-performance", "Ultra performance")] },
    Extra { key: "dlss_preset", label: "DLSS preset", default: "default", values: &[("default", "Default"), ("j", "J"), ("k", "K"), ("l", "L"), ("m", "M")] },
    Extra { key: "sharpening", label: "Sharpening", default: "default", values: &[("default", "Default (F10)"), ("off", "Off"), ("0.1", "0.1"), ("0.2", "0.2"), ("0.3", "0.3"), ("0.4", "0.4"), ("0.5", "0.5"), ("0.6", "0.6"), ("0.7", "0.7"), ("0.8", "0.8"), ("0.9", "0.9"), ("1", "1")] },
    Extra { key: "rr_model", label: "RR model", default: "default", values: &[("default", "Default"), ("d", "D"), ("e", "E"), ("f", "F")] },
    Extra { key: "frame_generation", label: "Frame generation", default: "default", values: &[("default", "Default (F10)"), ("off", "Off"), ("2x", "2x"), ("3x", "3x"), ("4x", "4x")] },
    Extra { key: "frame_generator", label: "Frame generator", default: "default", values: &[("default", "Default (F10)"), ("dlss", "NVIDIA DLSS"), ("fsr", "AMD FSR"), ("mvfg", "MVFG"), ("ditto", "Ditto"), ("skodar", "Skodar")] },
    Extra { key: "fg_backend", label: "Frame gen. backend", default: "native", values: &[("native", "Native"), ("streamline", "NVIDIA Streamline")] },
    Extra { key: "fg_target", label: "Frame gen. target", default: "off", values: &[("off", "Off"), ("auto", "Auto"), ("60", "60"), ("90", "90"), ("120", "120"), ("144", "144"), ("165", "165"), ("240", "240")] },
    Extra { key: "fg_min_fps", label: "Frame gen. lowest base rate", default: "off", values: &[("off", "Off"), ("30", "30"), ("40", "40"), ("50", "50"), ("60", "60")] },
    // RAY TRACING
    Extra { key: "rt_experimental", label: "Experimental ray tracing", default: "default", values: &[("default", "Default"), ("off", "Off"), ("on", "On")] },
    Extra { key: "rt_ultra", label: "RT Ultra", default: "default", values: &[("default", "Default"), ("off", "Off"), ("auto", "Auto (Crisp)"), ("crisp", "Crisp"), ("max", "Max"), ("raw", "Raw"), ("rr", "For Ray Reconstruction")] },
    Extra { key: "rt_q3_probes", label: "RT probes", default: "default", values: &[("default", "Default"), ("32", "32"), ("16", "16"), ("8", "8")] },
    Extra { key: "rr_rt_blend", label: "RR blend of ray tracing", default: "default", values: &[("default", "Default"), ("off", "Off"), ("0", "0"), ("0.5", "0.5"), ("0.75", "0.75")] },
    Extra { key: "hair_tile_shadows", label: "Hair shadows", default: "default", values: ON_OFF_DEFAULT },
    Extra { key: "weather_fix", label: "Weather and season fixes", default: "default", values: ON_OFF_DEFAULT },
    Extra { key: "aniso_16", label: "16x texture filtering", default: "default", values: ON_OFF_DEFAULT },
    Extra { key: "kept_textures", label: "Kept textures", default: "default", values: &[("default", "Default"), ("512", "512 MB"), ("1024", "1024 MB"), ("2048", "2048 MB"), ("4096", "4096 MB")] },
    // EFFECTS
    Extra { key: "exposure", label: "Exposure", default: "default", values: &[("default", "Default (F10)"), ("-2.0", "-2.0 EV"), ("-1.5", "-1.5 EV"), ("-1.0", "-1.0 EV"), ("-0.75", "-0.75 EV"), ("-0.5", "-0.5 EV"), ("-0.25", "-0.25 EV"), ("0.0", "Off"), ("+0.25", "+0.25 EV"), ("+0.5", "+0.5 EV"), ("+0.75", "+0.75 EV"), ("+1.0", "+1.0 EV"), ("+1.5", "+1.5 EV"), ("+2.0", "+2.0 EV")] },
    Extra { key: "texture_detail", label: "Texture detail", default: "default", values: &[("default", "Default (F10)"), ("full", "Full"), ("1-down", "1 level down"), ("2-down", "2 levels down")] },
    Extra { key: "vignette", label: "Vignette", default: "on", values: &[("on", "On"), ("off", "Off")] },
    Extra { key: "depth_of_field", label: "Depth of field", default: "on", values: &[("on", "On"), ("off", "Off")] },
    // CONTROLLER
    Extra { key: "ds_haptics", label: "DualSense haptics", default: "default", values: &[("default", "On"), ("off", "Off")] },
    Extra { key: "ds_haptics_gain", label: "Haptics strength", default: "default", values: &[("default", "Default"), ("8", "8 dB"), ("12", "12 dB"), ("16", "16 dB"), ("20", "20 dB"), ("24", "24 dB")] },
    Extra { key: "ds_trigger_strength", label: "Trigger resistance", default: "default", values: &[("default", "Default"), ("strong", "Strong"), ("medium", "Medium"), ("weak", "Weak"), ("off", "Off")] },
    Extra { key: "ds_trigger_rumble", label: "Trigger rumble", default: "default", values: &[("default", "The game's"), ("wall", "On hitting walls too")] },
    // KEYBOARD
    Extra { key: "mouse_sensitivity", label: "Look sensitivity", default: "default", values: &[("0.1", "0.1"), ("0.25", "0.25"), ("0.5", "0.5"), ("0.75", "0.75"), ("default", "1.0"), ("1.25", "1.25"), ("1.5", "1.5"), ("2", "2.0"), ("3", "3.0")] },
    Extra { key: "mouse_invert", label: "Invert mouse Y", default: "off", values: &[("off", "Off"), ("on", "On")] },
    Extra { key: "vehicle_camera", label: "Vehicle camera", default: "auto", values: &[("auto", "Centre after 1.5 s"), ("off", "Stay where turned"), ("on", "The game's")] },
    Extra { key: "prompts", label: "Button prompts", default: "auto", values: &[("auto", "Auto"), ("keys", "Key caps"), ("playstation", "PlayStation"), ("xbox", "Xbox")] },
    // PLAY
    Extra { key: "movies", label: "Movies", default: "play", values: &[("play", "Play"), ("intro", "Skip the intro"), ("logos", "Skip logos and intros"), ("all", "Skip all")] },
    Extra { key: "log_level", label: "Log detail", default: "full", values: &[("full", "Full (for bug reports)"), ("warnings", "Warnings only")] },
    Extra { key: "gpu_debug", label: "Card crash breadcrumbs", default: "off", values: &[("off", "Off"), ("on", "On")] },
    Extra { key: "play_set", label: "Speed-ups", default: "on", values: &[("on", "On (play set)"), ("off", "Off (the program's own)")] },
    Extra { key: "overlay", label: "Performance panel at start", default: "on", values: &[("on", "On (F9)"), ("off", "Off")] },
    Extra { key: "menu_look", label: "Panel look", default: "oplite", values: &[("oplite", "New"), ("ours", "Classic")] },
];

/// The row of `key`, if it is one of [`EXTRAS`].
pub fn extra(key: &str) -> Option<&'static Extra> {
    EXTRAS.iter().find(|e| e.key == key)
}

/// What launch.ps1's default for `key` is.
pub fn default_of(key: &str) -> &'static str {
    KEYS.iter().find(|k| k.0 == key).map(|k| k.1).or_else(|| extra(key).map(|e| e.default)).unwrap_or("")
}

/// The file as the repository has it, with launch.ps1's defaults: written when there is no options.ini, and the
/// source of the help text for a key whose comment is missing from the file.
pub const TEMPLATE: &str = "\
; What the launcher (Bandaid.exe) and scripts\\launch.ps1 start the game with: read at each launch.
; The speed-ups we play with come from play-set.txt beside this file; env.ini's LARP_ lines go last.

; Frames a second the game aims for: 20 to 144, or unlimited. The game's own is 30. It wins over the
; frame-rate cap of the menu in the game (F10).
frame_rate = 60

; The game's output size: default (F10's choice, else the largest size that fits your main screen),
; or a size, as 1920x1080. 3440x1440 and 5120x1440 run natively ultrawide.
resolution = default

; How the game's window starts: window (a window with a frame) or borderless (a borderless
; window over its whole monitor). Alt+Enter in the game switches between the two at any time.
display_mode = window

; Which display the game's window opens on: main, or a display's number as Windows numbers
; them (Settings > System > Display: 2, 3).
monitor = main

; The priority Windows gives the game's process: normal, above or high. High keeps the game's
; threads ahead of other programs when every core is busy.
priority = high

; The game's budget for streamed textures and geometry in MB: default, or a number lower than
; the game's own (6236 as a Series X, 3977 as a Series S), as 2000, for a card whose memory fills.
stream_budget = default

; Which compiled pipelines the start prepares: used (those earlier runs drew with: a quick start)
; or all (every pipeline the game is known to make: a longer first start, no compiling in play).
warm_up = used

; MFG Unlocker (a third party's winmm.dll, github.com/dashdogy/MFG-Unlocker; not shipped): on loads
; it, for DLSS frame generation on RTX 20 and 30 cards. off: not loaded.
mfg_unlocker = off

; A DualSense's adaptive triggers: auto (on whenever a DualSense is connected), on or off.
ds_triggers = auto

; The light bar of a DualSense or DualShock 4: default (magenta), red, amber, white, magenta, or off.
ds_lightbar = default

; The view from the character's eyes, on foot and driving: default (the F10 menu's choice), off or
; on. F7 switches it in the game too.
first_person = default

; Card memory the processor can write directly, through NVIDIA's NVAPI, where Direct3D 12 has none
; of its own (RTX 20 cards on Windows 10): off or on.
nvapi_cvv = off

; HDR10 output: off, or on (Windows' HDR must be on for the display).
hdr = off

; With HDR on: off leaves Windows' HDR switch as it is; on lets the game turn Windows' HDR on for
; itself and back off when it ends. This changes a Windows display setting while the game runs.
hdr_auto = off

; With HDR on: the brightness of white paper and the HUD, in nits.
hdr_paper_white = 150

; With HDR on: the brightest the picture goes, display (what Windows reports) or a number of nits.
hdr_max_nits = display

; With HDR on: the tone mapping before the HUD: game (the game's own), renodrt, renodx, psychov,
; aces, dice, reinhard, or off.
hdr_tonemap = game

; Where the radar sits on an ultrawide output: default (the F10 menu's choice), centered, or edges.
hud_placement = default

; The radar's size on an ultrawide output: default, 50%, 75%, 100%, 125% or 150%.
hud_scale = default

; V-Sync: default (the program's), on or off.
vsync = default

; Presents that never tear, without V-Sync's wait: default, on or off.
no_tearing = default

; Frames a second while the game's window is not in front: default, off (paused), or a number.
background_fps = default

; How far detail reaches: 1.00 is the game's own; higher shows more at a distance and costs the
; processor and the card more.
view_distance = 1.00

; The upscaler: default (F10's choice), dlss, dlss-rr (with Ray Reconstruction), fsr, dittosr or off.
upscaler = default

; The size the game renders at before upscaling: default (F10's), dlaa (native), ultra-quality,
; quality, balanced, performance or ultra-performance.
upscaler_quality = default

; DLSS's model: default, or j, k, l, m.
dlss_preset = default

; Sharpening after the upscaler: default (F10's), off, or 0.1 to 1.
sharpening = default

; Ray Reconstruction's model: default, d, e or f.
rr_model = default

; Frame generation: default (F10's), off, 2x, 3x or 4x. Made frames are not rendered frames.
frame_generation = default

; Who makes the frames: default (F10's), dlss, fsr, mvfg, ditto, or skodar (DLSS frame generation
; through NVIDIA Streamline: needs the Streamline folder below).
frame_generator = default

; How DLSS frame generation is driven: native, or streamline (NVIDIA Streamline's own pacing).
fg_backend = native

; With frame generation: the shown frame rate to aim for: off, auto, or a number.
fg_target = off

; With frame generation: below this many rendered frames a second it turns itself off: off or a number.
fg_min_fps = off

; Experimental ray tracing (more rays where the console has few): default (the program decides by
; the card's memory), off or on.
rt_experimental = default

; RT Ultra: default, off, auto (crisp), crisp, max, raw, or rr (tuned for Ray Reconstruction).
rt_ultra = default

; Ray-traced light probes: default, 32, 16 or 8.
rt_q3_probes = default

; With Ray Reconstruction: how its picture blends with the ray tracing: default, off, 0, 0.5 or 0.75.
rr_rt_blend = default

; Shadows of hair in the tiled shadow pass: default, on or off.
hair_tile_shadows = default

; Dynamic weather and season fixes: default, on or off.
weather_fix = default

; 16x anisotropic texture filtering: default, on or off. Changing it makes the driver build its
; pipelines again at the next start.
aniso_16 = default

; Card memory kept for textures in MB: default, or a number.
kept_textures = default

; Brightness correction: default (F10's), or -2.0 to +2.0 EV; 0.0 turns the game's own off.
exposure = default

; Texture detail: default (F10's), full, 1-down or 2-down.
texture_detail = default

; The darkening at the picture's edges: on or off.
vignette = on

; Depth of field (the blur of what is out of focus): on or off.
depth_of_field = on

; A DualSense's haptics: default (on) or off.
ds_haptics = default

; A DualSense's haptics strength: default, or 8 to 24 dB.
ds_haptics_gain = default

; The resistance of a DualSense's adaptive triggers: default, strong, medium, weak or off.
ds_trigger_strength = default

; Trigger rumble: default (the game's), or wall (also when hitting walls).
ds_trigger_rumble = default

; Mouse look speed: 0.1 to 3; default is 1.0.
mouse_sensitivity = default

; Mouse Y inverted: off or on.
mouse_invert = off

; The camera behind a vehicle after you turn it with the mouse: auto (centres after 1.5 s), off
; (stays where turned) or on (the game's own).
vehicle_camera = auto

; Button prompts: auto, keys (key caps), playstation or xbox.
prompts = auto

; The game's movies: play, intro (skip the intro), logos (skip logos and intros) or all (skip all).
movies = play

; The log (logs\\play.log): full (for bug reports) or warnings (warnings only).
log_level = full

; Breadcrumbs that name the card's command when the card crashes (Direct3D 12 DRED): off or on.
; Costs a little card time.
gpu_debug = off

; The speed-ups we play with (play-set.txt): on, or off to start the program with its own defaults.
play_set = on

; The performance panel (F9) at the start: on or off.
overlay = on

; The look of the performance panel and menus: oplite (the new look) or ours (the classic one).
menu_look = oplite

; Folders: default/none, or a folder. By default the shader cache is the shared one
; (%LOCALAPPDATA%\\larp-epoch3-frontier\\cache-v06) and the game's saves and settings go to %LOCALAPPDATA%\\larp\\data.
cache_dir = default
data_dir = default

; Where the upscalers' and NVIDIA Streamline's files are (nvngx_dlss.dll; FSR's DLLs; sl.interposer.dll
; and the other sl.*.dll for Skodar and Streamline frame generation).
dlss_dir = none
fsr_dir = none
streamline_dir = none

; Before each launch, put this folder's 7952987A\\saves back into the data folder; needs a data_dir of its own.
; off: the saves are left as they are.
fresh_save = off
";

pub struct Ini {
    pub path: PathBuf,
    lines: Vec<String>,
    crlf: bool,
    bom: bool,
    /// The file is not there (yet): the template stands in for it.
    pub missing: bool,
}

/// Where a line's comment starts (launch.ps1: `[;#].*$`), or its end.
fn comment_at(line: &str) -> usize {
    line.find([';', '#']).unwrap_or(line.len())
}

/// A value line's key (lower case, as launch.ps1 takes it) and value (unquoted), or `None` for a blank or comment
/// line. A line with text but no `=` gives the key with no value.
fn parse(line: &str) -> Option<(String, Option<String>)> {
    let code = line[..comment_at(line)].trim();
    if code.is_empty() {
        return None;
    }
    match code.split_once('=') {
        Some((k, v)) => Some((k.trim().to_ascii_lowercase(), Some(v.trim().trim_matches('"').to_owned()))),
        None => Some((code.to_ascii_lowercase(), None)),
    }
}

fn split_lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).to_owned()).collect();
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

impl Ini {
    pub fn load(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => {
                let bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
                let text = String::from_utf8_lossy(if bom { &bytes[3..] } else { &bytes }).into_owned();
                let crlf = text.contains("\r\n") || !text.contains('\n');
                Self { path: path.to_owned(), lines: split_lines(&text), crlf, bom, missing: false }
            }
            Err(_) => Self { path: path.to_owned(), lines: split_lines(TEMPLATE), crlf: true, bom: false, missing: true },
        }
    }

    /// The value launch.ps1 would take for `key` (its last line), or its default.
    pub fn get(&self, key: &str) -> String {
        self.lines
            .iter()
            .filter_map(|l| parse(l))
            .filter(|(k, _)| k == key)
            .filter_map(|(_, v)| v)
            .last()
            .unwrap_or_else(|| default_of(key).to_owned())
    }

    /// What launch.ps1 would refuse: lines that are not an option, and values outside its rules.
    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        for line in &self.lines {
            if let Some((k, v)) = parse(line) {
                if v.is_none() || !(KEYS.iter().any(|(key, _)| *key == k) || extra(&k).is_some()) {
                    out.push(format!("options.ini: not an option: {}", line.trim()));
                }
            }
        }
        for key in KEYS.iter().map(|k| k.0).chain(EXTRAS.iter().map(|e| e.key)) {
            if let Some(why) = check(key, &self.get(key)) {
                out.push(format!("options.ini: {why}"));
            }
        }
        out
    }

    /// Sets `key` to `value`: the last line of the key has its value replaced (its spacing, quotes and comment
    /// kept); a key with no line gets one at the end. Then writes the file.
    pub fn set(&mut self, key: &str, value: &str) -> std::io::Result<()> {
        let at = self.lines.iter().rposition(|l| parse(l).is_some_and(|(k, v)| k == key && v.is_some()));
        match at {
            Some(i) => {
                let line = &self.lines[i];
                let cut = comment_at(line);
                let (code, comment) = line.split_at(cut);
                let eq = code.find('=').unwrap_or(code.len());
                let after = &code[eq + 1..];
                let lead = &after[..after.len() - after.trim_start().len()];
                let trail = if comment.is_empty() { "" } else { &after[after.trim_end().len()..] };
                let quoted = after.trim().starts_with('"');
                let v = if quoted { format!("\"{value}\"") } else { value.to_owned() };
                let lead = if lead.is_empty() { " " } else { lead };
                self.lines[i] = format!("{}={lead}{v}{trail}{comment}", &code[..eq]);
            }
            None => self.lines.push(format!("{key} = {value}")),
        }
        self.save()
    }

    fn save(&mut self) -> std::io::Result<()> {
        let end = if self.crlf { "\r\n" } else { "\n" };
        let mut text = String::new();
        if self.bom {
            text.push('\u{FEFF}');
        }
        for l in &self.lines {
            text.push_str(l);
            text.push_str(end);
        }
        let tmp = self.path.with_extension("ini.tmp");
        std::fs::write(&tmp, text.as_bytes())?;
        std::fs::rename(&tmp, &self.path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })?;
        self.missing = false;
        Ok(())
    }

    /// The comment over `key`'s line in the file (the block of `;` lines above it, past the other keys of its
    /// group), as one paragraph; the template's when the file has none.
    pub fn help(&self, key: &str) -> String {
        help_in(&self.lines, key).unwrap_or_else(|| help_in(&split_lines(TEMPLATE), key).unwrap_or_default())
    }
}

fn help_in(lines: &[String], key: &str) -> Option<String> {
    let at = lines.iter().rposition(|l| parse(l).is_some_and(|(k, _)| k == key))?;
    let mut i = at;
    // Up past the other value lines of its group.
    while i > 0 && parse(&lines[i - 1]).is_some() {
        i -= 1;
    }
    let mut block = Vec::new();
    while i > 0 {
        let t = lines[i - 1].trim();
        if t.starts_with(';') || t.starts_with('#') {
            block.push(t.trim_start_matches([';', '#']).trim().to_owned());
            i -= 1;
        } else {
            break;
        }
    }
    if block.is_empty() {
        return None;
    }
    block.reverse();
    Some(block.join(" "))
}

/// launch.ps1's rule for `key`, or `None` when `value` passes (`-notin` and `-notmatch` take any case).
pub fn check(key: &str, value: &str) -> Option<String> {
    let v = value.to_ascii_lowercase();
    if let Some(e) = extra(key) {
        let listed = e.values.iter().any(|(text, _)| text.eq_ignore_ascii_case(&v));
        let all = e.values.iter().map(|(text, _)| *text).collect::<Vec<_>>().join(", ");
        return (!listed).then(|| format!("{key} is one of {all}, not {value}"));
    }
    let digits = |s: &str, min: usize, max: usize| {
        s.len() >= min && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit()) && !s.starts_with('0')
    };
    match key {
        "frame_rate" if !frame_rates().iter().any(|r| r.eq_ignore_ascii_case(&v)) => {
            Some(format!("frame_rate is {FPS_MIN} to {FPS_MAX} or unlimited, not {value}"))
        }
        "warm_up" if !["used", "all"].contains(&v.as_str()) => Some(format!("warm_up is used or all, not {value}")),
        "monitor" if v != "main" && !digits(&v, 1, 2) => Some(format!("monitor is main or a display's number (as 2), not {value}")),
        "priority" if !["normal", "above", "high"].contains(&v.as_str()) => {
            Some(format!("priority is normal, above or high, not {value}"))
        }
        "ds_triggers" if !["auto", "on", "off"].contains(&v.as_str()) => {
            Some(format!("ds_triggers is auto, on or off, not {value}"))
        }
        "ds_lightbar" if !["default", "red", "amber", "white", "magenta", "off"].contains(&v.as_str()) => {
            Some(format!("ds_lightbar is default, red, amber, white, magenta or off, not {value}"))
        }
        "display_mode" if !["window", "borderless"].contains(&v.as_str()) => {
            Some(format!("display_mode is window or borderless, not {value}"))
        }
        "mfg_unlocker" if !["off", "on"].contains(&v.as_str()) => Some(format!("mfg_unlocker is off or on, not {value}")),
        "stream_budget" if v != "default" && !digits(&v, 1, 7) => {
            Some(format!("stream_budget is default or a number of MB (as 2000), not {value}"))
        }
        "resolution"
            if v != "default"
                && !v.split_once('x').is_some_and(|(w, h)| digits(w, 3, 5) && digits(h, 3, 5)) =>
        {
            Some(format!("resolution is default or a size (as 1920x1080), not {value}"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_keeps_layout() {
        let dir = std::env::temp_dir().join(format!("bandaid-ini-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("options.ini");
        let text = "; head\r\n\r\n; rate\r\nframe_rate   =  60   ; note\r\nresolution = \"default\"\r\n";
        std::fs::write(&path, text).unwrap();
        let mut ini = Ini::load(&path);
        assert_eq!(ini.get("frame_rate"), "60");
        assert_eq!(ini.get("resolution"), "default");
        assert_eq!(ini.get("cache_dir"), "default");
        assert_eq!(ini.help("frame_rate"), "rate");
        ini.set("frame_rate", "40").unwrap();
        ini.set("resolution", "2560x1080").unwrap();
        ini.set("fsr_dir", "D:\\fsr").unwrap();
        let out = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            out,
            "; head\r\n\r\n; rate\r\nframe_rate   =  40   ; note\r\nresolution = \"2560x1080\"\r\nfsr_dir = D:\\fsr\r\n"
        );
        assert!(ini.problems().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rules() {
        assert!(check("frame_rate", "500").is_some());
        assert!(check("frame_rate", "19").is_some());
        assert!(check("frame_rate", "36").is_none());
        assert!(check("frame_rate", "unlimited").is_none());
        assert!(check("frame_rate", "30").is_none());
        assert!(check("stream_budget", "0").is_some());
        assert!(check("stream_budget", "2000").is_none());
        assert!(check("resolution", "3440x1440").is_none());
        assert!(check("resolution", "Default").is_none());
        assert!(check("resolution", "34x1440").is_some());
    }

    #[test]
    fn extras_are_whole() {
        let lines = split_lines(TEMPLATE);
        for e in &EXTRAS {
            assert!(e.values.iter().any(|(v, _)| *v == e.default), "{}: default not listed", e.key);
            assert!(check(e.key, e.default).is_none());
            assert!(check(e.key, "no such value").is_some());
            assert!(!KEYS.iter().any(|k| k.0 == e.key), "{}: also in KEYS", e.key);
            assert!(help_in(&lines, e.key).is_some_and(|h| !h.is_empty()), "{}: no help in the template", e.key);
            let line = lines.iter().filter_map(|l| parse(l)).find(|(k, _)| k == e.key);
            assert_eq!(line.and_then(|(_, v)| v).as_deref(), Some(e.default), "{}: template value", e.key);
        }
    }

    #[test]
    fn template_help() {
        let lines = split_lines(TEMPLATE);
        assert!(help_in(&lines, "cache_dir").unwrap().starts_with("Folders: default/none"));
        assert!(help_in(&lines, "fsr_dir").unwrap().starts_with("Where the upscalers"));
    }
}

/// The frame-rate cap's range in options.ini (the launcher's slider): every whole number between, then unlimited.
pub const FPS_MIN: u32 = 20;
pub const FPS_MAX: u32 = 144;

/// The values the frame-rate slider stops at, in order.
pub fn frame_rates() -> &'static [&'static str] {
    static LIST: std::sync::OnceLock<Vec<&'static str>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        let mut v: Vec<&'static str> = (FPS_MIN..=FPS_MAX).map(|n| &*Box::leak(n.to_string().into_boxed_str())).collect();
        v.push("unlimited");
        v
    })
}
