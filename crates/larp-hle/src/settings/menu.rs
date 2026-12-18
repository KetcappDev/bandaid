//! The settings menu over the game: toggled with F10, driven by a pad's
//! d-pad or left stick, A and B and the shoulders, or by the keyboard's
//! arrows, Enter, Escape, Tab and the page keys (`crate::modules::gameinput`
//! gives the buttons held at each of its polls). While it is open, and
//! until everything is let go after it closes, the title is given no pad
//! or keyboard input. Drawn by `larp_gpu::overlay`.

use std::time::{Duration, Instant};

use larp_game::settings::{Page, Target, When};
use larp_gpu::overlay::{self, Band, Panel, Row, Span, Tone};

use crate::modules::gameinput::mouse;

use super::{Pick, QUEUED, State, file, save, share, state};

/// The menu's actions, as bits of what is held.
pub const UP: u32 = 1;
pub const DOWN: u32 = 2;
pub const LEFT: u32 = 4;
pub const RIGHT: u32 = 8;
pub const CONFIRM: u32 = 0x10;
pub const BACK: u32 = 0x20;
pub const PREV_PAGE: u32 = 0x40;
pub const NEXT_PAGE: u32 = 0x80;
pub const TOGGLE: u32 = 0x100;
/// Not the menu's: F7 switches the `first_person` option, menu open or not.
pub const FIRST_PERSON: u32 = 0x200;
/// The row picked back to its default (X on a pad, Space).
pub const RESET: u32 = 0x400;
/// Every option of the tab back to its default, asked first (Y on a pad, F).
pub const RESET_ALL: u32 = 0x800;

/// Whether the last press came from a pad (the new look shows its buttons).
pub fn from_pad(pad: bool) {
    if let Some(s) = state().as_mut() {
        s.menu.look.pad = pad;
    }
}

const DIRECTIONS: u32 = UP | DOWN | LEFT | RIGHT;
/// A direction held repeats after this, then this often.
const REPEAT_AFTER: Duration = Duration::from_millis(350);
const REPEAT_EVERY: Duration = Duration::from_millis(90);

const COLUMNS: u16 = 76;
/// Options shown at once; the list scrolls past them.
const VISIBLE: usize = 14;
const LABEL_AT: u16 = 2;
const VALUE_AT: u16 = 34;
const WHEN_AT: u16 = 60;
/// Rows of the selected option's description.
const ABOUT_ROWS: usize = 2;
/// Rows of when its change takes effect.
const EFFECT_ROWS: usize = 2;

// The options by what they change, the tested ones first on each page, `page_of`.
const PAGE_COUNT: usize = 9;
const TAB_DISPLAY: usize = 0;
const TAB_UPSCALING: usize = 1;
const TAB_HDR: usize = 2;
const TAB_CONTROLS: usize = 3;
const TAB_GRAPHICS: usize = 4;
const TAB_SHADOWS: usize = 5;
const TAB_TEXTURES: usize = 6;
const TAB_WATER: usize = 7;
/// The Threads page: the layer's live switches (builders, placement, priorities: [`LIVE`]) and where four groups of
/// threads run ([`PLACE`]), all changed while the game runs (the Performance page's switches, joined here).
const TAB_THREADS: usize = 8;

/// The pages' names, by index.
fn page_names() -> [&'static str; PAGE_COUNT] {
    let t = |key: &str, or: &'static str| larp_core::i18n::lookup(key).unwrap_or(or);
    [
        t("menu.page.display", "Display"),
        t("menu.page.upscaling", "Upscaling"),
        t("menu.page.hdr", "HDR"),
        t("menu.page.controls", "Controls"),
        t("menu.page.graphics", "Graphics"),
        t("menu.page.shadows", "Shadows"),
        t("menu.page.textures", "Textures"),
        t("menu.page.water", "Water"),
        t("menu.page.threads", "Threads"),
    ]
}

/// The page of an option, by its key: HDR, shadows, water and fog, textures, the upscaler and frames by name; the
/// other tested ones on the display's page, the other untested ones on the graphics'.
fn page_of(def: &larp_game::settings::Setting) -> usize {
    let k = def.key;
    const UPSCALING: &[&str] = &[
        "upscaler", "upscaler_mode", "rr_mode", "rr_preset", "upscaler_sharpening", "scaling_mode", "taa",
        "frame_generation", "frame_generator", "fg_backend", "mfg_unlocker", "reflex", "motion_blur",
        "motion_blur_limit", "motion_blur_scale", "sharpen_intensity",
    ];
    const TEXTURES: &[&str] = &["vram_limit", "nvapi_cvv", "manual_mip_bias", "max_tex_upgrades_per_frame"];
    if k.starts_with("hdr_") {
        TAB_HDR
    } else if k.contains("shadow") || k.starts_with("rt_") {
        TAB_SHADOWS
    } else if k.starts_with("water_") || k.starts_with("volumetrics_") {
        TAB_WATER
    } else if k.starts_with("tex_") || k.contains("texture") || TEXTURES.contains(&k) {
        TAB_TEXTURES
    } else if UPSCALING.contains(&k) {
        TAB_UPSCALING
    } else if def.page == Page::Picture {
        TAB_DISPLAY
    } else {
        TAB_GRAPHICS
    }
}

/// Look sensitivity multiplier presets offered in `F10 -> Controls`.
const SENS_STEPS: &[f32] = &[
    0.20, 0.35, 0.50, 0.75, 1.00, 1.25, 1.50, 2.00, 2.50, 3.00, 4.00, 5.00,
];

/// Rows of the `Controls` tab: MnK options, rebindable actions, and Reset.
#[derive(Clone, Copy, Debug)]
enum ControlRow {
    Profile,
    Enabled,
    Sensitivity,
    InvertY,
    WheelInvert,
    VehicleAutoCenter,
    KeyboardDriving,
    Bind(usize),
    ResetDefaults,
}

fn control_rows() -> Vec<ControlRow> {
    let mut rows = vec![
        ControlRow::Profile,
        ControlRow::Enabled,
        ControlRow::Sensitivity,
        ControlRow::InvertY,
        ControlRow::WheelInvert,
        ControlRow::VehicleAutoCenter,
        ControlRow::KeyboardDriving,
    ];
    for i in 0..mouse::CONTROLS.len() {
        rows.push(ControlRow::Bind(i));
    }
    rows.push(ControlRow::ResetDefaults);
    rows
}

#[derive(Clone, Copy, Debug)]
struct Rebind {
    control_idx: usize,
    /// Wait for the Enter/A press that started rebinding to be released first.
    wait_release: bool,
}

#[derive(Default)]
pub(super) struct Menu {
    open: bool,
    page: usize,
    /// Per page: the option the cursor is on and the first one shown.
    cursor: [usize; PAGE_COUNT],
    top: [usize; PAGE_COUNT],
    /// While a value is being chosen: its index in the option's picks
    /// (0 the default on settings pages).
    edit: Option<usize>,
    /// While waiting for the user to press a key to rebind.
    rebind: Option<Rebind>,
    /// Ignore navigation keys until all keys are released after a rebind finishes.
    rebind_swallow: bool,
    /// After the import's file dialog closed: the menu and the title get no
    /// input until every key has been up this long (the dialog's Enter / Esc
    /// may still be down, or its focus not yet back).
    dialog_release: Option<Instant>,
    /// What was held at the last poll.
    held: u32,
    /// The direction repeating and when it repeats next.
    repeat: Option<(u32, Instant)>,
    /// Closed, and the title gets nothing until all is let go.
    swallow: bool,
    /// A line for the next panel (a confirmation or refused change).
    pub(super) note: Option<String>,
    /// The menu's own file (style, console, see-through and the start
    /// options), as key and value; `None` until read.
    values: Option<std::collections::BTreeMap<String, String>>,
    /// Where the cursor is in the new look.
    pub(super) look: super::look::Place,
    /// The last change came from the keys or the pad (the drawn menu marks the cursor's row), not the mouse.
    keys_used: bool,
    /// Reset page was asked once (by the mouse or F / the pad's Y): the next one does it.
    reset_ask: bool,
    /// The slider row the mouse holds, while its button is down.
    slide: Option<usize>,
}

/// The menu's own file as it stands: read once, then as changed.
fn values(s: &State) -> std::collections::BTreeMap<String, String> {
    s.menu.values.clone().unwrap_or_else(|| super::menu_values(&s.path))
}

/// A value of the menu's own file.
pub(super) fn value(s: &State, key: &str) -> Option<String> {
    match &s.menu.values {
        Some(v) => v.get(key).cloned(),
        None => super::menu_values(&s.path).remove(key),
    }
}

/// A value of the menu's own file set (`None`: taken out) and the file written.
pub(super) fn set_value(s: &mut State, key: &str, to: Option<&str>) {
    let mut v = values(s);
    match to {
        Some(to) => v.insert(key.to_owned(), to.to_owned()),
        None => v.remove(key),
    };
    let text: String = v.iter().map(|(k, x)| format!("{k} = {x}\n")).collect();
    s.menu.values = Some(v);
    if let Err(e) = save(&super::menu_path(&s.path), &text) {
        println!("settings       menu: menu file not written ({e})");
    }
}

/// Whether the classic panel is shown: it is unless the menu file asks for the new look.
pub(super) fn classic(s: &State) -> bool {
    value(s, "style").as_deref() != Some("new")
}

/// The console chosen for the next start (true: Series S).
pub(super) fn series_s(s: &State) -> bool {
    match value(s, "console").as_deref() {
        Some("series-s") => true,
        Some("series-x") => false,
        _ => crate::console::current() == crate::console::Console::SeriesS,
    }
}

/// Whether the command line fixed the console.
pub(super) fn console_fixed() -> bool {
    super::CONSOLE_FROM_COMMAND_LINE.load(std::sync::atomic::Ordering::Relaxed)
}

/// The see-through choices of the new look's background, in percent.
pub(super) const SEES: [u8; 9] = [0, 10, 20, 30, 40, 50, 60, 70, 80];
/// A fifth of the game shows through.
pub(super) const SEE_DEFAULT: u8 = 20;

/// How much of the game shows through the new look, in percent.
pub(super) fn see(s: &State) -> u8 {
    value(s, "see").and_then(|v| v.parse().ok()).filter(|v| SEES.contains(v)).unwrap_or(SEE_DEFAULT)
}

/// The see-through set to `to` and kept in the menu's file.
pub(super) fn set_see(s: &mut State, to: u8) {
    set_value(s, "see", Some(&to.to_string()));
}

/// The other console for the next start.
pub(super) fn switch_console(s: &mut State) {
    let to = !series_s(s);
    set_value(s, "console", Some(if to { "series-s" } else { "series-x" }));
    println!("settings       menu: console at the next start -> {}", if to { "Series S" } else { "Series X" });
}

/// The other style, kept in its file.
pub(super) fn switch_style(s: &mut State) {
    let to = !classic(s);
    set_value(s, "style", Some(if to { "classic" } else { "new" }));
}

/// The options of a settings page (any but `TAB_CONTROLS`), by index: the tested ones, then the untested.
fn on_page(s: &State, page: usize) -> Vec<usize> {
    if page == TAB_CONTROLS || page >= PAGE_COUNT {
        return Vec::new();
    }
    if page == TAB_THREADS {
        // The live switches, then where the groups run. (The benchmark's buttons first, only in a test build's run,
        // `LARP_BENCH=1`.)
        let bench: Vec<usize> = if larp_gpu::bench_on() { (0..BENCH_BUTTONS.len()).map(|k| BENCH_ROW - k).collect() } else { Vec::new() };
        // The 0.0.1 cores' switch first, and only where there are efficient cores to place on.
        let cores_001 = larp_gpu::slow_first_available().then_some(CORES_001);
        return bench
            .into_iter()
            .chain(cores_001.into_iter().chain((0..LIVE.len()).filter(|&k| k != CORES_001)).map(|k| LIVE_ROW - k))
            .chain((0..PLACE.len()).map(|k| PLACE_ROW - k))
            .collect();
    }
    let mut list: Vec<usize> = (0..s.opts.len())
        .filter(|&i| page_of(s.opts[i].def) == page && s.opts[i].def.page == Page::Picture)
        .collect();
    list.extend((0..s.opts.len()).filter(|&i| page_of(s.opts[i].def) == page && s.opts[i].def.page == Page::Untested));
    // The first page ends with the menu's style (the way to the new look) and
    // the export and import of the settings.
    if page == TAB_DISPLAY {
        // (`LARP_OPLITE_UI=1`: the alternate look's rows in place of the style's, `super::oplite`.)
        if larp_gpu::overlay::oplite::on() {
            list.extend((0..super::oplite::ROWS.len()).map(|i| OPLITE_ROW - i));
        } else {
            list.push(STYLE_ROW);
        }
        list.extend([EXPORT_ROW, IMPORT_ROW]);
    }
    list
}

/// The menu's style as a row of the classic panel (not one of the options).
const STYLE_ROW: usize = usize::MAX;
/// The settings export and import, rows of the classic panel after the style.
const EXPORT_ROW: usize = usize::MAX - 1;
const IMPORT_ROW: usize = usize::MAX - 2;
/// With
/// `LARP_OPLITE_UI=1`, the alternate look's rows (`super::oplite::ROWS`) in the style's place: the first is this, each
/// next one below it.
const OPLITE_ROW: usize = usize::MAX - 4;

/// Which of the alternate look's rows `o` is, if it is one.
fn oplite_row(o: usize) -> Option<usize> {
    (o <= OPLITE_ROW && OPLITE_ROW - o < super::oplite::ROWS.len()).then(|| OPLITE_ROW - o)
}

/// The live switches' rows ([`TAB_THREADS`]): the first is this, each next one below it (far below the other rows).
const LIVE_ROW: usize = usize::MAX - 64;

/// Which live switch `o` is, if it is one.
fn live_row(o: usize) -> Option<usize> {
    (o <= LIVE_ROW && LIVE_ROW - o < LIVE.len()).then(|| LIVE_ROW - o)
}

/// The Threads page's first rows: the one-minute benchmarks' buttons (`larp_gpu::bench_start`), the first this, each
/// next one below it.
const BENCH_ROW: usize = usize::MAX - 100;

/// The buttons: (label, what `larp_gpu::bench_start` is asked).
const BENCH_BUTTONS: [(&str, &str); 6] = [
    ("Benchmark: all four routes", "all"),
    ("Benchmark: downtown", "downtown"),
    ("Benchmark: fast drive", "fast"),
    ("Benchmark: city loop", "loop"),
    ("Benchmark: pan", "pan"),
    ("Benchmark: downtown panning", "downpan"),
];

/// Which benchmark button `o` is, if it is one.
fn bench_row(o: usize) -> Option<usize> {
    (o <= BENCH_ROW && BENCH_ROW - o < BENCH_BUTTONS.len()).then(|| BENCH_ROW - o)
}

/// A benchmark button pressed.
fn bench_press(k: usize) -> String {
    larp_gpu::bench_start(BENCH_BUTTONS[k].1)
}

/// The benchmark's description: what it does, then the last result and the earlier runs.
fn bench_about() -> String {
    let mut text = "Flies the camera along a minute's route and measures it: downtown (slow), a fast drive (the world \
        streaming fast), the city loop, a pan (the camera swept left and right), or all four (about 5 minutes). Each \
        measures 60 s: frames a second and the lows, the game's update and render time and the part of \
        each that waited for a free core, the GPU's time, and the processor time of all the game's threads. Saved in \
        the benchmarks folder beside bin, with every setting of the run. Change the threads above, run again, \
        compare."
        .to_owned();
    for line in larp_gpu::bench_results() {
        text.push_str("\n");
        text.push_str(&line);
    }
    text
}

/// The menu's live settings for a benchmark's result: the Performance page's switches and the Threads page's places.
fn bench_settings() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = (0..LIVE.len()).map(|k| live_text(k)).map(|(l, v)| (l.to_owned(), v.to_owned())).collect();
    out.extend((0..PLACE.len()).map(|k| place_text(k)).map(|(l, v)| (l.to_owned(), v.to_owned())));
    out
}

/// The benchmark list's live switch by its short key (`LARP_BENCH_PLAN`): whether it was set.
fn bench_live(key: &str, on: bool) -> bool {
    let k = match key {
        "builders" => 0,
        "placement" => 1,
        "pcorder" => 2,
        "wake" => 3,
        "lockraise" => 4,
        "bprio" => 5,
        "audio" => 6,
        "cores001" => CORES_001,
        _ => return false,
    };
    if !(LIVE[k].available)() {
        return false;
    }
    (LIVE[k].set)(on);
    (LIVE[k].now)() == on
}

/// The Threads page's rows ([`TAB_THREADS`]): the first is this, each next one below it.
const PLACE_ROW: usize = usize::MAX - 128;

/// Which of the Threads page's rows `o` is, if it is one.
fn place_row(o: usize) -> Option<usize> {
    (o <= PLACE_ROW && PLACE_ROW - o < PLACE.len()).then(|| PLACE_ROW - o)
}

/// A group of threads on the Threads page: Off, Slow or Fast, while the game runs (`larp_gpu::set_place`).
struct Place {
    label: &'static str,
    group: usize,
    about: &'static str,
}

/// The Threads page's choices, by place (`larp_gpu::PLACE_OFF`, `PLACE_SLOW`, `PLACE_SHARED`, `PLACE_FAST`).
const PLACE_CHOICES: [&str; 4] = ["Off", "Slow", "Shared", "Fast"];

static PLACE: [Place; 4] = [
    Place {
        label: "Update threads",
        group: larp_gpu::PLACE_UPDATE,
        about: "The threads the game's update needs to finish its tick: the update thread and the job workers it hands \
            its jobs to (LARP_PLACE_UPDATE). Slow: the slow cores. Shared: the slow cores and the fast cores' second hardware threads. Fast: the fast cores. Off: wherever Windows puts \
            them.",
    },
    Place {
        label: "Render threads",
        group: larp_gpu::PLACE_RENDER,
        about: "The game's render thread, its submit thread and every thread that records or sends command lists (the \
            game's recording workers, the layer's submission; not the builders) (LARP_PLACE_RENDER). Slow: the slow \
            cores. Shared: the slow cores and the fast cores' second hardware threads. Fast: the fast cores. Off: wherever Windows puts them.",
    },
    Place {
        label: "Builder threads",
        group: larp_gpu::PLACE_BUILDERS,
        about: "The builders, the layer's threads that turn the game's command lists into the card's \
            (LARP_PLACE_BUILDERS). Slow: the slow cores. Shared: the slow cores and the fast cores' second hardware threads. Fast: the fast cores. Off: where Thread placement on the \
            Performance page puts them, else wherever Windows does.",
    },
    Place {
        label: "Everything else",
        group: larp_gpu::PLACE_REST,
        about: "Every other thread in the game: the game's other threads, the driver's and Windows' threads in it, the \
            layer's file reads and audio (LARP_PLACE_REST). Slow: the slow cores. Shared: the slow cores and the fast cores' second hardware threads. Fast: the fast cores. Off: wherever \
            Windows puts them. Threads the Thread placement switch places keep its choice.",
    },
];

/// Each group's place as it was when first shown (the start's).
fn place_start() -> &'static [u8; 4] {
    static START: std::sync::OnceLock<[u8; 4]> = std::sync::OnceLock::new();
    START.get_or_init(|| std::array::from_fn(|k| larp_gpu::place_of(PLACE[k].group)))
}

/// A Threads row's label and value.
fn place_text(k: usize) -> (&'static str, &'static str) {
    let value = if larp_gpu::core_classes_available() {
        PLACE_CHOICES[(larp_gpu::place_of(PLACE[k].group) as usize).min(PLACE_CHOICES.len() - 1)]
    } else {
        "One class of core"
    };
    (PLACE[k].label, value)
}

/// A Threads row set to `to` (`None`: its next choice): placed, and what the note says.
fn set_place_row(k: usize, to: Option<u8>) -> String {
    let _ = place_start();
    if !larp_gpu::core_classes_available() {
        return "This processor has one kind of core: nothing to place.".to_owned();
    }
    let now = larp_gpu::place_of(PLACE[k].group);
    let last = (PLACE_CHOICES.len() - 1) as u8;
    let to = to.unwrap_or((now + 1) % (last + 1)).min(last);
    larp_gpu::set_place(PLACE[k].group, to);
    let value = PLACE_CHOICES[to as usize];
    println!("settings       menu: {} -> {value}", PLACE[k].label);
    format!("{}: {value}. Takes effect now; the next start uses the play set and env.ini again.", PLACE[k].label)
}

/// A switch of the layer's that takes effect while the game runs. Not kept: the next start reads the play set and
/// env.ini again.
struct Live {
    label: &'static str,
    /// The value shown when on, when off.
    on: &'static str,
    off: &'static str,
    /// Shown instead where the switch cannot act on this machine.
    unavailable: &'static str,
    about: &'static str,
    available: fn() -> bool,
    now: fn() -> bool,
    set: fn(bool),
}

fn always() -> bool {
    true
}

/// The count of the live switches (the rows of the Performance page that switch while the game runs).
const LIVE_COUNT: usize = 8;
/// The live switch that puts the cores back as 0.0.1 had them ([`LIVE`]'s last; shown first, and only on a processor
/// with efficient cores).
const CORES_001: usize = 7;

/// Whether the cores are as 0.0.1 had them: the builders and the layer's threads where Windows puts them (thread
/// placement off), the builders at their own level, the audio helpers on the slow cores.
fn cores_001_now() -> bool {
    !larp_gpu::slow_first_now() && !larp_gpu::builder_level_now() && larp_gpu::audio_slow_now()
}

/// On: the cores as 0.0.1 had them ([`cores_001_now`]). Off: this release's (builders on the slow cores first, at the
/// game's top level, the audio helpers where Windows puts them).
fn set_cores_001(on: bool) {
    larp_gpu::set_slow_first(!on);
    larp_gpu::set_builder_level(!on);
    larp_gpu::set_audio_slow(on);
}
static LIVE: [Live; LIVE_COUNT] = [
    Live {
        label: "Builders",
        on: "On (deferred lists)",
        off: "Off (direct recording)",
        unavailable: "",
        about: "Builders: the game's command lists are only written down on the game's threads and translated into \
            Direct3D 12 by the layer's builder threads (LARP_DEFER=1). Off: each list is recorded directly on the game \
            thread that makes it. Takes effect from each list's next start; lists already written \
            down are finished by the builders.",
        available: always,
        now: larp_gpu::builders_now,
        set: larp_gpu::set_builders,
    },
    Live {
        label: "Thread placement",
        on: "Slow cores first",
        off: "Windows",
        unavailable: "One class of core",
        about: "Where the builders and the layer's background threads run. Slow cores first: on the efficient cores \
            while nothing waits for them, moved to the fast cores when the game waits (LARP_XLATE_PLACE=slow-first). \
            Windows: wherever Windows puts them. Only on a processor with two kinds of core; the low-power cores of a \
            Core Ultra are never used.",
        available: larp_gpu::slow_first_available,
        now: larp_gpu::slow_first_now,
        set: |on| {
            larp_gpu::set_slow_first(on);
        },
    },
    Live {
        label: "PC priority order",
        on: "On",
        off: "Off (the game's own)",
        unavailable: "",
        about: "On: the game's threads ordered as suits a PC: the render thread and recording workers raised \
            over the game's job workers, the frame's threads raised while a frame is made, background helpers lowered \
            then, the audio mixer below the render thread. Off: every game thread at the level the game itself asks \
            for (its console levels: the job workers over the render thread). With the wake-up boost on, this is the whole \
            PC order.",
        available: always,
        now: crate::modules::placement::pc_order_now,
        set: crate::modules::placement::set_pc_order,
    },
    Live {
        label: "Wake-up boost",
        on: "On",
        off: "Off",
        unavailable: "",
        about: "Windows briefly raises a thread that wakes up (its work or its lock came), so that it runs at once. \
            Off: every thread of the game runs at its own level when it wakes (LARP_NO_BOOST=1; the game asks for it \
            off too).",
        available: always,
        now: || larp_gpu::wake_boost_now().unwrap_or(true),
        set: |on| {
            larp_gpu::set_wake_boost(on);
        },
    },
    Live {
        label: "Lock holder raise",
        on: "On",
        off: "Off",
        unavailable: "",
        about: "A thread that holds one of the layer's locks others wait for is raised to the game's top worker level \
            until it lets go (LARP_LOCK_BOOST=1). Off: lock holders keep their level. A holder raised now keeps its \
            raise until it lets go.",
        available: always,
        now: larp_tracy::locks::boost_on,
        set: larp_tracy::locks::set_boost,
    },
    Live {
        label: "Builder priority",
        on: "Game's top level",
        off: "Normal",
        unavailable: "",
        about: "The level the builders run at. Game's top level: the level of the game's busiest workers, so that \
            those cannot keep a builder from its core while the game waits for its list (LARP_XLATE_LEVEL=title). \
            Normal: their own level. Takes effect at each builder's next list.",
        available: always,
        now: larp_gpu::builder_level_now,
        set: larp_gpu::set_builder_level,
    },
    Live {
        label: "Audio helpers on slow cores",
        on: "On",
        off: "Off",
        unavailable: "One class of core",
        about: "The layer's audio helpers (the Opus and XMA decoders and the audio workers) on the efficient cores, \
            at their audio level (LARP_AUDIO_PLACE=slow). Off: wherever Windows puts them. Only on a processor with two \
            kinds of core; the low-power cores of a Core Ultra are never used.",
        available: larp_gpu::slow_first_available,
        now: larp_gpu::audio_slow_now,
        set: |on| {
            larp_gpu::set_audio_slow(on);
        },
    },
    Live {
        label: "0.0.1 core optimization: let Windows pin",
        on: "On",
        off: "Off",
        unavailable: "One class of core",
        about: "On: the cores as 0.0.1 had them. Windows places the builders and the layer's background threads \
            (Thread placement off), the builders run at their own level (Builder priority off), and the audio helpers \
            run on the efficient cores (Audio helpers on slow cores on). Off: this release's set. Shown only on a \
            processor with efficient cores.",
        available: larp_gpu::slow_first_available,
        now: cores_001_now,
        set: set_cores_001,
    },
];

/// Each live switch as it was when first shown (the start's, from the play set and env.ini).
fn live_start() -> &'static [bool; LIVE_COUNT] {
    static START: std::sync::OnceLock<[bool; LIVE_COUNT]> = std::sync::OnceLock::new();
    START.get_or_init(|| std::array::from_fn(|k| (LIVE[k].now)()))
}

/// A live switch's label and value.
fn live_text(k: usize) -> (&'static str, &'static str) {
    let l = &LIVE[k];
    let value = if !(l.available)() {
        l.unavailable
    } else if (l.now)() {
        l.on
    } else {
        l.off
    };
    (l.label, value)
}

/// A live switch chosen: switched, and what the note says.
fn toggle_live(k: usize) -> String {
    let l = &LIVE[k];
    let _ = live_start();
    if !(l.available)() {
        return "This processor has one kind of core: nothing to place.".to_owned();
    }
    let on = !(l.now)();
    (l.set)(on);
    let value = if on { l.on } else { l.off };
    println!("settings       menu: {} -> {value}", l.label);
    format!("{}: {value}. Takes effect now; the next start uses the play set and env.ini again.", l.label)
}

/// Whether a row of a page is one of these and no option.
fn special(o: usize) -> bool {
    o >= IMPORT_ROW || oplite_row(o).is_some() || live_row(o).is_some() || place_row(o).is_some() || bench_row(o).is_some()
}

/// Where `pick` stands in an option's picks: the default first.
pub(super) fn index(pick: Pick) -> usize {
    pick.map_or(0, |i| i + 1)
}

pub(super) fn pick(index: usize) -> Pick {
    index.checked_sub(1)
}

/// Whether the menu is shown (the map's mouse stays out of the way while it is).
pub fn is_open() -> bool {
    super::menu_open()
}

fn nearest_sens_idx(sens: f32) -> usize {
    SENS_STEPS
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            ((*a - sens).abs())
                .partial_cmp(&((*b - sens).abs()))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map_or(4, |(i, _)| i)
}

/// How long every key must be up after the import's file dialog closed.
const DIALOG_RELEASE: Duration = Duration::from_millis(300);

/// One poll while the menu waits for the keys to come up after the file
/// dialog: the deadline to keep waiting for, or `None` when it is over. A key
/// down (the dialog's Enter, Esc, a click) puts the deadline off again.
fn release_step(until: Instant, now: Instant, anything: bool) -> Option<Instant> {
    if anything {
        Some(now + DIALOG_RELEASE)
    } else if now >= until {
        None
    } else {
        Some(until)
    }
}

/// Legacy signature kept for callers/tests without raw key list.
#[allow(dead_code)]
pub fn input(held: u32, anything: bool) -> bool {
    input_with_keys(held, anything, &[])
}

/// The menu's share of a poll of the input: `held` actions, `anything` pressed,
/// and `raw_vks` (currently held keyboard virtual keys for live key rebinding).
/// Returns true if the title is to get no input from this poll.
pub fn input_with_keys(held: u32, anything: bool, raw_vks: &[u8]) -> bool {
    // The one-minute benchmark lists the menu's live settings with its result.
    static TOLD: std::sync::Once = std::sync::Once::new();
    if larp_gpu::bench_on() {
        TOLD.call_once(|| {
            larp_gpu::bench_settings_from(bench_settings);
            larp_gpu::bench_live_from(bench_live);
        });
    }
    let mut guard = state();
    let Some(s) = guard.as_mut() else {
        return false;
    };
    // The settings import's file dialog ran on a thread of its own: take its
    // result, and give the title and the menu nothing while it is open.
    if let Some(result) = share::take_picked() {
        let note = share::finish_pick(s, result);
        s.menu.note = Some(note);
        s.menu.held = held;
        s.menu.dialog_release = Some(Instant::now() + DIALOG_RELEASE);
        if s.menu.open {
            show(s);
        }
        return true;
    }
    if share::picking() {
        s.menu.held = held;
        return true;
    }
    // (`LARP_OPLITE_UI=1`: nothing while its background's Open window is open, nor until every
    // key has been up after it, `super::oplite`.)
    if super::oplite::swallow(anything) {
        s.menu.held = held;
        return true;
    }
    if let Some(until) = s.menu.dialog_release {
        s.menu.dialog_release = release_step(until, Instant::now(), anything);
        // Whatever was down at the end counts as released: nothing fires from it.
        s.menu.held = if s.menu.dialog_release.is_some() { held } else { 0 };
        return true;
    }
    // While listening for a keybind press, capture the next keyboard key.
    if s.menu.open
        && let Some(mut rb) = s.menu.rebind
    {
        if rb.wait_release {
            let _ = mouse::take_rebind_mouse_vk();
            if (held & CONFIRM) == 0 && raw_vks.is_empty() {
                rb.wait_release = false;
                s.menu.rebind = Some(rb);
            }
            s.menu.held = held;
            return true;
        }
        // Prefer a side/middle mouse button click or non-modifier keyboard key
        // if multiple keys are held at once, while still allowing standalone
        // Shift / Ctrl / Alt bindings.
        let is_modifier = |vk: u8| matches!(vk, 0x10..=0x12 | 0xA0..=0xA5);
        let key_vk = mouse::take_rebind_mouse_vk()
            .or_else(|| {
                raw_vks
                    .iter()
                    .copied()
                    .find(|&vk| vk != 0x79 && !is_modifier(vk))
            })
            .or_else(|| raw_vks.iter().copied().find(|&vk| vk != 0x79));
        if let Some(vk) = key_vk {
            s.menu.rebind = None;
            mouse::set_capturing_rebind(false);
            s.menu.rebind_swallow = true;
            s.menu.held = held;
            let meta = mouse::CONTROLS[rb.control_idx];
            if vk == 0x1B {
                s.menu.note = Some("Rebind cancelled.".to_owned());
            } else if vk == 0x2E {
                match mouse::clear_control(meta.key) {
                    Ok(path) => {
                        s.menu.note = Some(format!(
                            "Cleared {} (saved to {}).",
                            meta.label,
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(e) => {
                        s.menu.note = Some(format!("Cleared {} (save failed: {e}).", meta.label));
                    }
                }
            } else {
                match mouse::rebind_control(meta.key, vk) {
                    Ok((name, path)) => {
                        println!(
                            "controls       rebound {} -> {} (written to {})",
                            meta.key,
                            name,
                            path.display()
                        );
                        s.menu.note = Some(format!(
                            "Bound {} -> {name} (saved to {}).",
                            meta.label,
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ));
                    }
                    Err(e) => {
                        s.menu.note = Some(format!(
                            "Bound {} live, but could not save controls.ini ({e}).",
                            meta.label
                        ));
                    }
                }
            }
            show(s);
        }
        return true;
    }

    if s.menu.open && s.menu.rebind_swallow {
        if !anything {
            s.menu.rebind_swallow = false;
            s.menu.held = 0;
        } else {
            s.menu.held = held;
        }
        return true;
    }

    let pressed = held & !s.menu.held;
    s.menu.held = held;
    if pressed & FIRST_PERSON != 0
        && let Some(o) = s.opts.iter().position(|o| o.def.target == Target::FirstPerson)
    {
        // Its choices are off, on.
        change(s, o, Some(usize::from(!crate::firstperson::on())));
        if s.menu.open {
            show(s);
        }
    }
    if pressed & TOGGLE != 0 {
        if s.menu.open {
            close(s);
        } else {
            s.menu.open = true;
            super::set_menu_open(true);
            s.menu.swallow = false;
            show(s);
        }
        return true;
    }
    if !s.menu.open {
        if s.menu.swallow && anything {
            return true;
        }
        s.menu.swallow = false;
        return false;
    }
    let now = Instant::now();
    let mut act = pressed;
    match s.menu.repeat {
        _ if pressed & DIRECTIONS != 0 => {
            let d = pressed & DIRECTIONS;
            s.menu.repeat = Some((d & d.wrapping_neg(), now + REPEAT_AFTER));
        }
        Some((d, _)) if held & d == 0 => s.menu.repeat = None,
        Some((d, at)) if now >= at => {
            act |= d;
            s.menu.repeat = Some((d, now + REPEAT_EVERY));
        }
        _ => {}
    }
    if act != 0 {
        s.menu.keys_used = true;
        act_on(s, act);
        if s.menu.open {
            show(s);
        }
    }
    true
}

pub(super) fn close(s: &mut State) {
    s.menu.open = false;
    s.menu.look.choosing = None;
    super::set_menu_open(false);
    s.menu.edit = None;
    s.menu.rebind = None;
    s.menu.rebind_swallow = false;
    s.menu.dialog_release = None;
    mouse::set_capturing_rebind(false);
    s.menu.repeat = None;
    s.menu.note = None;
    s.menu.swallow = true;
    overlay::hide();
}

fn keep_cursor_in_view(s: &mut State) {
    let page = s.menu.page;
    let at = s.menu.cursor[page];
    let top = &mut s.menu.top[page];
    if at < *top {
        *top = at;
    } else if at >= *top + VISIBLE {
        *top = at + 1 - VISIBLE;
    }
}

fn act_on(s: &mut State, act: u32) {
    // (`LARP_OPLITE_UI=1`: the classic panel is the one shown, in the alternate look.)
    // `LARP_MENU_LOOK=oplite`: the classic menu's pages and keys, drawn as our own ImGui menu, `show_drawn`.
    if !classic(s) && !larp_gpu::overlay::oplite::on() && !larp_gpu::overlay::menu_drawn() {
        super::look::act_on(s, act);
        return;
    }
    let page = s.menu.page;
    // F (the pad's Y): the page back to its defaults, asked twice; Space (X): the cursor's row.
    if act & RESET_ALL != 0 && s.menu.rebind.is_none() {
        reset_page(s);
        return;
    }
    s.menu.reset_ask = false;
    if page == TAB_CONTROLS {
        act_on_controls(s, act);
        return;
    }
    let list = on_page(s, page);
    let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
    let Some(&o) = list.get(at) else { return };
    s.menu.note = None;
    if act & RESET != 0 && s.menu.edit.is_none() {
        reset_row(s, at);
        return;
    }
    // (`LARP_OPLITE_UI=1`: Enter steps one of its look's rows to its next choice.)
    if let Some(i) = oplite_row(o)
        && act & CONFIRM != 0
    {
        s.menu.note = Some(super::oplite::step(s, i));
        return;
    }
    if let Some(k) = live_row(o)
        && act & CONFIRM != 0
    {
        s.menu.note = Some(toggle_live(k));
        return;
    }
    if let Some(k) = place_row(o)
        && act & CONFIRM != 0
    {
        s.menu.note = Some(set_place_row(k, None));
        return;
    }
    if let Some(k) = bench_row(o)
        && act & CONFIRM != 0
    {
        s.menu.note = Some(bench_press(k));
        return;
    }
    if o == STYLE_ROW && act & CONFIRM != 0 {
        switch_style(s);
        return;
    }
    if o == EXPORT_ROW && act & CONFIRM != 0 {
        s.menu.note = Some(share::export(s));
        return;
    }
    if o == IMPORT_ROW && act & CONFIRM != 0 {
        s.menu.note = Some(share::start_import(s));
        return;
    }
    if let Some(e) = s.menu.edit.filter(|_| !special(o)) {
        let n = s.opts[o].def.choices.len() + 1;
        if act & (UP | LEFT) != 0 {
            s.menu.edit = Some((e + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.edit = Some((e + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.edit = None;
            change(s, o, pick(e));
        } else if act & BACK != 0 {
            s.menu.edit = None;
        }
        return;
    }
    if act & UP != 0 {
        s.menu.cursor[page] = (at + list.len() - 1) % list.len();
    } else if act & DOWN != 0 {
        s.menu.cursor[page] = (at + 1) % list.len();
    } else if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (page + PAGE_COUNT - 1) % PAGE_COUNT;
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (page + 1) % PAGE_COUNT;
    } else if act & CONFIRM != 0 && !special(o) {
        match s.opts[o].def.env.filter(|_| s.opts[o].env.is_some()) {
            Some(var) => {
                s.menu.note = Some(larp_core::i18n::format("menu.note.fixed_by_env", &[&var]));
            }
            None => s.menu.edit = Some(index(s.opts[o].wanted)),
        }
    } else if act & BACK != 0 {
        close(s);
        return;
    }
    keep_cursor_in_view(s);
}

/// The section (a card under a heading in the drawn menu) of option `key` on `page`.
fn section_of(page: usize, key: &str, untested: bool) -> &'static str {
    if untested {
        return "Untested";
    }
    match page {
        TAB_UPSCALING if key.starts_with("frame_gen") || matches!(key, "fg_backend" | "mfg_unlocker" | "reflex") => "Frame generation",
        TAB_UPSCALING if key.starts_with("motion_blur") => "Motion blur",
        TAB_UPSCALING => "Upscaler",
        TAB_DISPLAY => "Display",
        TAB_HDR => "HDR",
        TAB_GRAPHICS => "Graphics",
        TAB_SHADOWS => "Shadows",
        TAB_TEXTURES => "Textures",
        TAB_WATER => "Water and fog",
        _ => "Options",
    }
}

/// The line under a page's name in the drawn menu.
fn page_line(page: usize) -> &'static str {
    match page {
        TAB_DISPLAY => "The picture's output, and the menu's own settings.",
        TAB_UPSCALING => "Upscaler, anti-aliasing, frame generation and latency.",
        TAB_HDR => "HDR output and the HDR grade.",
        TAB_CONTROLS => "Mouse look, keyboard driving and the keys' bindings.",
        TAB_GRAPHICS => "The game's quality settings.",
        TAB_SHADOWS => "Shadows and ray-traced shadows.",
        TAB_TEXTURES => "Texture detail, filtering and memory.",
        TAB_WATER => "Water, fog and volumetrics.",
        TAB_THREADS => "The layer's builders and thread priorities, and where each group of threads runs, switched while the game runs.",
        _ => "",
    }
}

/// Row `i` of the page shown (not the Controls page) back to its default: an option to the title's (or the
/// layer's) value, a live switch to how it started.
fn reset_row(s: &mut State, i: usize) {
    let page = s.menu.page;
    if page == TAB_CONTROLS {
        return;
    }
    let Some(&o) = on_page(s, page).get(i) else { return };
    if let Some(k) = live_row(o) {
        if (LIVE[k].available)() && (LIVE[k].now)() != live_start()[k] {
            s.menu.note = Some(toggle_live(k));
        }
        return;
    }
    if let Some(k) = place_row(o) {
        if larp_gpu::place_of(PLACE[k].group) != place_start()[k] {
            s.menu.note = Some(set_place_row(k, Some(place_start()[k])));
        }
        return;
    }
    if special(o) {
        return;
    }
    if s.opts[o].env.is_some() {
        if let Some(var) = s.opts[o].def.env {
            s.menu.note = Some(larp_core::i18n::format("menu.note.fixed_by_env", &[&var]));
        }
        return;
    }
    s.menu.edit = None;
    change(s, o, None);
}

/// The page shown back to its defaults: asked the first time, done the second.
fn reset_page(s: &mut State) {
    let page = s.menu.page;
    if page == TAB_CONTROLS {
        return;
    }
    if !s.menu.reset_ask {
        s.menu.reset_ask = true;
        s.menu.note = Some("Reset page again puts every option of this page back to its default.".to_owned());
        return;
    }
    s.menu.reset_ask = false;
    s.menu.edit = None;
    let list = on_page(s, page);
    let mut n = 0;
    for (i, &o) in list.iter().enumerate() {
        let changed = match (live_row(o), place_row(o)) {
            (Some(k), _) => (LIVE[k].available)() && (LIVE[k].now)() != live_start()[k],
            (None, Some(k)) => larp_gpu::place_of(PLACE[k].group) != place_start()[k],
            (None, None) => !special(o) && s.opts[o].env.is_none() && s.opts[o].wanted.is_some(),
        };
        if changed {
            reset_row(s, i);
            n += 1;
        }
    }
    s.menu.note = Some(match n {
        0 => "Every option of this page is at its default.".to_owned(),
        1 => "1 option back to its default.".to_owned(),
        n => format!("{n} options back to their defaults."),
    });
}

/// A mouse event of the game's window while the menu is open; places are pixels of the frame the menu was drawn on
/// (`larp_gpu::overlay::menu_size`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mouse {
    Move(f32, f32),
    /// Off the window.
    Leave,
    Down(f32, f32),
    RightDown(f32, f32),
    Up,
    /// Notches, positive away from the user.
    Wheel(f32),
}

/// The menu's share of a mouse event: true if the menu took it (the title is to get nothing of it).
pub fn pointer_event(event: Mouse) -> bool {
    use larp_gpu::overlay::MenuHit as H;
    match event {
        Mouse::Leave => {
            larp_gpu::overlay::menu_pointer(None);
            return false;
        }
        Mouse::Wheel(n) => {
            larp_gpu::overlay::menu_wheel(n);
            return larp_gpu::overlay::menu_drawn();
        }
        Mouse::Move(x, y) => {
            larp_gpu::overlay::menu_pointer(Some((x, y)));
        }
        _ => {}
    }
    let mut guard = state();
    let Some(s) = guard.as_mut() else { return false };
    if !s.menu.open || s.menu.rebind.is_some() || share::picking() {
        return false;
    }
    let (x, y, right) = match event {
        Mouse::Down(x, y) => (x, y, false),
        Mouse::RightDown(x, y) => (x, y, true),
        Mouse::Up => {
            s.menu.slide = None;
            return false;
        }
        Mouse::Move(x, y) => {
            // A slider held: its value follows the mouse along its track.
            if let Some(i) = s.menu.slide
                && let H::Slide(row, f) = larp_gpu::overlay::menu_hit(x, y)
                && row == i
            {
                slide_to(s, i, f);
                show(s);
            }
            return false;
        }
        _ => return false,
    };
    let hit = larp_gpu::overlay::menu_hit(x, y);
    let page = s.menu.page;
    s.menu.keys_used = false;
    if !matches!(hit, H::ResetPage) {
        s.menu.reset_ask = false;
    }
    let set_cursor = |s: &mut State, i: usize| {
        if s.menu.cursor[s.menu.page] != i {
            s.menu.edit = None;
        }
        s.menu.cursor[s.menu.page] = i;
    };
    match hit {
        H::None => {
            // Outside the panel: an open list closes; the click is not the title's either.
            s.menu.edit = None;
            show(s);
            return true;
        }
        H::Panel => s.menu.edit = None,
        H::Tab(i) => {
            s.menu.page = i.min(PAGE_COUNT - 1);
            s.menu.edit = None;
            s.menu.note = None;
        }
        H::Close => {
            close(s);
            return true;
        }
        H::ResetPage => reset_page(s),
        H::Row(i) if right => {
            set_cursor(s, i);
            reset_row(s, i);
        }
        H::Row(i) => set_cursor(s, i),
        H::ResetRow(i) => {
            set_cursor(s, i);
            reset_row(s, i);
        }
        H::Toggle(i) => {
            set_cursor(s, i);
            s.menu.note = None;
            flip(s, i);
        }
        H::Open(i) => {
            let was_open = s.menu.cursor[page] == i && s.menu.edit.is_some();
            set_cursor(s, i);
            if was_open {
                s.menu.edit = None;
            } else {
                act_on(s, CONFIRM);
            }
        }
        H::Choose(i, j) => {
            set_cursor(s, i);
            s.menu.note = None;
            choose(s, i, j);
        }
        H::Slide(i, f) => {
            set_cursor(s, i);
            s.menu.note = None;
            s.menu.slide = Some(i);
            slide_to(s, i, f);
        }
        _ => {}
    }
    if s.menu.open {
        show(s);
    }
    true
}

/// Row `i`'s slider at `f` thousandths of its track: the nearest of its values.
fn slide_to(s: &mut State, i: usize, f: u32) {
    let n = if s.menu.page == TAB_CONTROLS {
        control_rows().get(i).map_or(0, |&r| control_choice_count(r))
    } else {
        on_page(s, s.menu.page).get(i).filter(|&&o| !special(o)).map_or(0, |&o| s.opts[o].def.choices.len() + 1)
    };
    if n >= 2 {
        let j = ((f as f32 / 1000.0) * (n - 1) as f32).round() as usize;
        choose(s, i, j.min(n - 1));
    }
}

/// Row `i` set to its value `j` (its place among the values the drawn menu lists, the default first).
fn choose(s: &mut State, i: usize, j: usize) {
    s.menu.edit = None;
    if s.menu.page == TAB_CONTROLS {
        if let Some(&item) = control_rows().get(i) {
            if !matches!(item, ControlRow::Bind(_)) {
                apply_control_edit(s, item, j);
            }
        }
        return;
    }
    let Some(&o) = on_page(s, s.menu.page).get(i) else { return };
    if let Some(k) = live_row(o) {
        if (LIVE[k].available)() && (LIVE[k].now)() != (j == 1) {
            s.menu.note = Some(toggle_live(k));
        }
        return;
    }
    if let Some(k) = place_row(o) {
        if j < PLACE_CHOICES.len() && larp_gpu::place_of(PLACE[k].group) != j as u8 {
            s.menu.note = Some(set_place_row(k, Some(j as u8)));
        }
        return;
    }
    if let Some(k) = bench_row(o) {
        s.menu.note = Some(bench_press(k));
        return;
    }
    if special(o) {
        act_on(s, CONFIRM);
        return;
    }
    if let (Some(_), Some(var)) = (&s.opts[o].env, s.opts[o].def.env) {
        s.menu.note = Some(larp_core::i18n::format("menu.note.fixed_by_env", &[&var]));
        return;
    }
    if j <= s.opts[o].def.choices.len() {
        change(s, o, pick(j));
    }
}

/// Row `i`'s switch flipped, or its button pressed.
fn flip(s: &mut State, i: usize) {
    if s.menu.page == TAB_CONTROLS {
        let Some(&item) = control_rows().get(i) else { return };
        match item {
            ControlRow::Enabled | ControlRow::InvertY | ControlRow::WheelInvert | ControlRow::KeyboardDriving => {
                if matches!(item, ControlRow::Enabled) && mouse::controls_mode() == mouse::ControlsMode::Pad {
                    act_on_controls(s, CONFIRM);
                } else {
                    let place = control_current_edit_idx(item);
                    s.menu.edit = None;
                    apply_control_edit(s, item, 1 - place.min(1));
                }
            }
            _ => act_on_controls(s, CONFIRM),
        }
        return;
    }
    let Some(&o) = on_page(s, s.menu.page).get(i) else { return };
    if let Some(k) = live_row(o) {
        if (LIVE[k].available)() {
            s.menu.note = Some(toggle_live(k));
        }
        return;
    }
    if let Some(k) = place_row(o) {
        s.menu.note = Some(set_place_row(k, None));
        return;
    }
    if let Some(k) = bench_row(o) {
        s.menu.note = Some(bench_press(k));
        return;
    }
    if special(o) {
        act_on(s, CONFIRM);
        return;
    }
    if let (Some(_), Some(var)) = (&s.opts[o].env, s.opts[o].def.env) {
        s.menu.note = Some(larp_core::i18n::format("menu.note.fixed_by_env", &[&var]));
        return;
    }
    let opt = &s.opts[o];
    let on = match opt.wanted {
        Some(c) => opt.def.choices[c].value != 0.0,
        None => opt.title.is_some_and(|v| v != 0.0),
    };
    let to = opt.def.choices.iter().position(|c| (c.value != 0.0) != on);
    if to.is_some() {
        change(s, o, to);
    }
}

fn control_choice_count(row: ControlRow) -> usize {
    match row {
        ControlRow::Enabled
        | ControlRow::InvertY
        | ControlRow::WheelInvert
        | ControlRow::KeyboardDriving => 2,
        ControlRow::VehicleAutoCenter | ControlRow::ResetDefaults | ControlRow::Profile => 3,
        ControlRow::Sensitivity => SENS_STEPS.len(),
        ControlRow::Bind(_) => 0,
    }
}

fn control_current_edit_idx(row: ControlRow) -> usize {
    match row {
        ControlRow::Profile => mouse::Profile::ALL
            .iter()
            .position(|&p| p == mouse::profile())
            .unwrap_or(0),
        ControlRow::Enabled => usize::from(mouse::live_enabled()),
        ControlRow::Sensitivity => nearest_sens_idx(mouse::look_sensitivity()),
        ControlRow::InvertY => usize::from(mouse::look_invert_y()),
        ControlRow::WheelInvert => usize::from(mouse::wheel_invert()),
        ControlRow::VehicleAutoCenter => match mouse::vehicle_auto_center_mode() {
            mouse::AutoCenterMode::Off => 0,
            mouse::AutoCenterMode::Auto => 1,
            mouse::AutoCenterMode::On => 2,
        },
        ControlRow::KeyboardDriving => usize::from(mouse::keyboard_driving_wanted()),
        ControlRow::ResetDefaults => 0, // 0 = cancel, 1 = Standard, 2 = Standard FPS
        ControlRow::Bind(_) => 0,
    }
}

fn control_edit_choice_text(row: ControlRow, idx: usize) -> String {
    match row {
        ControlRow::Profile => mouse::Profile::ALL[idx.min(mouse::Profile::ALL.len() - 1)]
            .label()
            .to_owned(),
        ControlRow::Enabled
        | ControlRow::InvertY
        | ControlRow::WheelInvert => {
            if idx == 0 {
                "off".to_owned()
            } else {
                "on".to_owned()
            }
        }
        ControlRow::KeyboardDriving => larp_core::i18n::text(if idx == 0 {
            "menu.choice.off"
        } else {
            "menu.choice.on"
        })
        .to_owned(),
        ControlRow::VehicleAutoCenter => match idx {
            0 => "off".to_owned(),
            1 => "auto (1.5s)".to_owned(),
            _ => "on".to_owned(),
        },
        ControlRow::Sensitivity => format!("{:.2}", SENS_STEPS[idx.min(SENS_STEPS.len() - 1)]),
        ControlRow::ResetDefaults => match idx {
            1 => "Standard PC".to_owned(),
            2 => "Standard FPS".to_owned(),
            _ => "cancel".to_owned(),
        },
        ControlRow::Bind(_) => String::new(),
    }
}

fn apply_control_edit(s: &mut State, row: ControlRow, idx: usize) {
    let res = match row {
        ControlRow::Profile => {
            let p = mouse::Profile::ALL[idx.min(mouse::Profile::ALL.len() - 1)];
            if p == mouse::profile() {
                return;
            }
            mouse::set_profile(p).map(|path| {
                format!(
                    "Controls profile -> {} ({}){}",
                    p.label(),
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    if p == mouse::Profile::Custom {
                        ": bindings kept."
                    } else {
                        ": all bindings replaced."
                    }
                )
            })
        }
        ControlRow::Enabled => {
            let on = idx != 0;
            mouse::set_live_enabled(on).map(|p| {
                format!(
                    "Mouse & keyboard -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::Sensitivity => {
            let sens = SENS_STEPS[idx.min(SENS_STEPS.len() - 1)];
            mouse::set_sensitivity(sens).map(|p| {
                format!(
                    "Mouse sensitivity -> {sens:.2} ({})",
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::InvertY => {
            let on = idx != 0;
            mouse::set_invert_y(on).map(|p| {
                format!(
                    "Invert mouse Y -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::WheelInvert => {
            let on = idx != 0;
            mouse::set_wheel_invert(on).map(|p| {
                format!(
                    "Invert wheel scroll -> {} ({})",
                    if on { "on" } else { "off" },
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::VehicleAutoCenter => {
            let mode = match idx {
                0 => mouse::AutoCenterMode::Off,
                1 => mouse::AutoCenterMode::Auto,
                _ => mouse::AutoCenterMode::On,
            };
            mouse::set_vehicle_auto_center_mode(mode).map(|p| {
                format!(
                    "Vehicle auto-center -> {} ({})",
                    mode.as_str(),
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            })
        }
        ControlRow::KeyboardDriving => {
            let on = idx != 0;
            mouse::set_keyboard_driving(on).map(|p| {
                let value = larp_core::i18n::text(if on { "menu.choice.on" } else { "menu.choice.off" });
                let file = p.file_name().unwrap_or_default().to_string_lossy();
                larp_core::i18n::format(
                    "controls.saved.keyboard_driving",
                    &[&value, &file],
                )
            })
        }
        ControlRow::ResetDefaults => match idx {
            1 => mouse::reset_defaults().map(|p| {
                format!(
                    "Reset all controls to Standard PC defaults ({}).",
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            }),
            2 => mouse::reset_standard_fps().map(|p| {
                format!(
                    "Applied Standard FPS preset (crouch=Shift, sprint=Ctrl; {}).",
                    p.file_name().unwrap_or_default().to_string_lossy()
                )
            }),
            _ => return,
        },
        ControlRow::Bind(_) => return,
    };
    match res {
        Ok(msg) => {
            println!("controls       menu: {msg}");
            s.menu.note = Some(msg);
        }
        Err(e) => {
            s.menu.note = Some(format!(
                "Applied live, but failed to save controls.ini ({e})."
            ));
        }
    }
}

/// Changes keyboard driving from either menu style. The hook reads this
/// preference at title startup, so the row is marked as restart-required.
pub(super) fn set_keyboard_driving(s: &mut State, on: bool) {
    apply_control_edit(s, ControlRow::KeyboardDriving, usize::from(on));
}

fn act_on_controls(s: &mut State, act: u32) {
    let rows = control_rows();
    let at = s.menu.cursor[TAB_CONTROLS].min(rows.len().saturating_sub(1));
    let Some(&cur) = rows.get(at) else { return };
    s.menu.note = None;

    if let Some(e) = s.menu.edit {
        let n = control_choice_count(cur);
        if act & (UP | LEFT) != 0 {
            s.menu.edit = Some((e + n - 1) % n);
        } else if act & (DOWN | RIGHT) != 0 {
            s.menu.edit = Some((e + 1) % n);
        } else if act & CONFIRM != 0 {
            s.menu.edit = None;
            apply_control_edit(s, cur, e);
        } else if act & BACK != 0 {
            s.menu.edit = None;
        }
        return;
    }

    if act & UP != 0 {
        s.menu.cursor[TAB_CONTROLS] = (at + rows.len() - 1) % rows.len();
    } else if act & DOWN != 0 {
        s.menu.cursor[TAB_CONTROLS] = (at + 1) % rows.len();
    } else if act & (LEFT | PREV_PAGE) != 0 {
        s.menu.page = (TAB_CONTROLS + PAGE_COUNT - 1) % PAGE_COUNT;
    } else if act & (RIGHT | NEXT_PAGE) != 0 {
        s.menu.page = (TAB_CONTROLS + 1) % PAGE_COUNT;
    } else if act & CONFIRM != 0 {
        match cur {
            ControlRow::Enabled if mouse::controls_mode() == mouse::ControlsMode::Pad => {
                s.menu.note = Some(
                    "Fixed by LARP_CONTROLS=pad in the environment: not changed here.".to_owned(),
                );
            }
            ControlRow::Bind(control_idx) => {
                mouse::set_capturing_rebind(true);
                s.menu.rebind = Some(Rebind {
                    control_idx,
                    wait_release: true,
                });
                s.menu.note = Some(
                    "Press any keyboard key or Mouse3/4/5 (Esc cancels, Del clears).".to_owned(),
                );
            }
            _ => {
                s.menu.edit = Some(control_current_edit_idx(cur));
            }
        }
    } else if act & BACK != 0 {
        close(s);
        return;
    }
    keep_cursor_in_view(s);
}

/// The file's value of option `o` becomes `to`: written to the file at
/// once, and given to the title at once or at the next start.
pub(super) fn change(s: &mut State, o: usize, to: Pick) {
    let opt = &mut s.opts[o];
    if opt.wanted == to {
        return;
    }
    let (was, def) = (opt.text(opt.wanted), opt.def);
    opt.wanted = to;
    let text = to.map_or("default", |i| def.choices[i].text);
    s.file.set(def.key, text, def.page);
    let saved = match save(&s.path, &s.file.text()) {
        Ok(()) => format!("written to {}", s.path.display()),
        Err(e) => format!("not written to {} ({e})", s.path.display()),
    };
    let opt = &mut s.opts[o];
    let when = match opt.when(s.live) {
        w @ (When::Now | When::Reset) if !def.target.in_block() => {
            opt.running = to;
            super::ours(def.target, to.map(|i| def.choices[i].value));
            if w == When::Now {
                "at once, by the layer"
            } else {
                "at the title's frame reset, which the layer asks for"
            }
            .to_owned()
        }
        w @ (When::Now | When::Reset) => {
            opt.queued = Some(to);
            QUEUED.store(true, std::sync::atomic::Ordering::Release);
            if w == When::Now {
                "at once"
            } else {
                "at once, by the title's frame reset"
            }
            .to_owned()
        }
        When::Start(why) => format!("at the next start ({why})"),
    };
    println!(
        "settings       menu: {} {} -> {}, {when}; {saved}",
        def.key,
        was,
        opt.text(to)
    );
}

/// Words / characters of `text` in lines of at most `width` display columns.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut col = 0usize;
    let mut is_first_word = true;
    for word in text.split_whitespace() {
        let word_w = larp_core::i18n::display_width(word);
        let need_space = usize::from(!is_first_word && col > 0);
        if col > 0 && col + need_space + word_w <= width {
            let line = lines.last_mut().expect("one line at least");
            if need_space > 0 {
                line.push(' ');
                col += 1;
            }
            line.push_str(word);
            col += word_w;
        } else if word_w <= width {
            if col > 0 {
                lines.push(String::new());
            }
            let line = lines.last_mut().expect("one line at least");
            line.push_str(word);
            col = word_w;
        } else {
            // Long CJK run or unspaced token: break on char boundaries by display width.
            if col > 0 && need_space > 0 {
                let first_cw = word.chars().next().map_or(1, larp_core::i18n::char_width);
                if col + 1 + first_cw <= width {
                    lines.last_mut().expect("one line at least").push(' ');
                    col += 1;
                } else {
                    lines.push(String::new());
                    col = 0;
                }
            }
            for ch in word.chars() {
                let cw = larp_core::i18n::char_width(ch);
                if col > 0 && col + cw > width {
                    lines.push(String::new());
                    col = 0;
                }
                lines.last_mut().expect("one line at least").push(ch);
                col += cw;
            }
        }
        is_first_word = false;
    }
    lines
}

fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
    Span {
        column,
        text: text.into(),
        tone,
    }
}

fn row(band: Band, spans: Vec<Span>) -> Row {
    Row { band, spans }
}

fn rule() -> Row {
    row(Band::Rule, Vec::new())
}

fn when_text(when: When) -> (&'static str, Tone) {
    match when {
        When::Now => (larp_core::i18n::text("menu.when.now"), Tone::Now),
        When::Reset => (larp_core::i18n::text("menu.when.reset"), Tone::Now),
        When::Start(_) => (larp_core::i18n::text("menu.when.start"), Tone::Later),
    }
}

pub(super) fn setting_label(def: &larp_game::settings::Setting) -> &str {
    let key = format!("setting.{}.label", def.key);
    larp_core::i18n::lookup(&key).unwrap_or(def.label)
}

pub(super) fn setting_about(def: &larp_game::settings::Setting) -> &str {
    let key = format!("setting.{}.about", def.key);
    larp_core::i18n::lookup(&key).unwrap_or(def.about)
}

fn title_row(page: usize) -> Row {
    let mut title = vec![span(1, larp_core::i18n::text("menu.title"), Tone::Heading)];
    let page_names = page_names();
    let tabs_width: u16 = page_names
        .iter()
        .map(|name| larp_core::i18n::display_width(name) as u16 + 4)
        .sum();
    let mut column = (COLUMNS - 2).saturating_sub(tabs_width);
    for (i, name) in page_names.iter().enumerate() {
        let tone = if i == page { Tone::Value } else { Tone::Dim };
        let text = if i == page {
            format!("[{name}]")
        } else {
            format!(" {name} ")
        };
        let width = larp_core::i18n::display_width(&text) as u16 + 2;
        title.push(span(column, text, tone));
        column += width;
    }
    row(Band::Title, title)
}

fn control_row_info(item: ControlRow) -> (&'static str, String, &'static str, &'static str) {
    let on_off = |v: bool| if v { "on".to_owned() } else { "off".to_owned() };
    match item {
        ControlRow::Profile => (
            "Controls profile",
            mouse::profile().label().to_owned(),
            "preset",
            "Modern PC = the built-in layout, Classic PC = traditional PC action layout. Picking one replaces every binding; changing even one binding turns it into Custom.",
        ),
        ControlRow::Enabled => (
            "Mouse & keyboard",
            on_off(mouse::live_enabled()),
            if mouse::controls_mode() == mouse::ControlsMode::Pad {
                "env"
            } else {
                "now"
            },
            "Enable PC mouse & keyboard input (controllers still work; LARP_CONTROLS=pad locks off).",
        ),
        ControlRow::Sensitivity => (
            "Mouse sensitivity",
            format!("{:.2}", mouse::look_sensitivity()),
            "now",
            "Mouse look speed multiplier (works for both stick and direct camera; [ and ] adjust live).",
        ),
        ControlRow::InvertY => (
            "Invert mouse Y",
            on_off(mouse::look_invert_y()),
            "now",
            "Invert vertical mouse camera look.",
        ),
        ControlRow::WheelInvert => (
            "Invert wheel scroll",
            on_off(mouse::wheel_invert()),
            "now",
            "Reverse scroll wheel direction for weapon/radio cycling.",
        ),
        ControlRow::VehicleAutoCenter => (
            "Vehicle auto-center",
            match mouse::vehicle_auto_center_mode() {
                mouse::AutoCenterMode::Off => "off".to_owned(),
                mouse::AutoCenterMode::Auto => "auto (1.5s)".to_owned(),
                mouse::AutoCenterMode::On => "on".to_owned(),
            },
            if crate::vehicle::auto_center_hook_active() {
                "now"
            } else {
                "restart"
            },
            "Vehicle camera auto-center: on (stock), auto (1.5s mouse hold), or off (F8 cycles live when hooked).",
        ),
        ControlRow::KeyboardDriving => (
            larp_core::i18n::text("controls.keyboard_driving.label"),
            larp_core::i18n::text(if mouse::keyboard_driving_wanted() { "menu.choice.on" } else { "menu.choice.off" }).to_owned(),
            if mouse::keyboard_driving_wanted() == crate::vehicle::keyboard_driving() {
                "now"
            } else {
                "restart"
            },
            larp_core::i18n::text("controls.about.keyboard_driving"),
        ),
        ControlRow::Bind(i) => {
            let m = mouse::CONTROLS[i];
            (m.label, mouse::format_binding(m.key), "rebind", m.about)
        }
        ControlRow::ResetDefaults => (
            "Reset / Preset",
            "choose...".to_owned(),
            "action",
            "Reset to Standard PC defaults or apply Standard FPS preset (crouch=Shift, sprint=Ctrl).",
        ),
    }
}

fn show_controls(s: &State) {
    let list = control_rows();
    let at = s.menu.cursor[TAB_CONTROLS].min(list.len().saturating_sub(1));
    let top = s.menu.top[TAB_CONTROLS];
    let mut rows = Vec::new();
    rows.push(title_row(TAB_CONTROLS));
    rows.push(row(
        Band::Plain,
        vec![
            span(
                1,
                "Live Mouse & Keyboard settings (saved to controls.ini).",
                Tone::Dim,
            ),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, list.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());

    for slot in 0..VISIBLE {
        let Some(&item) = list.get(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = top + slot == at;
        let (label, value, tag, _) = control_row_info(item);
        let label_tone = if selected { Tone::Heading } else { Tone::Text };
        let mut spans = vec![span(LABEL_AT, label, label_tone)];
        let tag_tone = match tag {
            "env" => Tone::Fixed,
            "restart" => Tone::Later,
            _ => Tone::Now,
        };
        if selected && s.menu.rebind.is_some() {
            spans.push(span(VALUE_AT, "[ Press key... ]", Tone::Later));
            spans.push(span(WHEN_AT, "listening", Tone::Later));
        } else if selected && let Some(e) = s.menu.edit {
            spans.push(span(
                VALUE_AT,
                format!("< {} >", control_edit_choice_text(item, e)),
                Tone::Value,
            ));
            spans.push(span(WHEN_AT, tag, tag_tone));
        } else {
            spans.push(span(VALUE_AT, value, Tone::Value));
            spans.push(span(WHEN_AT, tag, tag_tone));
        }
        rows.push(row(
            if selected {
                Band::Selected
            } else {
                Band::Plain
            },
            spans,
        ));
    }

    rows.push(rule());
    let selected_about = list
        .get(at)
        .map(|&item| control_row_info(item).3)
        .unwrap_or("");
    let mut about = wrap(selected_about, (COLUMNS - 2) as usize);
    about.resize(ABOUT_ROWS, String::new());
    for line in about.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, Tone::Text)]));
    }

    let effect_text = if s.menu.rebind.is_some() {
        "Press any keyboard key or Mouse3/4/5 to bind. Esc cancels; Delete clears the binding.".to_owned()
    } else if let Some(ControlRow::Bind(i)) = list.get(at).copied() {
        format!(
            "Default: {}. Applies immediately and updates controls.ini (keycap prompts update on restart).",
            mouse::CONTROLS[i].default_text
        )
    } else {
        "Applies immediately and updates controls.ini. Hotkeys while captured: [ / ] adjust sensitivity."
            .to_owned()
    };
    let mut effect = wrap(&effect_text, (COLUMNS - 2) as usize);
    effect.resize(EFFECT_ROWS, String::new());
    for line in effect.into_iter().take(EFFECT_ROWS) {
        rows.push(row(
            Band::Plain,
            vec![span(
                1,
                line,
                if s.menu.rebind.is_some() {
                    Tone::Later
                } else {
                    Tone::Now
                },
            )],
        ));
    }

    let max_status = (COLUMNS - 2) as usize;
    let mut status = s
        .menu
        .note
        .clone()
        .unwrap_or_else(|| format!("File: {}", mouse::controls_path().display()));
    if status.len() > max_status {
        let keep = max_status.saturating_sub(3);
        let tail: String = status
            .chars()
            .rev()
            .take(keep)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        status = format!("...{tail}");
    }
    rows.push(row(Band::Plain, vec![span(1, status, Tone::Later)]));
    rows.push(rule());
    let hints = if s.menu.rebind.is_some() {
        "Press new key/Mouse3-5   Esc cancel   Delete clear"
    } else if s.menu.edit.is_some() {
        "Left/Right choose   A/Enter set   B/Esc cancel"
    } else {
        "Up/Down move  Left/Right tab  Enter edit/rebind  Esc close  F10 hide"
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

/// The menu as it stands, shown from the next present: the new look, or
/// the classic panel if it is chosen or the new look cannot be painted.
fn show(s: &State) {
    // `LARP_MENU_LOOK=oplite`: the classic menu's pages, rows and keys as our own ImGui menu,
    // `show_drawn`.
    if larp_gpu::overlay::menu_drawn() {
        show_drawn(s);
        return;
    }
    // (`LARP_OPLITE_UI=1`: the classic panel, drawn in the alternate look by the overlay.)
    if larp_gpu::overlay::oplite::on() {
        show_classic(s);
        return;
    }
    if !classic(s) && super::look::show(s) {
        return;
    }
    show_classic(s);
}

/// The classic panel for the menu as it stands.
fn show_classic(s: &State) {
    let page = s.menu.page;
    if page == TAB_CONTROLS {
        show_controls(s);
        return;
    }
    let list = on_page(s, page);
    let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
    let top = s.menu.top[page];
    let mut rows = Vec::new();
    rows.push(title_row(page));
    let about_page = if list.iter().any(|&o| !special(o) && s.opts[o].def.page == Page::Untested) {
        larp_core::i18n::text("menu.page_about.untested")
    } else {
        larp_core::i18n::text("menu.page_about.picture")
    };
    rows.push(row(
        Band::Plain,
        vec![
            span(1, about_page, Tone::Dim),
            span(WHEN_AT + 6, format!("{}/{}", at + 1, list.len()), Tone::Dim),
        ],
    ));
    rows.push(rule());
    for slot in 0..VISIBLE {
        let Some(&o) = list.get(top + slot) else {
            rows.push(row(Band::Plain, Vec::new()));
            continue;
        };
        let selected = top + slot == at;
        // (`LARP_OPLITE_UI=1`: one of its look's rows, `super::oplite`.)
        if let Some(i) = oplite_row(o) {
            let tone = if selected { Tone::Heading } else { Tone::Text };
            let (label, value) = super::oplite::text(s, i);
            rows.push(row(
                if selected { Band::Selected } else { Band::Plain },
                vec![
                    span(LABEL_AT, label, tone),
                    span(VALUE_AT, value, Tone::Value),
                    span(WHEN_AT, larp_core::i18n::text("menu.when.now"), Tone::Now),
                ],
            ));
            continue;
        }
        if let Some(k) = bench_row(o) {
            let tone = if selected { Tone::Heading } else { Tone::Text };
            let value = larp_gpu::bench_state_text();
            rows.push(row(
                if selected { Band::Selected } else { Band::Plain },
                vec![span(LABEL_AT, BENCH_BUTTONS[k].0, tone), span(VALUE_AT, &value, Tone::Value)],
            ));
            continue;
        }
        if let Some(k) = live_row(o).map(|k| (k, false)).or(place_row(o).map(|k| (k, true))) {
            let tone = if selected { Tone::Heading } else { Tone::Text };
            let (label, value) = if k.1 { place_text(k.0) } else { live_text(k.0) };
            rows.push(row(
                if selected { Band::Selected } else { Band::Plain },
                vec![
                    span(LABEL_AT, label, tone),
                    span(VALUE_AT, value, Tone::Value),
                    span(WHEN_AT, larp_core::i18n::text("menu.when.now"), Tone::Now),
                ],
            ));
            continue;
        }
        if special(o) {
            let tone = if selected { Tone::Heading } else { Tone::Text };
            let (label, value, when) = match o {
                STYLE_ROW => ("look.menu_style.label", "look.menu_style.classic", "menu.when.now"),
                EXPORT_ROW => ("look.share.export.label", "look.share.export.value", "menu.when.now"),
                _ => ("look.share.import.label", "look.share.import.value", "menu.when.now"),
            };
            rows.push(row(
                if selected { Band::Selected } else { Band::Plain },
                vec![
                    span(LABEL_AT, larp_core::i18n::text(label), tone),
                    span(VALUE_AT, larp_core::i18n::text(value), Tone::Value),
                    span(WHEN_AT, larp_core::i18n::text(when), Tone::Now),
                ],
            ));
            continue;
        }
        let opt = &s.opts[o];
        let label_tone = if selected { Tone::Heading } else { Tone::Text };
        let mut spans = vec![span(LABEL_AT, setting_label(opt.def), label_tone)];
        match (&opt.env, s.menu.edit.filter(|_| selected)) {
            (Some((text, _)), _) => {
                spans.push(span(VALUE_AT, text.clone(), Tone::Fixed));
                spans.push(span(
                    WHEN_AT,
                    larp_core::i18n::text("menu.when.env"),
                    Tone::Fixed,
                ));
            }
            (None, Some(e)) => {
                spans.push(span(
                    VALUE_AT,
                    format!("< {} >", opt.display_text(pick(e))),
                    Tone::Value,
                ));
                let (w, t) = when_text(opt.when(s.live));
                spans.push(span(WHEN_AT, w, t));
            }
            (None, None) => {
                spans.push(span(VALUE_AT, opt.display_text(opt.wanted), Tone::Value));
                let (w, t) = when_text(opt.when(s.live));
                spans.push(span(WHEN_AT, w, t));
            }
        }
        // A value longer than its column: the when-column gives way to it.
        if spans.iter().any(|sp| sp.column == VALUE_AT && larp_core::i18n::display_width(&sp.text) as u16 >= WHEN_AT - VALUE_AT) {
            spans.retain(|sp| sp.column != WHEN_AT);
        }
        rows.push(row(
            if selected {
                Band::Selected
            } else {
                Band::Plain
            },
            spans,
        ));
    }
    rows.push(rule());
    let special_row = list.get(at).copied().filter(|&o| special(o));
    let selected = list.get(at).filter(|&&o| !special(o)).map(|&o| &s.opts[o]);
    let mut about = match (selected, special_row) {
        (Some(o), _) => wrap(setting_about(o.def), (COLUMNS - 2) as usize),
        (None, Some(o)) if live_row(o).is_some() => wrap(LIVE[LIVE_ROW - o].about, (COLUMNS - 2) as usize),
        (None, Some(o)) if place_row(o).is_some() => wrap(PLACE[PLACE_ROW - o].about, (COLUMNS - 2) as usize),
        (None, Some(o)) if bench_row(o).is_some() => wrap(&bench_about(), (COLUMNS - 2) as usize),
        (None, Some(STYLE_ROW)) => wrap(larp_core::i18n::text("look.menu_style.about"), (COLUMNS - 2) as usize),
        (None, Some(EXPORT_ROW)) => wrap(&larp_core::i18n::format("look.share.export.about", &[&share::FILE_NAME]), (COLUMNS - 2) as usize),
        // (`LARP_OPLITE_UI=1`: one of its look's rows, `super::oplite`.)
        (None, Some(o)) if oplite_row(o).is_some() => {
            wrap(super::oplite::about(OPLITE_ROW - o), (COLUMNS - 2) as usize)
        }
        (None, Some(_)) => wrap(larp_core::i18n::text("look.share.import.about"), (COLUMNS - 2) as usize),
        (None, None) => Vec::new(),
    };
    about.resize(ABOUT_ROWS, String::new());
    for line in about.into_iter().take(ABOUT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, Tone::Text)]));
    }
    let (effect, effect_tone, state_line) = match selected {
        Some(o) => match (&o.env, o.def.env) {
            (Some((text, _)), Some(var)) => (
                larp_core::i18n::format("menu.effect.env", &[&var, text]),
                Tone::Fixed,
                String::new(),
            ),
            _ => {
                let when = o.when(s.live);
                let tone = if matches!(when, When::Now | When::Reset) {
                    Tone::Now
                } else {
                    Tone::Later
                };
                let running = if o.wanted != o.running && !matches!(when, When::Now | When::Reset) {
                    larp_core::i18n::format("menu.status.this_run", &[&o.display_text(o.running)])
                } else {
                    super::ours_status(o.def.target)
                };
                (file::when_localized(when), tone, running)
            }
        },
        None => (String::new(), Tone::Dim, String::new()),
    };
    let mut effect = wrap(&effect, (COLUMNS - 2) as usize);
    effect.resize(EFFECT_ROWS, String::new());
    for line in effect.into_iter().take(EFFECT_ROWS) {
        rows.push(row(Band::Plain, vec![span(1, line, effect_tone)]));
    }
    let line = s.menu.note.clone().unwrap_or(state_line);
    rows.push(row(Band::Plain, vec![span(1, line, Tone::Later)]));
    if s.manager.is_none() && selected.is_some_and(|o| o.def.target.in_block()) {
        let last = rows.len() - 1;
        rows[last] = row(
            Band::Plain,
            vec![span(
                1,
                larp_core::i18n::text("menu.status.no_hooks"),
                Tone::Fixed,
            )],
        );
    }
    rows.push(rule());
    let hints = if s.menu.edit.is_some() {
        larp_core::i18n::text("menu.hints.edit")
    } else {
        larp_core::i18n::text("menu.hints.browse")
    };
    rows.push(row(Band::Plain, vec![span(1, hints, Tone::Dim)]));
    overlay::show(Panel {
        columns: COLUMNS,
        rows,
    });
}

/// `text` with its first letter a capital.
fn capital(text: &str) -> String {
    // Names written as their makers write them ("dlss" DLSS, "dittosr" DittoSR), the rest as it is.
    const NAMES: &[(&str, &str)] = &[
        ("dlss", "DLSS"), ("dlaa", "DLAA"), ("fsr", "FSR"), ("fsr3", "FSR 3"), ("fsr4", "FSR 4"), ("xess", "XeSS"),
        ("taa", "TAA"), ("hdr", "HDR"), ("sdr", "SDR"), ("rr", "RR"), ("fg", "FG"), ("mfg", "MFG"), ("vrr", "VRR"),
        ("nvapi", "NVAPI"), ("fps", "FPS"), ("vram", "VRAM"), ("lod", "LOD"), ("dittosr", "DittoSR"), ("nis", "NIS"),
        ("cas", "CAS"), ("rcas", "RCAS"), ("ssao", "SSAO"), ("hbao", "HBAO"), ("dof", "DOF"),
    ];
    let words: Vec<String> = text
        .split(' ')
        .map(|w| {
            let core = w.trim_matches(|c: char| !c.is_alphanumeric());
            match NAMES.iter().find(|(k, _)| core.eq_ignore_ascii_case(k)) {
                Some((_, name)) if !core.is_empty() => w.replacen(core, name, 1),
                _ => w.to_owned(),
            }
        })
        .collect();
    let joined = words.join(" ");
    let mut c = joined.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

/// The menu as it stands
/// for the ImGui drawing (`LARP_MENU_LOOK=oplite`, `larp_gpu::overlay::show_menu`), shown from the next present: the
/// classic menu's pages (Picture, Controls, Untested), every row of the page (the drawing scrolls), the cursor, the
/// value being chosen, the selected row's description, when its change takes effect and the note, and the classic
/// menu's keys.
fn show_drawn(s: &State) {
    use larp_gpu::overlay::{MenuHint, MenuKeys, MenuKind, MenuRow, MenuTone, MenuView};
    let page = s.menu.page;
    let names = page_names();
    let hint = |keys: &[&str], text: &str| MenuHint { keys: keys.iter().map(|k| (*k).to_owned()).collect(), text: text.to_owned() };
    let ink = |tone: Tone| match tone {
        Tone::Now => MenuTone::Now,
        Tone::Later => MenuTone::Later,
        Tone::Fixed => MenuTone::Fixed,
        _ => MenuTone::Dim,
    };
    let (rows, cursor, about, effect, tone, note, hints) = if page == TAB_CONTROLS {
        let list = control_rows();
        let at = s.menu.cursor[TAB_CONTROLS].min(list.len().saturating_sub(1));
        let rows = list
            .iter()
            .enumerate()
            .map(|(i, &item)| {
                let (label, value, tag, _) = control_row_info(item);
                let count = control_choice_count(item);
                let editing = s.menu.edit.filter(|_| i == at);
                let listening = i == at && s.menu.rebind.is_some();
                let place = editing.unwrap_or_else(|| control_current_edit_idx(item));
                let value = if listening {
                    "[ Press key... ]".to_owned()
                } else if editing.is_some() {
                    control_edit_choice_text(item, place)
                } else {
                    value
                };
                let kind = match item {
                    _ if listening => MenuKind::Action,
                    ControlRow::Bind(_) => MenuKind::Action,
                    ControlRow::ResetDefaults if editing.is_none() => MenuKind::Action,
                    ControlRow::Enabled | ControlRow::InvertY | ControlRow::WheelInvert | ControlRow::KeyboardDriving => {
                        MenuKind::Switch(place == 1)
                    }
                    _ => MenuKind::Choice,
                };
                let choices = match (item, kind) {
                    (ControlRow::Bind(_), _) | (_, MenuKind::Action) => Vec::new(),
                    (_, MenuKind::Switch(_)) => vec!["Off".to_owned(), "On".to_owned()],
                    _ => (0..count).map(|j| capital(&control_edit_choice_text(item, j))).collect(),
                };
                let section = match item {
                    ControlRow::Bind(_) => "Bindings",
                    ControlRow::ResetDefaults => "Reset",
                    _ => "Mouse and keys",
                };
                MenuRow {
                    label: label.to_owned(),
                    value: capital(&value),
                    index: place as u32 + 1,
                    count: count as u32,
                    kind,
                    fixed: tag == "env",
                    later: tag == "restart",
                    default: true,
                    about: control_row_info(item).3.to_owned(),
                    choices,
                    section: section.to_owned(),
                    slider: false,
                }
            })
            .collect();
        let about = list.get(at).map_or("", |&item| control_row_info(item).3).to_owned();
        let effect = if s.menu.rebind.is_some() {
            "Press any keyboard key or Mouse3/4/5 to bind. Esc cancels; Delete clears the binding.".to_owned()
        } else if let Some(ControlRow::Bind(i)) = list.get(at).copied() {
            format!(
                "Default: {}. Applies immediately and updates controls.ini (keycap prompts update on restart).",
                mouse::CONTROLS[i].default_text
            )
        } else {
            "Applies immediately and updates controls.ini. Hotkeys while captured: [ / ] adjust sensitivity.".to_owned()
        };
        let tone = if s.menu.rebind.is_some() { Tone::Later } else { Tone::Now };
        // The status, its end kept where it is long (a path), as the classic panel keeps it.
        let mut note = s.menu.note.clone().unwrap_or_else(|| format!("File: {}", mouse::controls_path().display()));
        const NOTE_MOST: usize = 64;
        if note.chars().count() > NOTE_MOST {
            let tail: Vec<char> = note.chars().rev().take(NOTE_MOST - 3).collect();
            note = format!("...{}", tail.into_iter().rev().collect::<String>());
        }
        let hints = if s.menu.rebind.is_some() {
            vec![hint(&["Esc"], "Cancel"), hint(&["Del"], "Clear")]
        } else if s.menu.edit.is_some() {
            vec![hint(&["\u{2190}", "\u{2192}"], "Choose"), hint(&["A", "Enter"], "Set"), hint(&["B", "Esc"], "Cancel")]
        } else {
            vec![hint(&["A", "Enter"], "Edit / rebind"), hint(&["Q", "E"], "Page"), hint(&["B", "Esc"], "Close")]
        };
        (rows, at, about, effect, tone, note, hints)
    } else {
        let list = on_page(s, page);
        let at = s.menu.cursor[page].min(list.len().saturating_sub(1));
        let rows = list
            .iter()
            .enumerate()
            .map(|(i, &o)| {
                // (`LARP_OPLITE_UI=1`: one of its look's rows; not with this look, kept so that
                // no row is lost.)
                if let Some(k) = oplite_row(o) {
                    let (label, value) = super::oplite::text(s, k);
                    return MenuRow {
                        label: label.to_owned(),
                        value: value.to_owned(),
                        kind: MenuKind::Action,
                        default: true,
                        about: super::oplite::about(k).to_owned(),
                        section: "Look".to_owned(),
                        ..MenuRow::default()
                    };
                }
                if let Some(k) = bench_row(o) {
                    return MenuRow {
                        label: BENCH_BUTTONS[k].0.to_owned(),
                        value: larp_gpu::bench_state_text(),
                        kind: MenuKind::Action,
                        default: true,
                        about: bench_about(),
                        section: "Benchmark".to_owned(),
                        ..MenuRow::default()
                    };
                }
                if let Some(k) = place_row(o) {
                    let (label, value) = place_text(k);
                    let available = larp_gpu::core_classes_available();
                    let now = larp_gpu::place_of(PLACE[k].group);
                    return MenuRow {
                        label: label.to_owned(),
                        value: value.to_owned(),
                        index: 1 + u32::from(now),
                        count: PLACE_CHOICES.len() as u32,
                        kind: MenuKind::Choice,
                        fixed: !available,
                        default: now == place_start()[k],
                        about: PLACE[k].about.to_owned(),
                        choices: if available { PLACE_CHOICES.iter().map(|c| (*c).to_owned()).collect() } else { Vec::new() },
                        section: "Where threads run".to_owned(),
                        ..MenuRow::default()
                    };
                }
                if let Some(k) = live_row(o) {
                    let (label, value) = live_text(k);
                    let on = (LIVE[k].now)();
                    let available = (LIVE[k].available)();
                    return MenuRow {
                        label: label.to_owned(),
                        value: value.to_owned(),
                        index: 1 + u32::from(on),
                        count: 2,
                        kind: if available { MenuKind::Switch(on) } else { MenuKind::Choice },
                        fixed: !available,
                        default: on == live_start()[k],
                        about: LIVE[k].about.to_owned(),
                        choices: if available { vec!["Off".to_owned(), "On".to_owned()] } else { Vec::new() },
                        section: "Threads and builders".to_owned(),
                        ..MenuRow::default()
                    };
                }
                if special(o) {
                    let (label, value) = match o {
                        STYLE_ROW => ("look.menu_style.label", "look.menu_style.classic"),
                        EXPORT_ROW => ("look.share.export.label", "look.share.export.value"),
                        _ => ("look.share.import.label", "look.share.import.value"),
                    };
                    let about = match o {
                        STYLE_ROW => larp_core::i18n::text("look.menu_style.about").to_owned(),
                        EXPORT_ROW => larp_core::i18n::format("look.share.export.about", &[&share::FILE_NAME]),
                        _ => larp_core::i18n::text("look.share.import.about").to_owned(),
                    };
                    return MenuRow {
                        label: larp_core::i18n::text(label).to_owned(),
                        value: capital(larp_core::i18n::text(value)),
                        kind: MenuKind::Action,
                        default: true,
                        about,
                        section: "Menu and settings".to_owned(),
                        ..MenuRow::default()
                    };
                }
                let opt = &s.opts[o];
                let shown = if i == at { s.menu.edit.map_or(opt.wanted, pick) } else { opt.wanted };
                let switch = opt.def.choices.iter().map(|c| c.text).eq(["off", "on"]);
                let on = match shown {
                    Some(c) => opt.def.choices[c].value != 0.0,
                    None => opt.title.is_some_and(|v| v != 0.0),
                };
                let value = match &opt.env {
                    Some((text, _)) => capital(text),
                    None => capital(&opt.display_text(shown)),
                };
                let untested = opt.def.page == Page::Untested;
                let mut about = setting_about(opt.def).to_owned();
                if untested {
                    about = format!("Untested. {about}");
                }
                if let (Some((text, _)), Some(var)) = (&opt.env, opt.def.env) {
                    about = format!("{} {about}", larp_core::i18n::format("menu.effect.env", &[&var, text]).trim_end_matches('.').to_owned() + ".");
                }
                // The default first, then the option's own values, as `index` counts them.
                let choices: Vec<String> =
                    std::iter::once(None).chain((0..opt.def.choices.len()).map(Some)).map(|p| capital(&opt.display_text(p))).collect();
                let slider = opt.def.choices.len() >= 5 && opt.def.choices.iter().all(|c| c.text.trim().parse::<f64>().is_ok());
                MenuRow {
                    label: setting_label(opt.def).to_owned(),
                    value,
                    index: index(shown) as u32 + 1,
                    count: opt.def.choices.len() as u32 + 1,
                    kind: if switch { MenuKind::Switch(on) } else { MenuKind::Choice },
                    fixed: opt.env.is_some(),
                    later: matches!(opt.when(s.live), When::Start(_)),
                    default: shown.is_none(),
                    about,
                    choices,
                    section: section_of(page, opt.def.key, untested).to_owned(),
                    slider,
                }
            })
            .collect();
        let special_row = list.get(at).copied().filter(|&o| special(o));
        let selected = list.get(at).filter(|&&o| !special(o)).map(|&o| &s.opts[o]);
        let about = match (selected, special_row) {
            // The untested ones say so, now that they share pages with the tested.
            (Some(o), _) if o.def.page == Page::Untested => format!("Untested. {}", setting_about(o.def)),
            (Some(o), _) => setting_about(o.def).to_owned(),
            (None, Some(o)) if live_row(o).is_some() => LIVE[LIVE_ROW - o].about.to_owned(),
            (None, Some(o)) if place_row(o).is_some() => PLACE[PLACE_ROW - o].about.to_owned(),
            (None, Some(o)) if bench_row(o).is_some() => bench_about(),
            (None, Some(STYLE_ROW)) => larp_core::i18n::text("look.menu_style.about").to_owned(),
            (None, Some(EXPORT_ROW)) => larp_core::i18n::format("look.share.export.about", &[&share::FILE_NAME]),
            (None, Some(o)) if oplite_row(o).is_some() => super::oplite::about(OPLITE_ROW - o).to_owned(),
            (None, Some(_)) => larp_core::i18n::text("look.share.import.about").to_owned(),
            (None, None) => String::new(),
        };
        let (effect, tone, state_line) = match selected {
            Some(o) => match (&o.env, o.def.env) {
                (Some((text, _)), Some(var)) => (larp_core::i18n::format("menu.effect.env", &[&var, text]), Tone::Fixed, String::new()),
                _ => {
                    let when = o.when(s.live);
                    let tone = if matches!(when, When::Now | When::Reset) { Tone::Now } else { Tone::Later };
                    let running = if o.wanted != o.running && !matches!(when, When::Now | When::Reset) {
                        larp_core::i18n::format("menu.status.this_run", &[&o.display_text(o.running)])
                    } else {
                        super::ours_status(o.def.target)
                    };
                    (file::when_localized(when), tone, running)
                }
            },
            None if special_row.and_then(bench_row).is_some() => (
                "Runs now: a minute measured a route (all four: about 5 minutes); the camera comes back by itself".to_owned(),
                Tone::Now,
                String::new(),
            ),
            None if special_row.and_then(live_row).is_some() || special_row.and_then(place_row).is_some() => (
                "Takes effect now; not kept for the next start".to_owned(),
                Tone::Now,
                String::new(),
            ),
            None => (String::new(), Tone::Dim, String::new()),
        };
        let mut note = s.menu.note.clone().unwrap_or(state_line);
        if s.manager.is_none() && selected.is_some_and(|o| o.def.target.in_block()) {
            note = larp_core::i18n::text("menu.status.no_hooks").to_owned();
        }
        let hints = if s.menu.edit.is_some() {
            vec![hint(&["\u{2190}", "\u{2192}"], "Choose"), hint(&["A", "Enter"], "Set"), hint(&["B", "Esc"], "Cancel")]
        } else {
            vec![hint(&["A", "Enter"], "Change"), hint(&["Q", "E"], "Page"), hint(&["B", "Esc"], "Close")]
        };
        (rows, at, about, effect, tone, note, hints)
    };
    let view = MenuView {
        title: larp_core::i18n::text("menu.title").to_uppercase(),
        tabs: names.iter().map(|n| n.to_uppercase()).collect(),
        tab_shown: page,
        section: names[page].to_uppercase(),
        rows,
        cursor,
        editing: s.menu.edit.is_some(),
        about,
        effect,
        effect_tone: ink(tone),
        note,
        subtitle: page_line(page).to_owned(),
        can_reset: page != TAB_CONTROLS,
        reset_asking: s.menu.reset_ask,
        keys_used: s.menu.keys_used,
        vram: vram_view(s, page),
    };
    let keys = MenuKeys { corner: None, hints, about_lines: ABOUT_ROWS as u32, fill: false };
    larp_gpu::overlay::show_menu(&view, Some(&keys));
}

// ---- the video memory card ----------------------------------------------------------------------------------------
//
// On the Display, Upscaling and Textures pages, a card at the head: the card's memory in use now and the budget the
// system gives the game (measured where the menu is drawn, `larp_gpu`'s overlay), about how much each costed feature in
// effect takes, and about how much a choice waiting for the next start adds or gives back. A change that takes effect
// while the game runs shows in the measured use itself a moment later. The approximate figures: the output's targets
// along a line through 1920x1080 (none), 2560x1440 (0.5 GB) and 3840x2160 (1.1 GB), DLSS's own share by its mode,
// Ray Reconstruction's and frame generation's by its count, as measured on a card of 8 GB;
// what is not costed (textures, shadows, ray tracing) is in the measured use alone.

/// The card for `page`, or none on a page without costed features.
fn vram_view(s: &State, page: usize) -> Option<larp_gpu::overlay::MenuVram> {
    if ![TAB_DISPLAY, TAB_UPSCALING, TAB_TEXTURES].contains(&page) {
        return None;
    }
    // Each costed option's text in effect now and the one waiting for the next start.
    let pick_text = |o: &super::Opt, pick: Pick| pick.map(|i| o.def.choices[i].text.to_owned());
    let mut now: std::collections::HashMap<&str, Option<String>> = std::collections::HashMap::new();
    let mut next: std::collections::HashMap<&str, Option<String>> = std::collections::HashMap::new();
    let mut waiting: Vec<&str> = Vec::new();
    for o in &s.opts {
        let key = o.def.key;
        if !["resolution", "upscaler", "upscaler_mode", "frame_generation"].contains(&key) {
            continue;
        }
        if let Some((text, _)) = &o.env {
            now.insert(key, Some(text.clone()));
            next.insert(key, Some(text.clone()));
            continue;
        }
        now.insert(key, pick_text(o, o.running));
        let later = !matches!(o.when(s.live), When::Now | When::Reset);
        if later && o.wanted != o.running {
            next.insert(key, pick_text(o, o.wanted));
            waiting.push(setting_label(o.def));
        } else {
            next.insert(key, pick_text(o, o.running));
        }
    }
    let nvidia = larp_gpu::adapter_info().is_some_and(|(vendor, _)| vendor == 0x10de);
    let parts = |set: &std::collections::HashMap<&str, Option<String>>| vram_parts(set, nvidia);
    let in_effect = parts(&now);
    let total = |p: &[(String, f32)]| p.iter().map(|x| x.1).sum::<f32>();
    let later_mb = total(&parts(&next)) - total(&in_effect);
    Some(larp_gpu::overlay::MenuVram {
        parts: in_effect,
        later_mb,
        later_what: waiting.join(", "),
        // (Measured where the menu is drawn.)
        ..Default::default()
    })
}

/// The costed features of a set of option texts (`None`: the option's default), with about how many megabytes each.
fn vram_parts(set: &std::collections::HashMap<&str, Option<String>>, nvidia: bool) -> Vec<(String, f32)> {
    let text = |key: &str| set.get(key).cloned().flatten().map(|t| t.trim().to_ascii_lowercase());
    let mut parts = Vec::new();
    // The output's targets: a line through 1920x1080 (0), 2560x1440 (512 MB) and 3840x2160 (1126 MB), on past it.
    if let Some((w, h)) = text("resolution").and_then(|t| t.split_once('x').and_then(|(w, h)| Some((w.trim().parse::<f32>().ok()?, h.trim().parse::<f32>().ok()?)))) {
        let px = w * h;
        let (p1080, p1440, p2160) = (2_073_600.0, 3_686_400.0, 8_294_400.0);
        let mb = if px <= p1440 { (px - p1080).max(0.0) * 512.0 / (p1440 - p1080) } else { 512.0 + (px - p1440) * 614.0 / (p2160 - p1440) };
        if mb >= 1.0 {
            parts.push((format!("Output {}x{}", w as u32, h as u32), mb));
        }
    }
    // The upscaler (default: DLSS where the card has it): DLSS's share by its mode, and Ray Reconstruction.
    let upscaler = text("upscaler").unwrap_or_else(|| if nvidia { "dlss".to_owned() } else { "fsr".to_owned() });
    if upscaler == "dlss" || upscaler == "dlss-rr" {
        let mode = text("upscaler_mode").unwrap_or_else(|| "performance".to_owned());
        let mb = match mode.as_str() {
            "native" => 460.0,
            "ultra quality" => 307.0,
            "quality" => 154.0,
            _ => 0.0,
        };
        if mb > 0.0 {
            parts.push((format!("DLSS {mode}"), mb));
        }
    }
    if upscaler == "dlss-rr" {
        parts.push(("Ray Reconstruction".to_owned(), 922.0));
    }
    // Frame generation by its count: 2x 460 MB, and 154 MB more for each frame more.
    if let Some(n) = text("frame_generation").and_then(|t| t.strip_suffix('x').and_then(|n| n.parse::<u32>().ok())).filter(|&n| n >= 2) {
        parts.push((format!("Frame gen {n}x"), 460.0 + 154.0 * (n - 2) as f32));
    }
    parts
}

#[cfg(test)]
mod release_tests {
    use super::*;

    #[test]
    fn keys_still_down_after_the_dialog_keep_the_menu_waiting() {
        let t0 = Instant::now();
        let until = t0 + DIALOG_RELEASE;
        // Enter still down: the wait starts over from now.
        let later = t0 + DIALOG_RELEASE * 2;
        assert_eq!(release_step(until, later, true), Some(later + DIALOG_RELEASE));
        // Nothing down but the time is not up (focus may not be back yet).
        assert_eq!(release_step(until, t0 + Duration::from_millis(10), false), Some(until));
        // Up for the whole time: over.
        assert_eq!(release_step(until, until, false), None);
    }
}
