//! The window, laid out as a desktop app shell: a left panel with
//! the app's mark and the pages as nav rows in sections (`NavItem`, `NavSection`), a status row in its foot; the
//! main surface beside it (rounded at its top-left as on Windows, a hairline ring), a 46-point toolbar with the
//! window's caption buttons, and the page: its title and line, then its options in rounded cards of rows. Each row
//! holds its control: a switch, a segmented choice, a stepped slider, a select that opens a menu
//! (`DropdownMenu`), or buttons (`Button`). The row's long help shows in a tooltip (`Tooltip`) when the pointer
//! rests on its name; what happened last shows in a toast.
//!
//! For the mouse: a click on a switch's row turns it, on a select opens its menu; a right click sets a row back to
//! its default (as does the undo button that shows on a changed row); the wheel or the scroll bar scrolls the page.
//! Motion: the nav light slides, hovers fade (about 150 ms), switches and segments slide, pages fade and rise in,
//! menus and toasts drop in; frames are asked for only while something moves.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering as AtomicOrdering};
use std::sync::mpsc::{Receiver, Sender, channel};

use eframe::egui::{
    self, Align, Color32, CornerRadius, CursorIcon, Id, Order, Painter, Rect, Response, Sense, Stroke, StrokeKind, Ui,
    ViewportCommand, pos2, vec2,
};

use crate::launcher::{Control, FOLDER_KEYS, Item, Launcher, PAGES, PRESETS, SLOT0, Style, Tone};

#[path = "check.rs"]
mod check;
use crate::theme::{
    self, ACCENT, ACCENT_INK, Anim, BORDER, ELEVATED, FG, FG_MUTED, FG_SECONDARY, FG_TERTIARY, FOG, Glyph, HOVER,
    MENU, R_CARD, R_MD, R_ROW, R_XL, SIDEBAR, SUCCESS, SURFACE, T_BASE, T_HEADING, T_LG, T_SM, T_XS, Tint, WARNING, col,
    ease_out, radius, white,
};

// ---- the layout: a compact window, the settings column with 20 points either side ---------------------------------

/// The settings column, and the space either side of it.
const CONTENT_W: f32 = 680.0;
const PAD_X: f32 = 32.0;
/// The left panel.
const SIDE_W: f32 = 248.0;
/// The window's size in points (the window is this at zoom 1; smaller screens zoom it down): the panel and the
/// column with its padding, nothing more.
pub const W: f32 = 970.0;
pub const H: f32 = 760.0;
/// The smallest the window may be made: 860 x 560. The column is
/// then 524 points, where every row's control still fits beside its (fading) name.
pub const MIN_W: f32 = 860.0;
pub const MIN_H: f32 = 560.0;
/// The window's resize borders (it has no frame of its own): an edge's grip and a corner's.
const GRIP: f32 = 6.0;
const GRIP_CORNER: f32 = 14.0;
/// The strip at the top (drag it to move the window) and the window's buttons in it.
const TOOLBAR: f32 = 40.0;
const CAPTION_W: f32 = 46.0;
/// A page in the left panel: its height, its pink icon and the gap from the icon to the name.
const NAV_ROW: f32 = 30.0;
const NAV_ICON: f32 = 16.0;
const NAV_GAP: f32 = 12.0;
/// A settings row and its inner padding.
const ROW_H: f32 = 60.0;
const ROW_PAD: f32 = 16.0;
/// A menu's row and its tallest list.
const MENU_ITEM: f32 = 28.0;
const MENU_MAX_H: f32 = 350.0;
const HEADER_H: f32 = 112.0;
const HERO_H: f32 = 116.0;
const GROUP_TITLE: f32 = 30.0;
const GROUP_GAP: f32 = 28.0;
/// The widest a segmented choice may be before it becomes a select.
const SEG_MAX: f32 = 340.0;
const TOAST_TIME: f64 = 6.0;
const TIP_DELAY: f64 = 0.6;
/// The frame-rate slider's locks: a drag within 3 of one sits on it; a dot marks each.
const FPS_LOCKS: [u32; 4] = [30, 60, 90, 120];
/// The effect line every option row shares, not worth a line of its own.
const LATER: &str = "Saved in options.ini at once: used at the next start.";

/// A row of a page: an option or button of the launcher's, or one of the PRESETS page's tools.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Line {
    Item(Item),
    ResetAll,
    OpenPresets,
}

/// Where a click can land; what was drawn where is kept each frame (for the pictures' run, which points at these).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Target {
    /// A page in the left panel.
    Rail(usize),
    /// A row's control (its switch, select, the selected segment, the slider's knob, its button).
    Row(Line),
    /// The control's next value (a segment, a slider's stop, a folder row's other mode).
    Next(Line),
    /// A row's name: resting there shows its help.
    Info(Line),
    /// A folder row's open button.
    Open(Line),
    /// An entry of the open menu.
    Entry(usize),
    Play(bool),
    ResetPage,
    Minimise,
    Maximise,
    Close,
    /// The toolbar's empty middle (a double click there maximises).
    Toolbar,
    /// The page's scrolling area.
    List,
}

/// What a click asks for, done after the frame is drawn.
#[derive(Clone, Copy)]
enum Act {
    Page(usize),
    Choose(Item, usize),
    Step(Item, i32),
    Reset(Item),
    Activate(Item),
    FolderMode(usize, bool),
    OpenFolder(usize),
    ResetPage(usize),
    ResetAll,
    OpenPresets,
    OpenList(Item, Rect),
    ClosePopup,
    Minimise,
    /// Maximised and back.
    Maximise,
    Close,
}

/// A place the keyboard can be on a page, top to bottom.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Stop {
    ResetPage,
    /// PLAY's start card: Series S (part 0) and Play (part 1).
    Hero,
    Row(Line),
}

/// Where the keyboard is: the left panel (on the page shown), or a page's stop and which of its controls.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Focus {
    Side,
    Page(Stop, usize),
}

/// A row's control.
enum Kind {
    Switch { on: bool },
    Segments { labels: Vec<String>, at: usize },
    Slider { labels: Vec<String>, at: usize },
    Dropdown,
    Action { verb: &'static str },
    Folder { i: usize, word: bool },
    /// A preset slot: Save into it, Load it.
    Slot { k: usize, filled: bool },
}

/// A row as drawn.
struct Shown {
    line: Line,
    label: String,
    value: String,
    warn: bool,
    kind: Kind,
    about: String,
    sub: String,
    sub_tone: Tone,
    can_default: bool,
    /// Changed since the game started from here.
    later: bool,
}

struct Group {
    title: &'static str,
    lines: Vec<Line>,
}

/// Each page's rows in sections (the order is the page's own).
const SPLITS: &[(&str, &[(&str, usize)])] = &[
    ("PLAY", &[("Start", 5), ("In the game", 4), ("Logs and checks", 5)]),
    ("GAME", &[("Program", 2), ("Options", 2)]),
    ("PICTURE", &[("Output", 7), ("World and HUD", 4), ("HDR", 5)]),
    ("UPSCALING", &[("Upscaler", 5), ("Frame generation", 6)]),
    ("RAY TRACING", &[("Ray tracing", 5), ("Textures and fixes", 3)]),
    ("EFFECTS", &[("Image", 4)]),
    ("FOLDERS", &[("Folders", 6)]),
    ("CONTROLLER", &[("DualSense", 6)]),
    ("KEYBOARD", &[("Mouse and keyboard", 4)]),
];

/// The left panel's sections: a title (none for the first) and its pages.
const NAV: [(Option<&str>, &[usize]); 3] = [(None, &[0, 1]), (Some("Settings"), &[2, 3, 4, 5, 6]), (Some("System"), &[7, 8, 9])];

struct Popup {
    item: Item,
    /// The entry the keyboard is on.
    hl: Option<usize>,
    anchor: Rect,
    opened: f64,
    scroll: f32,
    /// Where it was drawn last.
    rect: Rect,
}

struct Tip {
    id: Id,
    text: String,
    anchor: Rect,
    since: f64,
    delay: f64,
}

// ---- the pictures' run ----------------------------------------------------------------------------------------------

/// A pointer event of the pictures' run, at what a frame drew.
#[derive(Clone, Copy, Debug)]
pub enum Input {
    Gone,
    Move(Target),
    Press(Target, bool, bool),
    Wheel(Target, f32),
    /// A frame with nothing (to let a motion settle).
    Idle,
    /// A key pressed and let go (with Shift, with Ctrl).
    Key(egui::Key, bool, bool),
    /// The window made this size (points).
    Size(f32, f32),
}

pub struct ShotStep {
    pub page: Option<usize>,
    /// Pointer events to feed in, a frame's worth at a time, before the step settles.
    pub frames: Vec<Vec<Input>>,
    pub name: String,
}

enum Phase {
    Start,
    Delay(f64),
    Input,
    Settle(f64),
    Wait(f64),
}

/// The `--shot` run: each step's page, its pointer events, a moment to settle, then its picture.
pub struct Shots {
    pub steps: Vec<ShotStep>,
    pub dir: PathBuf,
    pub stem: String,
    at: usize,
    phase: Phase,
    tx: Sender<Arc<egui::ColorImage>>,
    rx: Receiver<Arc<egui::ColorImage>>,
    pub saved: Vec<PathBuf>,
    pub failed: Option<String>,
    /// On the screen: each picture's window state is printed (maximised, size).
    screen: bool,
}

fn moved(t: Target) -> Vec<Vec<Input>> {
    vec![vec![Input::Move(t)]]
}

fn click(t: Target) -> Vec<Vec<Input>> {
    vec![vec![Input::Move(t)], vec![Input::Press(t, false, true)], vec![Input::Press(t, false, false)], vec![]]
}

fn right_click(t: Target) -> Vec<Vec<Input>> {
    vec![vec![Input::Move(t)], vec![Input::Press(t, true, true)], vec![Input::Press(t, true, false)], vec![]]
}

fn wheel(t: Target, lines: f32) -> Vec<Vec<Input>> {
    vec![vec![Input::Move(t)], vec![Input::Wheel(t, lines)], vec![]]
}

/// Frames with nothing in them, for a scroll to settle before the next event is aimed.
fn idle(n: usize) -> Vec<Vec<Input>> {
    vec![vec![Input::Idle]; n]
}

/// Keys, a frame each (with a few frames after for the motion they start).
fn keys(list: &[egui::Key]) -> Vec<Vec<Input>> {
    let mut v: Vec<Vec<Input>> = list.iter().map(|k| vec![Input::Key(*k, false, false)]).collect();
    v.extend(idle(3));
    v
}

fn ctrl_key(k: egui::Key, shift: bool) -> Vec<Vec<Input>> {
    then(vec![vec![Input::Key(k, shift, true)]], idle(3))
}

/// The window resized, then frames for it to arrive.
fn size(w: f32, h: f32) -> Vec<Vec<Input>> {
    then(vec![vec![Input::Size(w, h)]], idle(20))
}

fn then(mut a: Vec<Vec<Input>>, b: Vec<Vec<Input>>) -> Vec<Vec<Input>> {
    a.extend(b);
    a
}

/// The row of `ini::EXTRAS` named `key`.
fn extra(key: &str) -> Item {
    Item::Extra(crate::ini::EXTRAS.iter().position(|e| e.key == key).expect("an EXTRAS key"))
}

impl Shots {
    /// Each page, a menu open, the pointer on Play and on a row's name, the page scrolled, a folder row, a click
    /// refused (its toast), Reset all asking; with `clicks`, a run of clicks that change the files (for a copy of the
    /// folder only).
    pub fn new(path: &std::path::Path, clicks: bool, screen: bool) -> Self {
        let dir = path.parent().map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        let stem = path.file_stem().map_or_else(|| "launcher".to_owned(), |s| s.to_string_lossy().into_owned());
        let pg = |name: &str| PAGES.iter().position(|p| p.name == name).unwrap_or(0);
        let row = |it: Item| Target::Row(Line::Item(it));
        let mut steps: Vec<ShotStep> = Vec::new();
        let mut add = |page: Option<usize>, frames: Vec<Vec<Input>>, name: &str| {
            let n = steps.len() + 1;
            steps.push(ShotStep { page, frames, name: format!("{n:02}-{name}") });
        };
        if screen {
            // On the screen (`--onscreen`): a moment to look at the backdrop, then a double click on the toolbar
            // (maximised), then the maximise button (back).
            add(Some(pg("PLAY")), idle(150), "screen-backdrop");
            add(None, then(then(click(Target::Toolbar), click(Target::Toolbar)), idle(30)), "screen-maximised");
            add(None, then(click(Target::Maximise), idle(30)), "screen-restored");
        } else if !clicks {
            for (i, p) in PAGES.iter().enumerate() {
                add(Some(i), vec![], &p.name.to_lowercase().replace(' ', "-"));
            }
            add(Some(pg("PICTURE")), click(row(Item::Resolution)), "picture-menu-open");
            add(Some(pg("PLAY")), moved(Target::Play(false)), "play-hover");
            add(Some(pg("PICTURE")), moved(Target::Info(Line::Item(extra("view_distance")))), "picture-about");
            add(Some(pg("PICTURE")), wheel(Target::List, -20.0), "picture-scrolled");
            add(Some(pg("FOLDERS")), moved(row(Item::Folder(1))), "folders-hover");
            add(Some(pg("PICTURE")), click(row(extra("hdr"))), "picture-click-toast");
            add(Some(pg("PRESETS")), then(then(wheel(Target::List, -20.0), idle(40)), click(Target::Row(Line::ResetAll))), "presets-reset-asks");
            // The keyboard: onto the page, down to Resolution (its ring); Enter opens its list, Down moves in it.
            use egui::Key as K;
            add(Some(pg("PICTURE")), keys(&[K::ArrowRight, K::ArrowRight, K::ArrowDown, K::ArrowDown]), "picture-keyboard-focus");
            add(None, keys(&[K::Enter, K::ArrowDown]), "picture-keyboard-menu");
            add(Some(pg("PLAY")), keys(&[K::Escape, K::ArrowRight, K::ArrowDown, K::ArrowDown]), "play-keyboard-hero");
            // The window at its smallest, asked smaller than that (it stays at its smallest), and wide.
            add(Some(pg("PICTURE")), size(MIN_W, MIN_H), "min-picture");
            add(Some(pg("PLAY")), vec![], "min-play");
            add(Some(pg("FOLDERS")), vec![], "min-folders");
            add(Some(pg("PRESETS")), vec![], "min-presets");
            add(Some(pg("PICTURE")), click(row(Item::Resolution)), "min-picture-menu");
            add(Some(pg("PICTURE")), size(600.0, 400.0), "below-min-picture");
            add(Some(pg("PICTURE")), size(1600.0, 900.0), "wide-picture");
            add(Some(pg("PLAY")), vec![], "wide-play");
            add(Some(pg("FOLDERS")), vec![], "wide-folders");
        } else {
            let line = |it: Item| Line::Item(it);
            add(Some(pg("PICTURE")), vec![], "click-before");
            add(None, click(row(Item::Resolution)), "click-resolution-menu");
            add(None, click(Target::Entry(1)), "click-resolution-second");
            add(None, right_click(row(Item::Resolution)), "right-click-resolution-default");
            add(None, click(Target::Next(line(extra("view_distance")))), "click-view-distance-next");
            add(None, click(Target::Next(line(extra("vsync")))), "click-vsync-next");
            add(None, click(row(Item::Monitor)), "click-display-menu");
            add(None, click(Target::Entry(0)), "click-display-first");
            add(None, click(Target::Rail(pg("PLAY"))), "click-rail-play");
            add(None, click(row(extra("play_set"))), "click-speed-ups-switch");
            add(None, click(row(Item::SkipIntro)), "click-skip-intro-switch");
            add(None, click(Target::Rail(pg("PRESETS"))), "click-rail-presets");
            add(None, then(idle(30), click(row(Item::SlotSave(0)))), "click-slot-1-save");
            add(None, then(then(wheel(Target::List, -20.0), idle(40)), click(Target::Row(Line::ResetAll))), "click-reset-all-once");
            add(None, click(Target::Row(Line::ResetAll)), "click-reset-all-twice");
            add(None, then(wheel(Target::List, 20.0), idle(40)), "scroll-presets-up");
            add(None, click(row(Item::Preset(0))), "click-load-ours");
            add(None, click(row(Item::Preset(SLOT0))), "click-load-slot-1");
            // The keyboard, changing the files: Frame rate one to the left, Resolution through its list and back to
            // its default, the pages by Ctrl+Tab and from the left panel, the zoom.
            use egui::Key as K;
            add(None, click(Target::Rail(pg("PICTURE"))), "key-start-picture");
            add(None, keys(&[K::ArrowRight, K::ArrowDown, K::ArrowLeft]), "key-frame-rate-left");
            add(None, keys(&[K::ArrowDown, K::Enter, K::ArrowDown, K::Enter]), "key-resolution-menu-choose");
            add(None, keys(&[K::Backspace]), "key-resolution-backspace-default");
            add(None, keys(&[K::ArrowDown, K::ArrowDown, K::ArrowDown, K::Space]), "key-vsync-space");
            add(None, ctrl_key(K::Tab, false), "key-ctrl-tab-upscaling");
            add(None, keys(&[K::Escape, K::ArrowDown]), "key-esc-side-down");
            add(None, ctrl_key(K::PageUp, false), "key-ctrl-pgup");
            add(None, ctrl_key(K::Plus, false), "key-zoom-in");
            add(None, ctrl_key(K::Num0, false), "key-zoom-reset");
            add(None, then(click(Target::Rail(pg("PLAY"))), keys(&[K::ArrowRight, K::ArrowDown, K::ArrowDown, K::Space])), "key-play-skip-intro-space");
        }
        let (tx, rx) = channel();
        Self { steps, dir, stem, at: 0, phase: Phase::Start, tx, rx, saved: Vec::new(), failed: None, screen }
    }
}

// ---- the app --------------------------------------------------------------------------------------------------------

pub struct App {
    pub l: Launcher,
    page: usize,
    page_changed: f64,
    opened: Option<f64>,
    anim: Anim,
    popup: Option<Popup>,
    /// A button that asks for a second click, and until when.
    confirm: Option<(&'static str, f64)>,
    focused: bool,
    /// Each page's scroll (wanted), in points.
    scroll: [f32; PAGES.len()],
    /// The frame rate typed in: its row, the text so far, focus given; Enter (true) or Escape (false) seen.
    typing: Option<(Item, String, bool)>,
    typing_done: Option<bool>,
    /// A value changed: when, and the way it went (its slide in).
    value_anim: HashMap<Line, (f64, f32)>,
    /// options.ini as it stood when the game was started from here (while it runs).
    snapshot: Option<HashMap<&'static str, String>>,
    tip: Option<Tip>,
    tip_want: Option<(Id, String, Rect, f64)>,
    /// The page's scroll moved this frame (a menu or tooltip over it closes).
    scrolled: bool,
    main_rect: Rect,
    icons: bool,
    hits: Vec<(Target, Rect)>,
    pub shots: Option<Shots>,
    inject: VecDeque<Vec<Input>>,
    pub exit_code: Arc<AtomicI32>,
    /// The left panel shows the window's backdrop (Mica) through it.
    pub backdrop: bool,
    /// The keyboard: where it is, whether its ring shows (and the ring's strength), the keys of this frame, a
    /// page to scroll to it; each stop's controls as last drawn (and whether Enter opens a list there).
    kb: Option<Focus>,
    kb_show: bool,
    kb_a: f32,
    keys: Vec<(egui::Key, bool, bool)>,
    kb_reveal: bool,
    parts: HashMap<Stop, (Vec<(Rect, f32)>, bool)>,
    /// The zoom: the screen's (fitting the window), the player's (Ctrl+Plus, Ctrl+Minus, Ctrl+0), and a size to
    /// give the window once a new zoom is in.
    zoom_base: f32,
    zoom_user: f32,
    resize_to: Option<(Option<egui::Vec2>, f32)>,
    /// `--feature-test`: the checks' folder.
    pub check: Option<PathBuf>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, mut l: Launcher, zoom: f32, shots: Option<Shots>, backdrop: bool, report: bool) -> Self {
        let faces = theme::load_fonts(&cc.egui_ctx);
        theme::style(&cc.egui_ctx);
        cc.egui_ctx.set_zoom_factor(zoom);
        // The keys are the launcher's own (see `keys`): egui's Ctrl+Plus zoom is not used.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        // Mica behind the window (the left panel is left clear over it), when Windows has it and it takes.
        let backdrop = backdrop && {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match cc.window_handle().map(|h| h.as_raw()) {
                Ok(RawWindowHandle::Win32(w)) => crate::sys::apply_backdrop(w.hwnd.get()),
                _ => false,
            }
        };
        if report {
            println!(
                "backdrop: {} (Windows build {}, transparency effects {})",
                if backdrop { "Mica on" } else { "off, solid left panel" },
                crate::sys::windows_build(),
                if crate::sys::transparency_effects_on() { "on" } else { "off" }
            );
        }
        let ctx = cc.egui_ctx.clone();
        l.waker = Some(Arc::new(move || ctx.request_repaint()));
        if !faces.regular {
            l.set_note("Segoe UI was not found: egui's own face stands in for it.", Tone::Dim);
        }
        let page = l.first_page();
        Self {
            l,
            page,
            page_changed: -10.0,
            opened: None,
            anim: Anim::default(),
            popup: None,
            confirm: None,
            focused: true,
            scroll: [0.0; PAGES.len()],
            typing: None,
            typing_done: None,
            value_anim: HashMap::new(),
            snapshot: None,
            tip: None,
            tip_want: None,
            scrolled: false,
            main_rect: Rect::NOTHING,
            icons: faces.icons,
            hits: Vec::new(),
            shots,
            inject: VecDeque::new(),
            exit_code: Arc::new(AtomicI32::new(0)),
            backdrop,
            kb: None,
            kb_show: false,
            kb_a: 0.0,
            keys: Vec::new(),
            kb_reveal: false,
            parts: HashMap::new(),
            zoom_base: zoom,
            zoom_user: 1.0,
            resize_to: None,
            check: None,
        }
    }

    fn set_page(&mut self, page: usize, now: f64) {
        if page != self.page {
            self.page = page;
            self.page_changed = now;
            self.popup = None;
            self.confirm = None;
            self.tip = None;
        }
    }

    /// A rectangle that takes the pointer, if any of it shows inside `clip`; it is kept for the pictures' run.
    fn hit(&mut self, ui: &Ui, target: Option<Target>, r: Rect, clip: Rect, id: Id, sense: Sense) -> Option<Response> {
        let r = r.intersect(clip);
        if r.width() < 1.0 || r.height() < 1.0 {
            return None;
        }
        if let Some(t) = target {
            self.hits.push((t, r));
        }
        Some(ui.interact(r, id, sense))
    }

    /// Asks for `text` to show as a tooltip by `anchor` after the pointer has rested `delay` seconds.
    fn want_tip(&mut self, id: Id, text: String, anchor: Rect, delay: f64) {
        if !text.is_empty() {
            self.tip_want = Some((id, text, anchor, delay));
        }
    }

    // ---- the frame --------------------------------------------------------------------------------------------

    fn frame(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let now = ctx.input(|i| i.time);
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if focused && !self.focused && !self.l.read_only {
            // options.ini may have been changed by hand meanwhile.
            self.l.reload();
        }
        self.focused = focused;
        if let Some((_, until)) = self.confirm {
            if now > until {
                self.confirm = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(until - now + 0.02));
            }
        }
        // While the game runs, what it was started with (for the Next start tags).
        if self.l.game_running && self.snapshot.is_none() {
            let keys = crate::ini::KEYS.iter().map(|k| k.0).chain(crate::ini::EXTRAS.iter().map(|e| e.key));
            self.snapshot = Some(keys.map(|k| (k, self.l.ini.get(k))).collect());
        } else if !self.l.game_running {
            self.snapshot = None;
        }
        self.hits.clear();
        self.tip_want = None;
        self.scrolled = false;
        self.parts.clear();
        self.pending_resize(&ctx);

        let full = ui.max_rect();
        // The left panel's ground: the window's Mica where Windows gives it (the panel is clear over
        // `backgroundMaterial: 'mica'` on Windows), else the panel's grey.
        if !self.backdrop {
            ui.painter().rect_filled(full, CornerRadius::ZERO, col(SIDEBAR, 1.0));
        }
        // The window fades in.
        let opened = *self.opened.get_or_insert(now);
        let e = ease_out(((now - opened) / 0.25) as f32);
        if e < 1.0 {
            ctx.request_repaint();
        }
        let mut p = ui.painter().clone();
        p.multiply_opacity(e);

        let mut acts = Vec::new();
        self.keys(&ctx, now, &mut acts);
        self.kb_a = self.anim.unit(&ctx, Id::unique("kb-ring"), self.kb_show && self.kb.is_some(), 22.0);
        self.sidebar(ui, &p, full, now, &mut acts);
        self.main_surface(ui, &p, full, now, &mut acts);
        self.grips(ui, full);
        self.popup_ui(&ctx, &mut acts, now);
        self.tooltip(&ctx, now);
        self.toast(&ctx, now);
        self.apply(acts, &ctx, now);
    }

    fn apply(&mut self, acts: Vec<Act>, ctx: &egui::Context, now: f64) {
        for a in acts {
            // The mouse moves the keyboard's place to what it used (its ring stays hidden till a key).
            if !self.kb_show {
                self.mouse_focus(a);
            }
            // A value changed slides in from the side it came from.
            let before = |l: &Launcher, item: Item| -> Option<usize> {
                let (key, list) = l.choices(item)?;
                let now = l.ini.get(key);
                list.iter().position(|c| c.0.eq_ignore_ascii_case(&now))
            };
            match a {
                Act::Page(p) => self.set_page(p, now),
                Act::Choose(item, at) => {
                    let was = before(&self.l, item);
                    self.l.choose(item, at);
                    self.popup = None;
                    if let Some(w) = was.filter(|w| *w != at) {
                        self.value_anim.insert(Line::Item(item), (now, if at > w { 1.0 } else { -1.0 }));
                    }
                }
                Act::Step(item, d) => {
                    self.l.step(item, d);
                    self.value_anim.insert(Line::Item(item), (now, d.signum() as f32));
                }
                Act::Reset(item) => {
                    let was = before(&self.l, item);
                    self.l.reset(item);
                    let after = before(&self.l, item);
                    if let (Some(w), Some(a)) = (was, after) {
                        if w != a {
                            self.value_anim.insert(Line::Item(item), (now, if a > w { 1.0 } else { -1.0 }));
                        }
                    }
                }
                Act::Activate(item) => self.l.activate(item),
                Act::FolderMode(i, f) => self.l.folder_mode(i, f),
                Act::OpenFolder(i) => self.l.open_folder(i),
                Act::ResetPage(p) => {
                    if self.ask("page", now) {
                        let n = self.l.reset_page(p);
                        if !self.l.read_only {
                            self.l.set_note(format!("{}: {n} options back to their defaults.", title_case(PAGES[p].name)), Tone::Now);
                        }
                    }
                }
                Act::ResetAll => {
                    if self.ask("all", now) {
                        self.l.reset_all();
                    }
                }
                Act::OpenPresets => self.l.open_presets(),
                Act::OpenList(item, anchor) => {
                    if self.popup.as_ref().is_some_and(|p| p.item == item) {
                        self.popup = None;
                    } else {
                        let (n, at) = match self.l.row(item).control {
                            Control::Choice { values, at, .. } => (values.len(), at),
                            _ => (0, 0),
                        };
                        let list_h = n as f32 * MENU_ITEM;
                        let vis_h = list_h.min(MENU_MAX_H - 34.0);
                        let scroll = (at as f32 * MENU_ITEM - (vis_h - MENU_ITEM) * 0.5).clamp(0.0, (list_h - vis_h).max(0.0));
                        self.anim.set(Id::unique("popup-scroll"), scroll);
                        let hl = self.kb_show.then_some(at);
                        self.popup = Some(Popup { item, hl, anchor, opened: now, scroll, rect: Rect::NOTHING });
                        self.tip = None;
                    }
                }
                Act::ClosePopup => self.popup = None,
                Act::Minimise => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
                Act::Maximise => {
                    let maxed = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
                    ctx.send_viewport_cmd(ViewportCommand::Maximized(!maxed));
                }
                Act::Close => ctx.send_viewport_cmd(ViewportCommand::Close),
            }
        }
    }

    // ---- the keyboard: the launcher's keys, on this layout ------------------------------------
    //
    // Up and Down move from row to row (in the left panel: from page to page), Left and Right change a row's value
    // (or move between a row's buttons; Left from a row's first button goes to the left panel, Right from the
    // panel into the page), Enter or Space turns a switch, steps a choice, opens a select's list or presses a
    // button; Tab and Shift+Tab go through every control; Esc closes a list, else goes back to the left panel;
    // Backspace or Delete sets a row back to its default (the mouse's right click); Ctrl+Tab and Ctrl+PageDown go to
    // the next page, Ctrl+Shift+Tab and Ctrl+PageUp to the one before; Ctrl+Plus, Ctrl+Minus and Ctrl+0 zoom.

    /// A page's keyboard stops, top to bottom.
    fn stops(&self, page: usize) -> Vec<Stop> {
        let mut v = Vec::new();
        if self.has_reset(page) {
            v.push(Stop::ResetPage);
        }
        if PAGES[page].name == "PLAY" {
            v.push(Stop::Hero);
        }
        for g in self.groups(page) {
            v.extend(g.lines.into_iter().map(Stop::Row));
        }
        v
    }

    fn has_reset(&self, page: usize) -> bool {
        PAGES[page].name != "PRESETS" && self.groups(page).iter().flat_map(|g| g.lines.iter()).any(|l| self.key_of(*l).is_some())
    }

    /// How many controls a stop has, left to right.
    fn part_count(stop: Stop) -> usize {
        match stop {
            Stop::Hero => 2,
            Stop::Row(Line::Item(Item::Folder(_))) => 3,
            Stop::Row(Line::Item(Item::Preset(i))) if i >= SLOT0 => 2,
            _ => 1,
        }
    }

    /// The control the keyboard lands on in a stop: Play on the start card, else the first.
    fn first_part(stop: Stop) -> usize {
        if stop == Stop::Hero { 1 } else { 0 }
    }

    fn enter_page(&mut self, last: bool) {
        let stops = self.stops(self.page);
        let s = if last { stops.last() } else { stops.first() };
        self.kb = Some(match s {
            Some(&s) => Focus::Page(s, if last { Self::part_count(s) - 1 } else { Self::first_part(s) }),
            None => Focus::Side,
        });
        self.kb_reveal = true;
    }

    fn go(&mut self, stop: Stop, part: usize) {
        self.kb = Some(Focus::Page(stop, part));
        self.kb_reveal = true;
    }

    fn keys(&mut self, ctx: &egui::Context, now: f64, acts: &mut Vec<Act>) {
        use egui::Key as K;
        for (k, shift, ctrl) in std::mem::take(&mut self.keys) {
            if ctrl {
                match k {
                    K::Tab | K::PageDown | K::PageUp => {
                        let d = if k == K::PageUp || (k == K::Tab && shift) { -1 } else { 1 };
                        let n = PAGES.len() as i32;
                        self.set_page((self.page as i32 + d).rem_euclid(n) as usize, now);
                        self.enter_page(false);
                        self.kb_show = true;
                    }
                    K::Plus | K::Equals => self.zoom(ctx, self.zoom_user + 0.1),
                    K::Minus => self.zoom(ctx, self.zoom_user - 0.1),
                    K::Num0 => self.zoom(ctx, 1.0),
                    _ => {}
                }
                continue;
            }
            self.kb_show = true;
            // An open list takes the keys.
            if let Some(pop) = &self.popup {
                let item = pop.item;
                let (n, at) = match self.l.row(item).control {
                    Control::Choice { values, at, .. } => (values.len(), at),
                    _ => (0, 0),
                };
                let mut hl = pop.hl.unwrap_or(at);
                match k {
                    K::ArrowUp => hl = hl.saturating_sub(1),
                    K::ArrowDown => hl = (hl + 1).min(n.saturating_sub(1)),
                    K::Home | K::PageUp => hl = 0,
                    K::End | K::PageDown => hl = n.saturating_sub(1),
                    K::Enter | K::Space => acts.push(Act::Choose(item, hl)),
                    K::Escape | K::Tab => acts.push(Act::ClosePopup),
                    _ => {}
                }
                if let Some(pop) = &mut self.popup {
                    pop.hl = Some(hl);
                    let vis_h = (n as f32 * MENU_ITEM).min(MENU_MAX_H - 26.0 - 8.0);
                    let top = hl as f32 * MENU_ITEM;
                    if top < pop.scroll {
                        pop.scroll = top;
                    } else if top + MENU_ITEM > pop.scroll + vis_h {
                        pop.scroll = top + MENU_ITEM - vis_h;
                    }
                }
                continue;
            }
            let stops = self.stops(self.page);
            let focus = match self.kb {
                Some(Focus::Page(s, p)) if stops.contains(&s) => Focus::Page(s, p),
                Some(Focus::Side) => Focus::Side,
                // The first key (or one after the page changed under it) puts the keyboard on the page's tab.
                _ => {
                    self.kb = Some(Focus::Side);
                    continue;
                }
            };
            match focus {
                Focus::Side => match k {
                    K::ArrowUp if self.page > 0 => self.set_page(self.page - 1, now),
                    K::ArrowDown if self.page + 1 < PAGES.len() => self.set_page(self.page + 1, now),
                    K::ArrowRight | K::Enter | K::Space => self.enter_page(false),
                    K::Tab => self.enter_page(shift),
                    _ => {}
                },
                Focus::Page(stop, part) => {
                    let si = stops.iter().position(|s| *s == stop).unwrap_or(0);
                    let n = Self::part_count(stop);
                    match k {
                        K::ArrowUp => {
                            if si > 0 {
                                self.go(stops[si - 1], Self::first_part(stops[si - 1]));
                            }
                        }
                        K::ArrowDown => {
                            if si + 1 < stops.len() {
                                self.go(stops[si + 1], Self::first_part(stops[si + 1]));
                            }
                        }
                        K::Tab if !shift => {
                            if part + 1 < n {
                                self.go(stop, part + 1);
                            } else if si + 1 < stops.len() {
                                self.go(stops[si + 1], 0);
                            } else {
                                self.kb = Some(Focus::Side);
                            }
                        }
                        K::Tab => {
                            if part > 0 {
                                self.go(stop, part - 1);
                            } else if si > 0 {
                                self.go(stops[si - 1], Self::part_count(stops[si - 1]) - 1);
                            } else {
                                self.kb = Some(Focus::Side);
                            }
                        }
                        K::ArrowLeft | K::ArrowRight => {
                            let right = k == K::ArrowRight;
                            if n > 1 {
                                if right {
                                    if part + 1 < n {
                                        self.go(stop, part + 1);
                                    }
                                } else if part > 0 {
                                    self.go(stop, part - 1);
                                } else {
                                    self.kb = Some(Focus::Side);
                                }
                            } else {
                                match self.key_step(stop, right) {
                                    Some(a) => acts.extend(a),
                                    None if !right => self.kb = Some(Focus::Side),
                                    None => {}
                                }
                            }
                        }
                        K::Enter | K::Space => acts.extend(self.key_press(stop, part)),
                        K::Backspace | K::Delete => {
                            if let Stop::Row(line @ Line::Item(it)) = stop {
                                if self.shown(line).can_default {
                                    acts.push(Act::Reset(it));
                                }
                            }
                        }
                        K::Escape => self.kb = Some(Focus::Side),
                        _ => {}
                    }
                }
            }
        }
    }

    /// Left or Right on a row with a value: its next value that way (none at the end); None for a row without one.
    fn key_step(&self, stop: Stop, right: bool) -> Option<Option<Act>> {
        let Stop::Row(Line::Item(it)) = stop else { return None };
        match self.l.row(it).control {
            Control::Toggle(on) => Some((on != right).then_some(Act::Step(it, 1))),
            Control::Choice { values, at, style, .. } => {
                let want = match style {
                    Style::Switch { on } => {
                        if right { on } else if on == 0 { 1 } else { 0 }
                    }
                    _ => {
                        if right { (at + 1).min(values.len().saturating_sub(1)) } else { at.saturating_sub(1) }
                    }
                };
                Some((want != at && want < values.len()).then_some(Act::Choose(it, want)))
            }
            _ => None,
        }
    }

    /// Enter or Space on a stop's control: what its click does.
    fn key_press(&self, stop: Stop, part: usize) -> Option<Act> {
        match stop {
            Stop::ResetPage => Some(Act::ResetPage(self.page)),
            Stop::Hero => {
                let usable = self.l.ready().is_ok() && !self.l.game_running;
                if part == 0 {
                    Some(Act::Page(PAGES.iter().position(|pg| pg.name == "PRESETS").unwrap_or(0)))
                } else {
                    usable.then_some(Act::Activate(self.l.play_item()))
                }
            }
            Stop::Row(Line::ResetAll) => Some(Act::ResetAll),
            Stop::Row(Line::OpenPresets) => Some(Act::OpenPresets),
            Stop::Row(Line::Item(it)) => match self.l.row(it).control {
                Control::Toggle(_) => Some(Act::Step(it, 1)),
                Control::Choice { style, .. } => {
                    let drawn = self.parts.get(&stop);
                    if drawn.map_or(matches!(style, Style::Dropdown), |d| d.1) {
                        let anchor = drawn.and_then(|d| d.0.first()).map_or(Rect::NOTHING, |d| d.0);
                        Some(Act::OpenList(it, anchor))
                    } else {
                        Some(Act::Step(it, 1))
                    }
                }
                Control::Folder { i, word, .. } => Some(match part {
                    0 => Act::FolderMode(i, word),
                    1 => Act::Activate(Item::Folder(i)),
                    _ => Act::OpenFolder(i),
                }),
                Control::Action(_) => match it {
                    Item::Preset(i) if i >= SLOT0 => {
                        if part == 0 {
                            Some(Act::Activate(Item::SlotSave(i - SLOT0)))
                        } else {
                            self.l.preset_file(i).is_file().then_some(Act::Activate(it))
                        }
                    }
                    _ => Some(Act::Activate(it)),
                },
            },
        }
    }

    /// The keyboard's place follows the mouse's last use.
    fn mouse_focus(&mut self, a: Act) {
        let row = |it: Item, part: usize| Some(Focus::Page(Stop::Row(Line::Item(it)), part));
        let f = match a {
            Act::Page(_) => Some(Focus::Side),
            Act::Activate(Item::PlayX) => Some(Focus::Page(Stop::Hero, 1)),
            Act::Activate(Item::PlayS) => Some(Focus::Page(Stop::Hero, 0)),
            Act::Activate(Item::SlotSave(k)) => row(Item::Preset(SLOT0 + k), 0),
            Act::Activate(it @ Item::Preset(i)) if i >= SLOT0 => row(it, 1),
            Act::FolderMode(i, _) => row(Item::Folder(i), 0),
            Act::Activate(Item::Folder(i)) => row(Item::Folder(i), 1),
            Act::OpenFolder(i) => row(Item::Folder(i), 2),
            Act::Choose(it, _) | Act::Step(it, _) | Act::Reset(it) | Act::Activate(it) | Act::OpenList(it, _) => row(it, 0),
            Act::ResetPage(_) => Some(Focus::Page(Stop::ResetPage, 0)),
            Act::ResetAll => Some(Focus::Page(Stop::Row(Line::ResetAll), 0)),
            Act::OpenPresets => Some(Focus::Page(Stop::Row(Line::OpenPresets), 0)),
            _ => None,
        };
        if f.is_some() {
            self.kb = f;
        }
    }

    /// A stop's controls as drawn: kept for the keyboard, and its ring on the one the keyboard is on.
    fn mark(&mut self, p: &Painter, stop: Stop, parts: Vec<(Rect, f32)>, list: bool) {
        if let Some(Focus::Page(s, k)) = self.kb {
            if s == stop {
                if let Some((r, rr)) = parts.get(k) {
                    theme::focus_ring(p, *r, *rr, self.kb_a);
                }
            }
        }
        self.parts.insert(stop, (parts, list));
    }

    /// The player's zoom (60% to 200%, and no more than lets the smallest window fit the screen); the window grows
    /// or shrinks with it.
    fn zoom(&mut self, ctx: &egui::Context, z: f32) {
        let mut top = 2.0f32;
        if let Some((w, h)) = crate::sys::work_area() {
            let s = crate::sys::system_scale();
            top = top.min((w as f32 / s * 0.96 / (MIN_W * self.zoom_base)).min(h as f32 / s * 0.96 / (MIN_H * self.zoom_base)));
        }
        let z = ((z * 10.0).round() / 10.0).clamp(0.6, top.max(0.6));
        if (z - self.zoom_user).abs() < 0.01 {
            return;
        }
        let size = ctx.input(|i| i.viewport().inner_rect.map(|r| r.size()));
        self.zoom_user = z;
        ctx.set_zoom_factor(self.zoom_base * z);
        self.resize_to = Some((size, self.zoom_base * z));
        self.l.set_note(format!("Zoom {:.0}% (Ctrl+Plus, Ctrl+Minus, Ctrl+0)", z * 100.0), Tone::Dim);
    }

    /// Once a new zoom is in: the window's least size again, and its size kept as a share of the screen.
    fn pending_resize(&mut self, ctx: &egui::Context) {
        let Some((size, want)) = self.resize_to else { return };
        if (ctx.zoom_factor() - want).abs() > 1e-4 {
            return;
        }
        self.resize_to = None;
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(vec2(MIN_W, MIN_H)));
        let maxed = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        if let (Some(mut s), false) = (size, maxed) {
            // The old size in points is the same share of the screen at the new zoom.
            if let Some((w, h)) = crate::sys::work_area() {
                let sc = crate::sys::system_scale();
                s.x = s.x.min(w as f32 / sc * 0.96 / want);
                s.y = s.y.min(h as f32 / sc * 0.96 / want);
            }
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(s.max(vec2(MIN_W, MIN_H))));
        }
    }

    /// The window's edges and corners: drag them to resize it (the window has no frame of its own), with the
    /// resize pointers; not while it is maximised.
    fn grips(&mut self, ui: &Ui, full: Rect) {
        let ctx = ui.ctx().clone();
        if ctx.input(|i| i.viewport().maximized.unwrap_or(false) || i.viewport().fullscreen.unwrap_or(false)) {
            return;
        }
        use egui::ResizeDirection as D;
        let (l, t, r, b) = (full.left(), full.top(), full.right(), full.bottom());
        let (e, c) = (GRIP, GRIP_CORNER);
        let zones = [
            (D::NorthWest, Rect::from_min_max(pos2(l, t), pos2(l + c, t + e)), CursorIcon::ResizeNwSe),
            (D::NorthWest, Rect::from_min_max(pos2(l, t), pos2(l + e, t + c)), CursorIcon::ResizeNwSe),
            (D::NorthEast, Rect::from_min_max(pos2(r - c, t), pos2(r, t + e)), CursorIcon::ResizeNeSw),
            (D::NorthEast, Rect::from_min_max(pos2(r - e, t), pos2(r, t + c)), CursorIcon::ResizeNeSw),
            (D::SouthWest, Rect::from_min_max(pos2(l, b - e), pos2(l + c, b)), CursorIcon::ResizeNeSw),
            (D::SouthWest, Rect::from_min_max(pos2(l, b - c), pos2(l + e, b)), CursorIcon::ResizeNeSw),
            (D::SouthEast, Rect::from_min_max(pos2(r - c, b - e), pos2(r, b)), CursorIcon::ResizeNwSe),
            (D::SouthEast, Rect::from_min_max(pos2(r - e, b - c), pos2(r, b)), CursorIcon::ResizeNwSe),
            (D::North, Rect::from_min_max(pos2(l + c, t), pos2(r - c, t + e)), CursorIcon::ResizeVertical),
            (D::South, Rect::from_min_max(pos2(l + c, b - e), pos2(r - c, b)), CursorIcon::ResizeVertical),
            (D::West, Rect::from_min_max(pos2(l, t + c), pos2(l + e, b - c)), CursorIcon::ResizeHorizontal),
            (D::East, Rect::from_min_max(pos2(r - e, t + c), pos2(r, b - c)), CursorIcon::ResizeHorizontal),
        ];
        for (k, (dir, rect, cursor)) in zones.into_iter().enumerate() {
            let resp = ui.interact(rect, Id::unique(("grip", k)), Sense::drag());
            if resp.contains_pointer() || resp.dragged() {
                ctx.set_cursor_icon(cursor);
            }
            if resp.drag_started() {
                ctx.send_viewport_cmd(ViewportCommand::BeginResize(dir));
            }
        }
    }

    /// A button that asks twice: true on the second click within three seconds.
    fn ask(&mut self, what: &'static str, now: f64) -> bool {
        if self.confirm.is_some_and(|c| c.0 == what && now <= c.1) {
            self.confirm = None;
            true
        } else {
            self.confirm = Some((what, now + 3.0));
            false
        }
    }

    // ---- the left panel: the mark and the pages -------------------------------------------------------------------

    fn sidebar(&mut self, ui: &mut Ui, p: &Painter, full: Rect, _now: f64, acts: &mut Vec<Act>) {
        let ctx = ui.ctx().clone();
        let x0 = full.left();
        let top = full.top();
        let side = Rect::from_min_max(full.min, pos2(x0 + SIDE_W, full.bottom()));

        // The head: the app's mark and name; drag it (or any empty part of the panel) to move the window.
        let drag = ui.interact(side, Id::unique("side-drag"), Sense::click_and_drag());
        if drag.drag_started() {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        // A double click on the title row (the mark's) maximises, as on a title bar.
        if drag.double_clicked() && drag.interact_pointer_pos().is_some_and(|q| q.y < top + TOOLBAR) {
            acts.push(Act::Maximise);
        }
        let mid = top + TOOLBAR * 0.5;
        theme::app_mark(p, Rect::from_center_size(pos2(x0 + 16.0 + 11.0, mid), vec2(22.0, 22.0)));
        theme::text(p, x0 + 16.0 + 22.0 + 10.0, mid, Align::Min, "Bandaid", T_LG, true, white(FG));

        // The pages, in three runs (playing, the game's settings, the machine's) parted by a short gap and hairline.
        // Room under the name before the first page.
        let mut y = top + TOOLBAR + 2.0 + 14.0;
        let mut item_y = [0.0f32; PAGES.len()];
        let rx0 = x0 + 8.0;
        let rx1 = x0 + SIDE_W - 8.0;
        for (si, (_, pages)) in NAV.iter().enumerate() {
            if si > 0 {
                p.rect_filled(Rect::from_min_max(pos2(rx0 + 8.0, y + 7.0), pos2(rx1 - 8.0, y + 8.0)), CornerRadius::ZERO, white(0.06));
                y += 16.0;
            }
            for &i in pages.iter() {
                item_y[i] = y;
                // A 2-point gap between tabs, so a highlight never touches its neighbour.
                y += NAV_ROW + 2.0;
            }
        }
        // The light under the page shown slides to it.
        let ly = self.anim.follow(&ctx, Id::unique("nav-light"), item_y[self.page], 22.0, 0.3);
        p.rect_filled(Rect::from_min_max(pos2(rx0, ly), pos2(rx1, ly + NAV_ROW)), radius(R_ROW), white(HOVER));
        for i in 0..PAGES.len() {
            let r = Rect::from_min_max(pos2(rx0, item_y[i]), pos2(rx1, item_y[i] + NAV_ROW));
            let Some(resp) = self.hit(ui, Some(Target::Rail(i)), r, side, Id::unique(("nav", i)), Sense::click()) else { continue };
            let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
            let active = i == self.page;
            let hot = self.anim.unit(&ctx, Id::unique(("nav-h", i)), resp.hovered() && !active, 22.0);
            if hot > 0.0 {
                p.rect_filled(r, radius(R_ROW), white(HOVER * hot));
            }
            // The label grey, brighter under the pointer, white when shown; the icon the same grey, turning the
            // in-game pink as its tab is chosen (as fast as the light slides to it).
            let sel = self.anim.unit(&ctx, Id::unique(("nav-sel", i)), active, 22.0);
            let grey = FG_MUTED + (FG - FG_MUTED) * hot.max(sel);
            let ink = white(grey);
            let c = r.center().y;
            let icon_ink = lerp_color(white(grey), col(ACCENT, 1.0), sel);
            theme::glyph(p, Glyph::Page(PAGES[i].icon), pos2(r.left() + 8.0 + NAV_ICON * 0.5, c), NAV_ICON, icon_ink, self.icons);
            theme::text(p, r.left() + 8.0 + NAV_ICON + NAV_GAP, c, Align::Min, &title_case(PAGES[i].name), T_BASE, active, ink);
            if active && self.kb == Some(Focus::Side) {
                theme::focus_ring(p, r, R_ROW, self.kb_a);
            }
            if resp.clicked() {
                acts.push(Act::Page(i));
            }
        }

        // The foot: which build this folder holds (version.json's name and date, else larp.exe's date).
        let (name, date) = self.l.release_name();
        let foot = full.bottom() - 16.0;
        let name_y = if date.is_empty() { foot - 6.0 } else { foot - 22.0 };
        if name_y - 18.0 > y {
            p.rect_filled(Rect::from_min_max(pos2(rx0 + 8.0, name_y - 18.0), pos2(rx1 - 8.0, name_y - 17.0)), CornerRadius::ZERO, white(0.06));
            theme::text(p, x0 + 16.0, name_y, Align::Min, &name, T_SM, true, white(FG));
            if !date.is_empty() {
                theme::text(p, x0 + 16.0, foot - 4.0, Align::Min, &date, T_XS, false, white(FG_TERTIARY));
            }
        }
    }

    /// Something worth knowing before playing: a problem in options.ini, the game running, why Play cannot start.
    /// Nothing when all is ready.
    fn status(&self) -> Option<(String, Tone)> {
        if let Some(p) = self.l.ini.problems().into_iter().next() {
            return Some((p, Tone::Fixed));
        }
        if self.l.game_running {
            return Some(("Game running: changes are for its next start".into(), Tone::Later));
        }
        if let Err(e) = self.l.ready() {
            return Some((crate::launcher::capital(&e), Tone::Fixed));
        }
        None
    }

    // ---- the main surface: its toolbar and the page --------------------------------------------------------------

    fn main_surface(&mut self, ui: &mut Ui, p: &Painter, full: Rect, now: f64, acts: &mut Vec<Act>) {
        let ctx = ui.ctx().clone();
        let m = Rect::from_min_max(pos2(full.left() + SIDE_W, full.top()), full.max);
        self.main_rect = m;
        // The surface, its top-left rounded, with a hairline ring (no shadow onto the left panel).
        let corner = CornerRadius { nw: R_ROW as u8, ne: 0, sw: 0, se: 0 };
        p.rect_filled(m, corner, col(SURFACE, 1.0));
        p.rect_stroke(Rect::from_min_max(m.min, m.max + vec2(4.0, 4.0)), corner, Stroke::new(1.0, white(0.075)), StrokeKind::Inside);

        // The toolbar: drag it to move the window; the page's name shows once its title has scrolled away.
        let bar = Rect::from_min_max(m.min, pos2(m.right(), m.top() + TOOLBAR));
        let drag = ui.interact(bar, Id::unique("main-drag"), Sense::click_and_drag());
        if drag.drag_started() {
            ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
        // A double click maximises (and back), as on Windows' title bars.
        if drag.double_clicked() {
            acts.push(Act::Maximise);
        }
        self.hits.push((Target::Toolbar, Rect::from_min_max(pos2(bar.left() + 40.0, bar.top() + 6.0), pos2(bar.left() + 80.0, bar.bottom() - 6.0))));
        let view = Rect::from_min_max(pos2(m.left(), bar.bottom()), m.max);
        self.page_view(ui, p, view, now, acts);
        // The toolbar's separator, always shown.
        p.rect_filled(Rect::from_min_max(pos2(m.left() + 1.0, bar.bottom() - 1.0), pos2(m.right(), bar.bottom())), CornerRadius::ZERO, white(0.07));

        let sc = self.anim.follow(&ctx, Id::unique(("scroll", self.page)), self.scroll[self.page], 18.0, 0.3);
        let ta = ((sc - 40.0) / 30.0).clamp(0.0, 1.0);
        // Play, always at hand at the right, 12 points before the window buttons' divider: a secondary button (as Load).
        let play_left = {
            let usable = self.l.ready().is_ok() && !self.l.game_running;
            let item = self.l.play_item();
            let bh = 28.0;
            let w = 14.0 + 10.0 + 8.0 + theme::measure(p, "Play", T_SM, true) + 16.0;
            let x1 = m.right() - 3.0 * CAPTION_W - 6.0 - 12.0;
            let r = Rect::from_min_size(pos2(x1 - w, bar.center().y - bh * 0.5), vec2(w, bh));
            let id = Id::unique("bar-play");
            if let Some(resp) = self.hit(ui, None, r, bar, id, Sense::click()) {
                let resp = if usable { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp.on_hover_cursor(CursorIcon::NotAllowed) };
                let hot = self.anim.unit(&ctx, id.with("h"), resp.hovered() && usable, 22.0);
                let down = resp.is_pointer_button_down_on() && usable;
                let ink = theme::button_face(p, r, R_ROW, Tint::Secondary, hot, down, usable);
                theme::play_mark(p, pos2(r.left() + 14.0 + 5.0, r.center().y), 10.0, if usable { col(ACCENT, 1.0) } else { ink });
                theme::text(p, r.left() + 14.0 + 10.0 + 8.0, r.center().y, Align::Min, "Play", T_SM, false, ink);
                if resp.hovered() {
                    let row = self.l.row(item);
                    let text = if usable { row.about } else { format!("{}\n\n{}", row.about, row.effect) };
                    self.want_tip(id.with("tip"), text, r, TIP_DELAY);
                }
                if resp.clicked() && usable {
                    acts.push(Act::Activate(item));
                }
            }
            r.left()
        };
        if ta > 0.0 {
            theme::text(p, m.left() + 20.0, bar.center().y, Align::Min, &title_case(PAGES[self.page].name), T_BASE, false, white(FG * ta));
        }

        // The window's buttons.
        let mut right = m.right();
        let maxed = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
        let size_glyph = if maxed { Glyph::Restore } else { Glyph::Maximise };
        for (target, glyph, act) in [(Target::Close, Glyph::Close, Act::Close), (Target::Maximise, size_glyph, Act::Maximise), (Target::Minimise, Glyph::Minimise, Act::Minimise)] {
            let r = Rect::from_min_max(pos2(right - CAPTION_W, bar.top()), pos2(right, bar.bottom() - 1.0));
            let id = Id::unique(("caption", format!("{target:?}")));
            if let Some(resp) = self.hit(ui, Some(target), r, bar, id, Sense::click()) {
                let hot = self.anim.unit(&ctx, id.with("h"), resp.hovered(), 26.0);
                let down = resp.is_pointer_button_down_on();
                if hot > 0.0 {
                    let fill = if target == Target::Close {
                        Color32::from_rgba_unmultiplied(196, 43, 28, (255.0 * hot * if down { 0.85 } else { 1.0 }) as u8)
                    } else {
                        white((0.06 + if down { 0.04 } else { 0.0 }) * hot)
                    };
                    p.rect_filled(r, CornerRadius::ZERO, fill);
                }
                theme::glyph(p, glyph, r.center(), 10.0, white(FG_SECONDARY + (FG - FG_SECONDARY) * hot), self.icons);
                if resp.clicked() {
                    acts.push(act);
                }
                if resp.hovered() {
                    let tip = match target {
                        Target::Close => "Close",
                        Target::Maximise if maxed => "Restore down",
                        Target::Maximise => "Maximise",
                        _ => "Minimise",
                    };
                    self.want_tip(id.with("tip"), tip.into(), r, 0.6);
                }
            }
            right -= CAPTION_W;
        }
        p.rect_filled(Rect::from_center_size(pos2(right - 6.0, bar.center().y), vec2(1.0, 16.0)), CornerRadius::ZERO, white(BORDER));
        let right = right.min(play_left) - 12.0;


        // What stands in the way of playing, as a small pill beside the window's buttons (its whole text on hover;
        // a click shows PLAY).
        if let Some((text, tone)) = self.status() {
            let ink = match tone {
                Tone::Later => col(SUCCESS, 1.0),
                _ => col(WARNING, 1.0),
            };
            let room = (right - 8.0 - (m.left() + PAD_X + 120.0)).clamp(60.0, 280.0);
            let short = theme::fit(p, &text, theme::T_XS, false, room - 36.0);
            let w = theme::measure(p, &short, theme::T_XS, false) + 36.0;
            let r = Rect::from_min_max(pos2(right - 12.0 - w, bar.center().y - 12.0), pos2(right - 12.0, bar.center().y + 12.0));
            if let Some(resp) = self.hit(ui, None, r, bar, Id::unique("status-pill"), Sense::click()) {
                let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                let hot = self.anim.unit(&ctx, Id::unique("status-h"), resp.hovered(), 22.0);
                let base = match tone {
                    Tone::Later => SUCCESS,
                    _ => WARNING,
                };
                p.rect_filled(r, radius(12.0), col(base, 0.10 + 0.06 * hot));
                if resp.clicked() {
                    acts.push(Act::Page(0));
                }
                if resp.hovered() {
                    self.want_tip(Id::unique("status-tip"), text.clone(), r, 0.3);
                }
            }
            if matches!(tone, Tone::Later) {
                ctx.request_repaint_after(std::time::Duration::from_millis(33));
                let pulse = 0.6 + 0.4 * ((now * 3.0).sin() as f32 * 0.5 + 0.5);
                p.circle_filled(pos2(r.left() + 13.0, r.center().y), 3.5, col(SUCCESS, pulse));
            } else {
                theme::glyph(p, Glyph::Warning, pos2(r.left() + 14.0, r.center().y), 12.0, ink, self.icons);
            }
            theme::text(p, r.left() + 26.0, r.center().y, Align::Min, &short, theme::T_XS, false, ink);
        }
    }

    // ---- the page -----------------------------------------------------------------------------------------------

    fn groups(&self, page: usize) -> Vec<Group> {
        let name = PAGES[page].name;
        if name == "PRESETS" {
            return vec![
                Group { title: "Presets", lines: (0..SLOT0).map(|i| Line::Item(Item::Preset(i))).collect() },
                Group { title: "Your slots", lines: (SLOT0..PRESETS.len()).map(|i| Line::Item(Item::Preset(i))).collect() },
                Group { title: "Manage", lines: vec![Line::ResetAll, Line::OpenPresets] },
            ];
        }
        let lines: Vec<Line> = PAGES[page].items.iter().copied().filter(|i| !matches!(i, Item::PlayX | Item::PlayS)).map(Line::Item).collect();
        let split: &[(&str, usize)] = SPLITS.iter().find(|s| s.0 == name).map_or(&[], |s| s.1);
        let mut out = Vec::new();
        let mut at = 0;
        for (title, n) in split {
            let end = (at + n).min(lines.len());
            if end > at {
                out.push(Group { title, lines: lines[at..end].to_vec() });
            }
            at = end;
        }
        if at < lines.len() {
            match out.last_mut() {
                Some(last) => last.lines.extend_from_slice(&lines[at..]),
                None => out.push(Group { title: "Options", lines: lines[at..].to_vec() }),
            }
        }
        out
    }

    fn key_of(&self, line: Line) -> Option<&'static str> {
        match line {
            Line::Item(Item::Folder(i)) => Some(FOLDER_KEYS[i]),
            Line::Item(it) => self.l.choices(it).map(|c| c.0),
            _ => None,
        }
    }

    fn shown(&self, line: Line) -> Shown {
        let plain = |label: &str, verb: &'static str, about: &str, sub: &str| Shown {
            line,
            label: label.to_owned(),
            value: String::new(),
            warn: false,
            kind: Kind::Action { verb },
            about: about.to_owned(),
            sub: sub.to_owned(),
            sub_tone: Tone::Dim,
            can_default: false,
            later: false,
        };
        let item = match line {
            Line::ResetAll => {
                return plain(
                    "Every option to its default",
                    "Reset all",
                    "Sets every option in options.ini back to launch.ps1's default; the folders stay. Asks for a second click.",
                    "The folders stay as they are. Asks for a second click.",
                );
            }
            Line::OpenPresets => {
                return plain(
                    "Presets folder",
                    "Open",
                    "The presets folder beside the launcher: each preset is a .ini in the launcher preset form (launcher.<key> = value, and the game's settings).",
                    "Each preset is a .ini file; opens it in Explorer.",
                );
            }
            Line::Item(it) => it,
        };
        let r = self.l.row(item);
        let later = self.snapshot.as_ref().is_some_and(|s| {
            self.key_of(line).is_some_and(|k| s.get(k).is_some_and(|v| !v.eq_ignore_ascii_case(&self.l.ini.get(k))))
        });
        let mut about = r.about.clone();
        let mut value = r.value.clone();
        let mut warn = r.fixed;
        // The line under the name: what it does now when that matters (a problem, a state), else the help's first
        // sentence.
        let (mut sub, mut sub_tone) = if matches!(r.tone, Tone::Fixed | Tone::Now) || r.fixed {
            (r.effect.clone(), if r.fixed { Tone::Fixed } else { r.tone })
        } else {
            (first_sentence(&r.about), Tone::Dim)
        };
        let (kind, can_default) = match &r.control {
            Control::Choice { values, at, default_at, style, .. } => {
                let can = default_at.is_some() && !r.is_default;
                let labels = || values.iter().map(|v| v.1.clone()).collect::<Vec<_>>();
                let kind = match style {
                    Style::Switch { on } => Kind::Switch { on: *at == *on },
                    Style::Segments => Kind::Segments { labels: labels(), at: *at },
                    Style::Slider => Kind::Slider { labels: labels(), at: *at },
                    Style::Dropdown => Kind::Dropdown,
                };
                (kind, can)
            }
            Control::Toggle(on) => (Kind::Switch { on: *on }, !*on),
            Control::Folder { i, word, .. } => {
                if !r.fixed {
                    sub = if *word { first_sentence(&r.about) } else { r.value.clone() };
                    sub_tone = Tone::Dim;
                }
                (Kind::Folder { i: *i, word: *word }, !*word)
            }
            Control::Action(verb) => {
                sub = r.effect.clone();
                sub_tone = if r.fixed { Tone::Fixed } else { r.tone };
                let kind = match item {
                    Item::Preset(i) if i >= SLOT0 => {
                        let saved = std::fs::metadata(self.l.preset_file(i)).ok().and_then(|m| m.modified().ok());
                        sub = match saved {
                            Some(t) => format!("Saved {}", ago(t)),
                            None => "Empty: Save keeps options.ini and the game's settings here.".into(),
                        };
                        sub_tone = Tone::Dim;
                        warn = false;
                        value = String::new();
                        Kind::Slot { k: i - SLOT0, filled: saved.is_some() }
                    }
                    Item::Preset(i) => {
                        if self.l.preset_file(i).is_file() {
                            let blurb = clean_blurb(self.l.preset_blurb(i), PRESETS[i]);
                            about = format!("{}. {about}", blurb.trim_end_matches('.'));
                            sub = blurb;
                            sub_tone = Tone::Dim;
                            value = String::new();
                        } else {
                            sub = "Missing from the presets folder.".into();
                            value = String::new();
                        }
                        Kind::Action { verb }
                    }
                    Item::SlotSave(_) => {
                        value = String::new();
                        Kind::Action { verb }
                    }
                    Item::Logs | Item::EnvIni | Item::Log => Kind::Action { verb },
                    _ => {
                        // A button's own word is enough.
                        if value == *verb {
                            value = String::new();
                        }
                        Kind::Action { verb }
                    }
                };
                (kind, false)
            }
        };
        if matches!(item, Item::Logs | Item::EnvIni | Item::Log) {
            // Their value is the file's name: the line under says it.
            sub = format!("{}: {}", value, sub.trim_end_matches('.').to_lowercase());
            value = String::new();
        }
        Shown { line, label: r.label.clone(), value, warn, kind, about, sub, sub_tone, can_default, later }
    }

    /// The page: its head, PLAY's start card, its sections of rows; the scroll bar.
    fn page_view(&mut self, ui: &mut Ui, base: &Painter, view: Rect, now: f64, acts: &mut Vec<Act>) {
        let ctx = ui.ctx().clone();
        let page = self.page;
        let groups = self.groups(page);
        let shown: Vec<Vec<Shown>> = groups.iter().map(|g| g.lines.iter().map(|l| self.shown(*l)).collect()).collect();
        let is_play = PAGES[page].name == "PLAY";

        // The page's height, and the scroll.
        let mut content_h = HEADER_H + if is_play { HERO_H + GROUP_GAP } else { 0.0 };
        for g in &groups {
            content_h += GROUP_TITLE + g.lines.len() as f32 * ROW_H + GROUP_GAP;
        }
        content_h += 24.0;
        let max_scroll = (content_h - view.height()).max(0.0);
        self.hits.push((Target::List, view.shrink(8.0)));
        let ptr = ctx.input(|i| i.pointer.hover_pos());
        let over_popup = ptr.is_some_and(|q| self.popup.as_ref().is_some_and(|pp| pp.rect.contains(q)));
        if ptr.is_some_and(|q| view.contains(q)) && !over_popup {
            let d = wheel_points(&ctx);
            if d != 0.0 {
                self.scroll[page] = (self.scroll[page] - d).clamp(0.0, max_scroll);
                self.scrolled = true;
            }
        }
        self.scroll[page] = self.scroll[page].clamp(0.0, max_scroll);
        // The keyboard moved: its stop scrolled into view.
        if std::mem::take(&mut self.kb_reveal) {
            if let Some(Focus::Page(stop, _)) = self.kb {
                let mut span = match stop {
                    Stop::ResetPage => Some((0.0, HEADER_H)),
                    Stop::Hero => Some((HEADER_H - 12.0, HEADER_H + HERO_H)),
                    Stop::Row(_) => None,
                };
                let mut cy = HEADER_H + if is_play { HERO_H + GROUP_GAP } else { 0.0 };
                for g in &groups {
                    cy += GROUP_TITLE;
                    for l in &g.lines {
                        if stop == Stop::Row(*l) {
                            span = Some((cy - GROUP_TITLE * 0.5, cy + ROW_H));
                        }
                        cy += ROW_H;
                    }
                    cy += GROUP_GAP;
                }
                if let Some((a, b)) = span {
                    let s = &mut self.scroll[page];
                    if a - 8.0 < *s {
                        *s = (a - 8.0).max(0.0);
                    } else if b + 16.0 > *s + view.height() {
                        *s = b + 16.0 - view.height();
                    }
                    *s = s.clamp(0.0, max_scroll);
                }
            }
        }

        // The scroll bar (`.scrollbar-on-hover`): shows while the pointer is over the page; drag or click it.
        let track = Rect::from_min_max(pos2(view.right() - 12.0, view.top() + 4.0), pos2(view.right() - 2.0, view.bottom() - 4.0));
        let th = if max_scroll > 0.0 { (track.height() * view.height() / content_h).max(36.0) } else { track.height() };
        let mut bar_hot = false;
        if max_scroll > 0.0 {
            let resp = ui.interact(track, Id::unique(("bar", page)), Sense::click_and_drag());
            bar_hot = resp.hovered() || resp.dragged();
            if resp.dragged() || resp.clicked() || resp.drag_started() {
                if let Some(q) = resp.interact_pointer_pos() {
                    let f = ((q.y - track.top() - th * 0.5) / (track.height() - th)).clamp(0.0, 1.0);
                    self.scroll[page] = f * max_scroll;
                    self.scrolled = true;
                }
            }
        }
        if self.scrolled {
            self.popup = None;
            self.tip = None;
        }
        let scroll = self.anim.follow(&ctx, Id::unique(("scroll", page)), self.scroll[page], 18.0, 0.3);

        // A page arrives fading in and rising 10 points.
        let pt = ease_out(((now - self.page_changed) / 0.26) as f32);
        if pt < 1.0 {
            ctx.request_repaint();
        }
        let rise = (1.0 - pt) * 10.0;
        let mut p = base.with_clip_rect(view.intersect(base.clip_rect()));
        p.multiply_opacity(0.0 + pt);
        let col_w = (view.width() - 2.0 * PAD_X - 24.0).min(CONTENT_W);
        let cx0 = (view.center().x - col_w * 0.5 - 6.0).round();
        let cx1 = cx0 + col_w;
        let mut y = view.top() - scroll + rise;

        // The head: the page's name, its line, and Reset page.
        {
            let ty = y + 40.0;
            theme::text(&p, cx0, ty, Align::Min, &title_case(PAGES[page].name), T_HEADING, true, white(FG));
            theme::fade_text(&p, cx0, ty + 30.0, PAGES[page].blurb, T_BASE, false, white(FG_SECONDARY), col_w);
            if self.has_reset(page) {
                let asking = self.confirm.is_some_and(|c| c.0 == "page");
                let label = if asking { "Click again to reset" } else { "Reset page" };
                let w = theme::measure(&p, label, T_SM, false) + 16.0 + 24.0;
                let r = Rect::from_min_max(pos2(cx1 - w, ty - 14.0), pos2(cx1, ty + 14.0));
                if let Some(resp) = self.hit(ui, Some(Target::ResetPage), r, view, Id::unique(("reset-page", page)), Sense::click()) {
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let hot = self.anim.unit(&ctx, Id::unique("reset-page-h"), resp.hovered(), 22.0);
                    let tint = if asking { Tint::Danger } else { Tint::Ghost };
                    let ink = theme::button_face(&p, r, r.height() * 0.5, tint, hot, resp.is_pointer_button_down_on(), true);
                    theme::glyph(&p, Glyph::Undo, pos2(r.left() + 17.0, r.center().y), 13.0, ink, self.icons);
                    theme::text(&p, r.left() + 30.0, r.center().y, Align::Min, label, T_SM, false, ink);
                    if resp.clicked() {
                        acts.push(Act::ResetPage(page));
                    }
                    if resp.hovered() && !asking {
                        self.want_tip(Id::unique("reset-page-tip"), "Puts this page's options back to their defaults. Asks for a second click.".into(), r, 0.5);
                    }
                }
                self.mark(&p, Stop::ResetPage, vec![(r, r.height() * 0.5)], false);
            }
            y += HEADER_H;
        }

        if is_play {
            self.hero(ui, &p, Rect::from_min_size(pos2(cx0, y), vec2(col_w, HERO_H)), view, acts);
            y += HERO_H + GROUP_GAP;
        }

        for (g, rows) in groups.iter().zip(shown.iter()) {
            theme::caps(&p, cx0 + 4.0, y + 10.0, g.title, white(FG_TERTIARY));
            y += GROUP_TITLE;
            let card = Rect::from_min_max(pos2(cx0, y), pos2(cx1, y + rows.len() as f32 * ROW_H));
            if card.bottom() > view.top() && card.top() < view.bottom() {
                // A card: rounded, with a border, over the fog.
                theme::panel(&p, card, R_XL, white(FOG), BORDER);
            }
            for (k, s) in rows.iter().enumerate() {
                let r = Rect::from_min_size(pos2(cx0, y), vec2(col_w, ROW_H));
                if r.bottom() > view.top() && r.top() < view.bottom() {
                    self.row(ui, &p, r, view, s, k + 1 == rows.len(), now, acts);
                }
                y += ROW_H;
            }
            y += GROUP_GAP;
        }

        if max_scroll > 0.0 {
            let over = ptr.is_some_and(|q| view.contains(q));
            let a = self.anim.follow(&ctx, Id::unique("bar-a"), if bar_hot { 0.32 } else if over { 0.16 } else { 0.0 }, 14.0, 0.004);
            if a > 0.0 {
                let ty = track.top() + (track.height() - th) * (scroll / max_scroll);
                let w = if bar_hot { 8.0 } else { 6.0 };
                let tr = Rect::from_min_max(pos2(track.right() - 2.0 - w, ty), pos2(track.right() - 2.0, ty + th));
                base.rect_filled(tr, radius(w * 0.5), white(a));
            }
        }
    }

    /// PLAY's start card: the state,
    /// and Play (a primary button) and Series S (a secondary one).
    fn hero(&mut self, ui: &mut Ui, p: &Painter, r: Rect, view: Rect, acts: &mut Vec<Act>) {
        let ctx = ui.ctx().clone();
        let ready = self.l.ready();
        let running = self.l.game_running;
        let usable = ready.is_ok() && !running;
        theme::shadow(p, r, R_CARD, 2.0, 8.0, 0.28);
        theme::panel(p, r, R_CARD, col([33, 33, 33], 1.0), 0.13);
        // The tile: the accent's play mark on the list's hover grey.
        let tile = Rect::from_min_size(pos2(r.left() + 24.0, r.center().y - 26.0), vec2(52.0, 52.0));
        p.rect_filled(tile, radius(14.0), white(HOVER));
        p.rect_stroke(tile, radius(14.0), Stroke::new(1.0, white(0.05)), StrokeKind::Inside);
        let tone = if usable { ACCENT } else if running { SUCCESS } else { WARNING };
        if running {
            p.circle_stroke(tile.center(), 10.0, Stroke::new(2.0, col(tone, 1.0)));
        } else {
            theme::play_mark(p, tile.center() + vec2(2.0, 0.0), 20.0, col(tone, 1.0));
        }
        let (head, sub, sub_ink) = if running {
            ("Game running".to_owned(), "The launcher comes back when the game ends.".to_owned(), white(FG_SECONDARY))
        } else {
            match &ready {
                Ok(_) => {
                    let as_what = match &self.l.preset {
                        Some((name, s)) => format!("Series {} \u{00B7} {name} preset", if *s { 'S' } else { 'X' }),
                        None => "Series X \u{00B7} options.ini as it stands".to_owned(),
                    };
                    ("Ready to play".to_owned(), as_what, white(FG_SECONDARY))
                }
                Err(e) => ("Not ready yet".to_owned(), crate::launcher::capital(e), col(WARNING, 1.0)),
            }
        };
        let tx = tile.right() + 18.0;

        // The buttons, from the right: Play (the preset's console), then the preset loaded (opens PRESETS).
        let bh = 36.0;
        let by = r.center().y - bh * 0.5;
        let play_w = 16.0 + 14.0 + 8.0 + theme::measure(p, "Play", T_BASE, true) + 22.0;
        let s_label = self.l.preset.as_ref().map_or_else(|| "Choose a preset".to_owned(), |p| p.0.clone());
        let s_w = theme::measure(p, &s_label, T_BASE, false) + 16.0 + 10.0 + 8.0 + 18.0;
        let presets_page = PAGES.iter().position(|pg| pg.name == "PRESETS").unwrap_or(0);
        let play_item = self.l.play_item();
        let play_r = Rect::from_min_size(pos2(r.right() - 24.0 - play_w, by), vec2(play_w, bh));
        let s_r = Rect::from_min_size(pos2(play_r.left() - 10.0 - s_w, by), vec2(s_w, bh));
        for (br, series_s) in [(play_r, false), (s_r, true)] {
            let item = play_item;
            let id = Id::unique(("play", series_s));
            let Some(resp) = self.hit(ui, Some(Target::Play(series_s)), br, view, id, Sense::click()) else { continue };
            // The preset button works while the game cannot start; Play does not.
            let can = usable || series_s;
            let resp = if can { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp.on_hover_cursor(CursorIcon::NotAllowed) };
            let hot = self.anim.unit(&ctx, id.with("h"), resp.hovered() && can, 22.0);
            let down = resp.is_pointer_button_down_on() && can;
            let tint = if series_s { Tint::Secondary } else { Tint::Primary };
            let ink = theme::button_face(p, br, bh * 0.5, tint, hot, down, can);
            if series_s {
                theme::glyph(p, Glyph::Page(PAGES[presets_page].icon), pos2(br.left() + 16.0 + 5.0, br.center().y), 14.0, ink, self.icons);
                theme::text(p, br.left() + 16.0 + 10.0 + 8.0, br.center().y, Align::Min, &s_label, T_BASE, false, ink);
            } else {
                theme::play_mark(p, pos2(br.left() + 16.0 + 6.0, br.center().y), 12.0, ink);
                theme::text(p, br.left() + 16.0 + 14.0 + 8.0, br.center().y, Align::Min, "Play", T_BASE, true, ink);
            }
            if resp.hovered() {
                let text = if series_s {
                    "The preset loaded last: Play starts the game as its console. Opens PRESETS to load another.".to_owned()
                } else {
                    let row = self.l.row(item);
                    if usable { row.about } else { format!("{}\n\n{}", row.about, row.effect) }
                };
                self.want_tip(id.with("tip"), text, br, TIP_DELAY);
            }
            if resp.clicked() && series_s {
                acts.push(Act::Page(presets_page));
            } else if resp.clicked() && usable {
                acts.push(Act::Activate(item));
            }
        }
        self.mark(p, Stop::Hero, vec![(s_r, bh * 0.5), (play_r, bh * 0.5)], false);
        let room = s_r.left() - 20.0 - tx;
        theme::text(p, tx, r.center().y - 11.0, Align::Min, &theme::fit(p, &head, T_LG, true, room), T_LG, true, white(FG));
        theme::fade_text(p, tx, r.center().y + 12.0, &sub, T_SM, false, sub_ink, room);
    }

    /// A row: its name and line at the left, its control at the right, a hairline under it.
    #[allow(clippy::too_many_arguments)]
    fn row(&mut self, ui: &mut Ui, p: &Painter, r: Rect, view: Rect, s: &Shown, last: bool, now: f64, acts: &mut Vec<Act>) {
        let ctx = ui.ctx().clone();
        let page = self.page;
        let line = s.line;
        let mid = r.center().y;
        let item = match line {
            Line::Item(it) => Some(it),
            _ => None,
        };
        let open = self.popup.as_ref().is_some_and(|pp| Some(pp.item) == item);
        let pointer_free = self.popup.is_none();

        // The row takes a right click (its default), a click on a switch's or a select's row.
        let row_resp = self.hit(ui, None, r, view, Id::unique(("row", page, line)), Sense::click());
        let row_over = row_resp.as_ref().is_some_and(|x| x.contains_pointer()) && pointer_free;
        let hot = self.anim.unit(&ctx, Id::unique(("row-h", page, line)), row_over || open, 22.0);
        if hot > 0.0 {
            p.rect_filled(r.shrink(4.0), radius(R_MD), white(0.03 * hot));
        }
        if !last {
            p.rect_filled(Rect::from_min_max(pos2(r.left() + ROW_PAD, r.bottom() - 1.0), pos2(r.right() - ROW_PAD, r.bottom())), CornerRadius::ZERO, white(0.06));
        }
        let warn_ink = col(WARNING, 1.0);

        // The value slides in from the side it changed to.
        let (vt, vdir) = match self.value_anim.get(&line) {
            Some((t, d)) => {
                let vt = ease_out(((now - t) / 0.2) as f32);
                if vt < 1.0 {
                    ctx.request_repaint();
                }
                (vt, *d)
            }
            None => (1.0, 0.0),
        };
        let vshift = (1.0 - vt) * 10.0 * vdir;

        // The control, from the right edge in.
        let right = r.right() - ROW_PAD;
        let mut left;
        let mut row_click: Option<Act> = None;
        // The row's controls for the keyboard, left to right, and whether Enter opens a list.
        let mut parts: Vec<(Rect, f32)> = Vec::new();
        let mut list = false;
        match &s.kind {
            Kind::Switch { on } => {
                let sr = Rect::from_min_max(pos2(right - 34.0, mid - 10.0), pos2(right, mid + 10.0));
                let knob = self.anim.unit(&ctx, Id::unique(("knob", line)), *on, 18.0);
                if let Some(resp) = self.hit(ui, Some(Target::Row(line)), sr.expand(4.0), view, Id::unique(("switch", page, line)), Sense::click()) {
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    if resp.clicked() {
                        acts.push(Act::Step(item.unwrap(), 1));
                    }
                    if resp.secondary_clicked() && s.can_default {
                        acts.push(Act::Reset(item.unwrap()));
                    }
                }
                theme::switch(p, sr, knob, hot, s.warn);
                parts.push((sr, sr.height() * 0.5));
                left = sr.left();
                row_click = item.map(|it| Act::Step(it, 1));
            }
            Kind::Segments { labels, at } if segments_width(p, labels) <= SEG_MAX => {
                let ws: Vec<f32> = labels.iter().map(|l| theme::measure(p, l, T_SM, false) + 22.0).collect();
                let total: f32 = ws.iter().sum::<f32>() + 4.0;
                let box_r = Rect::from_min_max(pos2(right - total, mid - 15.0), pos2(right, mid + 15.0));
                p.rect_filled(box_r, radius(R_ROW), white(theme::SECONDARY_BG));
                let mut xs = Vec::new();
                let mut x = box_r.left() + 2.0;
                for w in &ws {
                    xs.push(x);
                    x += w;
                }
                let sx = self.anim.follow(&ctx, Id::unique(("seg-x", line)), xs[*at], 22.0, 0.3);
                let sw = self.anim.follow(&ctx, Id::unique(("seg-w", line)), ws[*at], 22.0, 0.3);
                let pill = Rect::from_min_max(pos2(sx, box_r.top() + 2.0), pos2(sx + sw, box_r.bottom() - 2.0));
                theme::shadow(p, pill, R_MD, 1.0, 3.0, 0.25);
                p.rect_filled(pill, radius(R_MD), white(theme::ACTIVE + 0.02));
                if s.warn {
                    p.rect_stroke(pill, radius(R_MD), Stroke::new(1.0, col(WARNING, 0.6)), StrokeKind::Inside);
                }
                for (j, l) in labels.iter().enumerate() {
                    let sr = Rect::from_min_size(pos2(xs[j], box_r.top() + 2.0), vec2(ws[j], box_r.height() - 4.0));
                    let next = (*at + 1) % labels.len();
                    let target = if j == *at { Some(Target::Row(line)) } else if j == next { Some(Target::Next(line)) } else { None };
                    let id = Id::unique(("seg", page, line, j));
                    let mut seg_hot = 0.0;
                    if let Some(resp) = self.hit(ui, target, sr, view, id, Sense::click()) {
                        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                        seg_hot = self.anim.unit(&ctx, id.with("h"), resp.hovered() && j != *at, 22.0);
                        if resp.clicked() && j != *at {
                            acts.push(Act::Choose(item.unwrap(), j));
                        }
                        if resp.secondary_clicked() && s.can_default {
                            acts.push(Act::Reset(item.unwrap()));
                        }
                    }
                    let a = if j == *at { FG } else { 0.6 + 0.35 * seg_hot };
                    let ink = if j == *at && s.warn { warn_ink } else { white(a) };
                    theme::text(p, sr.center().x, sr.center().y, Align::Center, l, T_SM, false, ink);
                }
                parts.push((box_r, R_ROW));
                left = box_r.left();
            }
            Kind::Slider { labels, at } => {
                let n = labels.len().max(2);
                // Many stops (the frame rate's): a longer track, no dot for each.
                let many = labels.len() > 24;
                let tw = if many { 220.0 } else { 160.0 };
                let track = Rect::from_min_max(pos2(right - tw - 7.0, mid - 2.0), pos2(right - 7.0, mid + 2.0));
                let stop_x = |j: f32| track.left() + track.width() * j / (n - 1) as f32;
                let id = Id::unique(("slider", page, line));
                let kx = self.anim.follow(&ctx, id.with("k"), *at as f32, 20.0, 0.002);
                let mut s_hot = 0.0;
                let mut dragging = false;
                let area = Rect::from_min_max(pos2(track.left() - 9.0, mid - 14.0), pos2(track.right() + 9.0, mid + 14.0));
                let knob_r = Rect::from_center_size(pos2(stop_x(*at as f32), mid), vec2(18.0, 18.0));
                self.hits.push((Target::Row(line), knob_r));
                let next = (*at + 1) % labels.len();
                self.hits.push((Target::Next(line), Rect::from_center_size(pos2(stop_x(next as f32), mid), vec2(10.0, 10.0))));
                if let Some(resp) = self.hit(ui, None, area, view, id, Sense::click_and_drag()) {
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    s_hot = self.anim.unit(&ctx, id.with("h"), resp.hovered() || resp.dragged(), 22.0);
                    dragging = resp.dragged();
                    if resp.clicked() || resp.dragged() || resp.drag_started() {
                        if let Some(q) = resp.interact_pointer_pos() {
                            let f = ((q.x - track.left()) / track.width()).clamp(0.0, 1.0);
                            let mut j = (f * (n - 1) as f32).round() as usize;
                            // The frame rate's locks: within 3 of 30, 60, 90 or 120 it sits on it.
                            if many {
                                for lock in FPS_LOCKS {
                                    let li = (lock - crate::ini::FPS_MIN) as usize;
                                    if j.abs_diff(li) <= 3 {
                                        j = li;
                                    }
                                }
                            }
                            if j != *at && j < labels.len() {
                                acts.push(Act::Choose(item.unwrap(), j));
                            }
                        }
                    }
                    if resp.secondary_clicked() && s.can_default {
                        acts.push(Act::Reset(item.unwrap()));
                    }
                }
                let accent = if s.warn { WARNING } else { ACCENT };
                p.rect_filled(track, radius(2.0), white(0.14));
                let kxp = stop_x(kx);
                p.rect_filled(Rect::from_min_max(track.min, pos2(kxp, track.bottom())), radius(2.0), col(accent, 1.0));
                let lock_at: Vec<usize> = FPS_LOCKS.iter().map(|l| (l - crate::ini::FPS_MIN) as usize).collect();
                for j in (0..labels.len()).filter(|j| !many || lock_at.contains(j)) {
                    let x = stop_x(j as f32);
                    let on = x <= kxp + 0.5;
                    p.circle_filled(pos2(x, mid), 1.6, if on { white(0.55) } else { white(0.30) });
                }
                let kr = 7.0 + 1.0 * s_hot + if dragging { 0.5 } else { 0.0 };
                p.circle_filled(pos2(kxp, mid + 0.8), kr + 0.6, Color32::from_black_alpha(60));
                p.circle_filled(pos2(kxp, mid), kr, white(1.0));
                if s_hot > 0.0 {
                    p.circle_filled(pos2(kxp, mid), kr + 5.0 * s_hot, col(accent, 0.16 * s_hot));
                    p.circle_filled(pos2(kxp, mid), kr, white(1.0));
                }
                let v = &labels[*at];
                let vw = theme::measure(p, v, T_SM, false);
                let vx = track.left() - 18.0;
                let typing_here = many && item.is_some() && self.typing.as_ref().is_some_and(|t| Some(t.0) == item);
                if typing_here {
                    // A box to type the frame rate in: Enter or a click elsewhere sets it, Escape leaves it.
                    let er = Rect::from_min_max(pos2(vx - 62.0, mid - 14.0), pos2(vx + 6.0, mid + 14.0));
                    p.rect_filled(er, radius(R_ROW), white(0.06));
                    p.rect_stroke(er, radius(R_ROW), Stroke::new(1.0, col(ACCENT, 0.9)), StrokeKind::Inside);
                    // The unit, dim, at the box's right; the number centred in the rest.
                    theme::text(p, er.right() - 9.0, mid, Align::Max, "fps", T_SM, false, white(FG_TERTIARY));
                    let unit_w = theme::measure(p, "fps", T_SM, false) + 9.0 + 4.0;
                    let (_, mut buf, focused) = self.typing.take().unwrap();
                    let old = ui.visuals().clone();
                    {
                        let v = ui.visuals_mut();
                        v.selection.bg_fill = col(ACCENT, 0.35);
                        v.selection.stroke = Stroke::new(1.0, white(FG));
                        v.text_cursor.stroke = Stroke::new(1.5, white(FG));
                        v.extreme_bg_color = Color32::TRANSPARENT;
                    }
                    let edit = egui::TextEdit::singleline(&mut buf)
                        .frame(egui::Frame::NONE)
                        .font(theme::font(T_SM, true))
                        .text_color(white(FG))
                        .horizontal_align(Align::Center)
                        .vertical_align(Align::Center)
                        .char_limit(3);
                    let box_r = Rect::from_min_max(pos2(er.left() + 6.0, er.top() + 3.0), pos2(er.right() - unit_w, er.bottom() - 3.0));
                    let out = ui.scope_builder(egui::UiBuilder::new().max_rect(box_r), |ui| edit.desired_width(box_r.width()).min_size(box_r.size()).show(ui)).inner;
                    *ui.visuals_mut() = old;
                    let resp = out.response;
                    // Digits only.
                    buf.retain(|c| c.is_ascii_digit());
                    if !focused {
                        resp.request_focus();
                        // All of it chosen, so what is typed replaces it.
                        let mut st = out.state;
                        st.cursor.set_char_range(Some(egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(buf.chars().count()))));
                        st.store(ui.ctx(), resp.id);
                    }
                    let done = self.typing_done.take().or_else(|| (focused && resp.lost_focus()).then_some(true));
                    match done {
                        Some(set) => {
                            if set {
                                let t = buf.trim().to_ascii_lowercase();
                                let t = t.trim_end_matches("fps").trim();
                                let j = if t.starts_with('u') || t == "0" {
                                    Some(labels.len() - 1)
                                } else {
                                    t.parse::<u32>().ok().map(|n| (n.clamp(crate::ini::FPS_MIN, crate::ini::FPS_MAX) - crate::ini::FPS_MIN) as usize)
                                };
                                if let Some(j) = j.filter(|j| *j != *at && *j < labels.len()) {
                                    acts.push(Act::Choose(item.unwrap(), j));
                                }
                            }
                        }
                        None => self.typing = Some((item.unwrap(), buf, true)),
                    }
                    parts.push((area, 14.0));
                    left = er.left();
                } else {
                    let vr = Rect::from_min_max(pos2(vx - vw - 8.0, mid - 14.0), pos2(vx + 6.0, mid + 14.0));
                    let mut v_hot = 0.0;
                    if many {
                        let vid = id.with("type");
                        if let Some(resp) = self.hit(ui, None, vr, view, vid, Sense::click()) {
                            let resp = resp.on_hover_cursor(CursorIcon::Text);
                            v_hot = self.anim.unit(&ctx, vid.with("h"), resp.hovered(), 22.0);
                            if v_hot > 0.0 {
                                p.rect_filled(vr, radius(R_ROW), white(HOVER * v_hot));
                            }
                            if resp.hovered() {
                                self.want_tip(vid.with("tip"), "Click to type a frame rate (20 to 144, or unlimited).".into(), vr, TIP_DELAY);
                            }
                            if resp.clicked() {
                                let raw = v.trim_end_matches(" fps").to_owned();
                                self.typing = Some((item.unwrap(), raw, false));
                                self.typing_done = None;
                            }
                        }
                    }
                    let ink = if s.warn { warn_ink } else { white((FG_SECONDARY + (FG - FG_SECONDARY) * v_hot) * (0.4 + 0.6 * vt)) };
                    theme::text(p, vx + vshift, mid, Align::Max, v, T_SM, false, ink);
                    parts.push((area, 14.0));
                    left = vx - vw - if many { 8.0 } else { 0.0 };
                }
            }
            Kind::Segments { .. } | Kind::Dropdown => {
                // A select: the value and a chevron; it opens the menu.
                let text_w = theme::measure(p, &s.value, T_SM, false);
                let w = (text_w + 12.0 + 10.0 + 14.0 + 10.0).clamp(120.0, 280.0);
                let tr = Rect::from_min_max(pos2(right - w, mid - 16.0), pos2(right, mid + 16.0));
                let id = Id::unique(("select", page, line));
                if let Some(resp) = self.hit(ui, Some(Target::Row(line)), tr, view, id, Sense::click()) {
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let t_hot = self.anim.unit(&ctx, id.with("h"), resp.hovered() || open, 22.0);
                    p.rect_filled(tr, radius(R_ROW), white(HOVER * t_hot));
                    if resp.clicked() {
                        acts.push(Act::OpenList(item.unwrap(), tr));
                    }
                    if resp.secondary_clicked() && s.can_default {
                        acts.push(Act::Reset(item.unwrap()));
                    }
                }
                let ring = if open { col(ACCENT_INK, 0.76) } else if s.warn { col(WARNING, 0.5) } else { white(BORDER) };
                p.rect_stroke(tr, radius(R_ROW), Stroke::new(1.0, ring), StrokeKind::Inside);
                let v = theme::fit(p, &s.value, T_SM, false, w - 12.0 - 34.0);
                let ink = if s.warn { warn_ink } else { white(FG * (0.4 + 0.6 * vt)) };
                let tp = p.with_clip_rect(tr.shrink(1.0).intersect(p.clip_rect()));
                theme::text(&tp, tr.left() + 12.0 + vshift, mid, Align::Min, &v, T_SM, false, ink);
                theme::glyph(p, Glyph::ChevronDown, pos2(tr.right() - 17.0, mid + 0.5), 12.0, white(FG_TERTIARY + 0.2 * hot), self.icons);
                parts.push((tr, R_ROW));
                list = true;
                left = tr.left();
                row_click = item.map(|it| Act::OpenList(it, tr));
            }
            Kind::Action { verb } => {
                let asking = line == Line::ResetAll && self.confirm.is_some_and(|c| c.0 == "all");
                // The preset loaded last says so (a click loads it again).
                let loaded = matches!(line, Line::Item(Item::Preset(i)) if self.l.preset.as_ref().is_some_and(|p| p.0 == PRESETS[i]));
                let label = if asking { "Click again to reset" } else if loaded { "Loaded" } else { verb };
                let tint = if line == Line::ResetAll { Tint::Danger } else if loaded { Tint::Ghost } else { Tint::Secondary };
                let br = self.button(ui, p, view, right, mid, label, tint, true, Some(Target::Row(line)), Id::unique(("btn", page, line)), |a| {
                    a.push(match line {
                        Line::ResetAll => Act::ResetAll,
                        Line::OpenPresets => Act::OpenPresets,
                        Line::Item(it) => Act::Activate(it),
                    })
                }, acts);
                parts.push((br, R_ROW));
                left = br.left();
                if !s.value.is_empty() {
                    let vx = br.left() - 14.0;
                    let v = theme::fit(p, &s.value, T_SM, false, 200.0);
                    let vr = theme::text(p, vx, mid, Align::Max, &v, T_SM, false, if s.warn { warn_ink } else { white(FG_TERTIARY + 0.1) });
                    left = vr.left();
                }
            }
            Kind::Slot { k, filled } => {
                let load = Line::Item(Item::Preset(SLOT0 + k));
                let save = Line::Item(Item::SlotSave(*k));
                let loaded = self.l.preset.as_ref().is_some_and(|p| p.0 == PRESETS[SLOT0 + k]);
                let (load_label, load_tint) = if loaded { ("Loaded", Tint::Ghost) } else { ("Load", Tint::Secondary) };
                let lr = self.button(ui, p, view, right, mid, load_label, load_tint, *filled, Some(Target::Row(load)), Id::unique(("btn", page, load)), |a| {
                    a.push(Act::Activate(Item::Preset(SLOT0 + k)))
                }, acts);
                let sr = self.button(ui, p, view, lr.left() - 8.0, mid, "Save", Tint::Outline, true, Some(Target::Row(save)), Id::unique(("btn", page, save)), |a| {
                    a.push(Act::Activate(Item::SlotSave(*k)))
                }, acts);
                parts.push((sr, R_ROW));
                parts.push((lr, R_ROW));
                left = sr.left();
            }
            Kind::Folder { i, word } => {
                // Open (a ghost icon button), Browse, then Default | Folder.
                let i = *i;
                let or = Rect::from_min_max(pos2(right - 32.0, mid - 16.0), pos2(right, mid + 16.0));
                let oid = Id::unique(("open", page, line));
                if let Some(resp) = self.hit(ui, Some(Target::Open(line)), or, view, oid, Sense::click()) {
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let o_hot = self.anim.unit(&ctx, oid.with("h"), resp.hovered(), 22.0);
                    let ink = theme::button_face(p, or, R_ROW, Tint::Ghost, o_hot, resp.is_pointer_button_down_on(), true);
                    theme::glyph(p, Glyph::FolderOpen, or.center(), 15.0, ink, self.icons);
                    if resp.clicked() {
                        acts.push(Act::OpenFolder(i));
                    }
                    if resp.hovered() {
                        self.want_tip(oid.with("tip"), "Open the folder in Explorer".into(), or, 0.4);
                    }
                }
                let br = self.button(ui, p, view, or.left() - 6.0, mid, "Browse", Tint::Secondary, true, Some(Target::Row(line)), Id::unique(("btn", page, line)), |a| {
                    a.push(Act::Activate(Item::Folder(i)))
                }, acts);
                // A folder row's word: Default (or None) for the folders, Off for fresh_save.
                let labels = [if crate::ini::default_of(FOLDER_KEYS[i]) == "off" { "Off" } else { "Default" }, "Folder"];
                let ws: Vec<f32> = labels.iter().map(|l| theme::measure(p, l, T_SM, false) + 20.0).collect();
                let total = ws[0] + ws[1] + 4.0;
                let box_r = Rect::from_min_max(pos2(br.left() - 10.0 - total, mid - 15.0), pos2(br.left() - 10.0, mid + 15.0));
                p.rect_filled(box_r, radius(R_ROW), white(theme::SECONDARY_BG));
                let at = if *word { 0 } else { 1 };
                let xs = [box_r.left() + 2.0, box_r.left() + 2.0 + ws[0]];
                let sx = self.anim.follow(&ctx, Id::unique(("seg-x", line)), xs[at], 22.0, 0.3);
                let sw = self.anim.follow(&ctx, Id::unique(("seg-w", line)), ws[at], 22.0, 0.3);
                let pill = Rect::from_min_max(pos2(sx, box_r.top() + 2.0), pos2(sx + sw, box_r.bottom() - 2.0));
                theme::shadow(p, pill, R_MD, 1.0, 3.0, 0.25);
                p.rect_filled(pill, radius(R_MD), white(theme::ACTIVE + 0.02));
                for j in 0..2 {
                    let sr = Rect::from_min_size(pos2(xs[j], box_r.top() + 2.0), vec2(ws[j], box_r.height() - 4.0));
                    let id = Id::unique(("fseg", page, line, j));
                    let mut seg_hot = 0.0;
                    if let Some(resp) = self.hit(ui, if j != at { Some(Target::Next(line)) } else { None }, sr, view, id, Sense::click()) {
                        let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                        seg_hot = self.anim.unit(&ctx, id.with("h"), resp.hovered() && j != at, 22.0);
                        if resp.clicked() && j != at {
                            acts.push(Act::FolderMode(i, j == 1));
                        }
                        if resp.secondary_clicked() && s.can_default {
                            acts.push(Act::Reset(Item::Folder(i)));
                        }
                    }
                    let a = if j == at { FG } else { 0.6 + 0.35 * seg_hot };
                    theme::text(p, sr.center().x, sr.center().y, Align::Center, labels[j], T_SM, false, white(a));
                }
                parts.push((box_r, R_ROW));
                parts.push((br, R_ROW));
                parts.push((or, R_ROW));
                left = box_r.left();
            }
        }
        self.mark(p, Stop::Row(line), parts, list);

        // Undo: a ghost button that shows on a changed row under the pointer.
        if s.can_default {
            let ur = Rect::from_min_max(pos2(left - 10.0 - 28.0, mid - 14.0), pos2(left - 10.0, mid + 14.0));
            let uid = Id::unique(("undo", page, line));
            let show = self.anim.unit(&ctx, uid.with("show"), row_over, 22.0);
            if show > 0.01 {
                if let Some(resp) = self.hit(ui, None, ur, view, uid, Sense::click()) {
                    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                    let u_hot = self.anim.unit(&ctx, uid.with("h"), resp.hovered(), 22.0);
                    let mut up = p.clone();
                    up.multiply_opacity(show);
                    let ink = theme::button_face(&up, ur, R_MD, Tint::Ghost, u_hot, resp.is_pointer_button_down_on(), true);
                    theme::glyph(&up, Glyph::Undo, ur.center(), 14.0, ink, self.icons);
                    if resp.clicked() {
                        if let Some(it) = item {
                            acts.push(Act::Reset(it));
                        }
                    }
                    if resp.hovered() {
                        self.want_tip(uid.with("tip"), "Back to the default (or right-click the row)".into(), ur, 0.35);
                    }
                }
            }
            left = left.min(ur.left());
        }

        // The row's own click and right click.
        if let Some(resp) = &row_resp {
            if resp.clicked() {
                if let Some(a) = row_click {
                    acts.push(a);
                }
            }
            if resp.secondary_clicked() && s.can_default {
                if let Some(it) = item {
                    acts.push(Act::Reset(it));
                }
            }
            if row_click.is_some() && resp.hovered() {
                ctx.set_cursor_icon(CursorIcon::PointingHand);
            }
        }

        // The name (with Next start after it) and its line.
        let lx = r.left() + ROW_PAD;
        let room = left - 20.0 - lx;
        let name_y = mid - 9.0;
        let lw = theme::fade_text(p, lx, name_y, &s.label, T_BASE, false, white(0.94), room);
        if s.later {
            // A badge.
            let tw = theme::measure(p, "Next start", theme::T_XS, false);
            let br = Rect::from_min_size(pos2(lx + lw + 8.0, name_y - 9.0), vec2(tw + 14.0, 18.0));
            if br.right() < left - 12.0 {
                p.rect_filled(br, radius(9.0), col(WARNING, 0.14));
                theme::text(p, br.center().x, br.center().y, Align::Center, "Next start", theme::T_XS, false, col(WARNING, 1.0));
            }
        }
        let sub_ink = match s.sub_tone {
            Tone::Fixed => col(WARNING, 0.95),
            Tone::Now => col(SUCCESS, 0.95),
            _ => white(FG_TERTIARY),
        };
        theme::fade_text(p, lx, mid + 11.0, &s.sub, T_SM, false, sub_ink, room);
        // Resting on the name shows the help.
        let info = Rect::from_min_max(pos2(r.left(), r.top()), pos2(left - 12.0, r.bottom()));
        self.hits.push((Target::Info(line), Rect::from_min_max(pos2(lx, r.top() + 8.0), pos2(lx + lw.max(20.0), mid))));
        if let Some(q) = ctx.input(|i| i.pointer.hover_pos()) {
            if info.intersect(view).contains(q) && pointer_free && !s.about.is_empty() {
                let mut text = s.about.clone();
                if !s.sub.is_empty() && s.sub_tone == Tone::Dim && !s.about.starts_with(s.sub.trim_end_matches('.')) && !matches!(s.kind, Kind::Action { .. } | Kind::Slot { .. }) {
                    text = format!("{text}\n\n{}", s.sub);
                }
                let anchor = Rect::from_min_max(pos2(lx - 8.0, r.top()), pos2(info.right(), r.bottom() - 4.0));
                self.want_tip(Id::unique(("about", page, line)), text, anchor, TIP_DELAY);
            }
        }
    }

    /// A button with `label`, its right edge at `right`, its middle at `mid` (`Button` size "medium" in a row: 32
    /// high, `rounded-lg`). Its box.
    #[allow(clippy::too_many_arguments)]
    fn button(
        &mut self,
        ui: &mut Ui,
        p: &Painter,
        view: Rect,
        right: f32,
        mid: f32,
        label: &str,
        tint: Tint,
        enabled: bool,
        target: Option<Target>,
        id: Id,
        on_click: impl FnOnce(&mut Vec<Act>),
        acts: &mut Vec<Act>,
    ) -> Rect {
        let ctx = ui.ctx().clone();
        let w = theme::measure(p, label, T_SM, false) + 28.0;
        let r = Rect::from_min_max(pos2(right - w, mid - 16.0), pos2(right, mid + 16.0));
        let mut hot = 0.0;
        let mut down = false;
        if let Some(resp) = self.hit(ui, target, r, view, id, Sense::click()) {
            let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
            hot = self.anim.unit(&ctx, id.with("h"), resp.hovered() && enabled, 22.0);
            down = resp.is_pointer_button_down_on() && enabled;
            if resp.clicked() && enabled {
                on_click(acts);
            }
        }
        let ink = theme::button_face(p, r, R_ROW, tint, hot, down, enabled);
        theme::text(p, r.center().x, r.center().y, Align::Center, label, T_SM, false, ink);
        r
    }

    // ---- the menu of a select's values (`DropdownMenu`, `DropdownItem`, `DropdownTitle`) ---------------------------

    fn popup_ui(&mut self, ctx: &egui::Context, acts: &mut Vec<Act>, now: f64) {
        let Some(pop) = &self.popup else { return };
        let (item, anchor, opened, hl) = (pop.item, pop.anchor, pop.opened, pop.hl);
        let kb_a = self.kb_a;
        let row = self.l.row(item);
        let Control::Choice { values, at, default_at, .. } = row.control else {
            self.popup = None;
            return;
        };
        let t = ease_out(((now - opened) / 0.16) as f32);
        if t < 1.0 {
            ctx.request_repaint();
        }
        let n = values.len();
        let pad = 4.0;
        let title_h = 26.0;
        let mp = ctx.layer_painter(egui::LayerId::new(Order::Foreground, Id::unique("measure")));
        let widest = values.iter().map(|v| theme::measure(&mp, &v.1, T_SM, false)).fold(0.0, f32::max);
        let def_w = theme::measure(&mp, "Default", T_SM, false);
        let w = (2.0 * pad + 8.0 + widest + 10.0 + def_w + 12.0 + 16.0 + 8.0).clamp(anchor.width().max(220.0), 380.0);
        let list_h = n as f32 * MENU_ITEM;
        let vis_h = list_h.min(MENU_MAX_H - title_h - 2.0 * pad);
        let h = 2.0 * pad + title_h + vis_h;
        let screen = ctx.content_rect();
        let (y, from) = if anchor.bottom() + 4.0 + h <= screen.bottom() - 8.0 {
            (anchor.bottom() + 4.0, -1.0)
        } else {
            ((anchor.top() - 4.0 - h).max(screen.top() + 8.0), 1.0)
        };
        let x = (anchor.right() - w).max(screen.left() + 8.0);
        let rect = Rect::from_min_size(pos2(x, y + (1.0 - t) * 6.0 * from), vec2(w, h));
        if let Some(pp) = &mut self.popup {
            pp.rect = rect;
        }
        let mut chosen = None;
        let mut reset = false;
        let mut hits = Vec::new();
        let icons = self.icons;
        egui::Area::new(Id::unique("choice-menu")).order(Order::Foreground).fixed_pos(rect.min).show(ctx, |ui| {
            let (r, _) = ui.allocate_exact_size(rect.size(), Sense::click());
            let mut p = ui.painter().clone();
            p.multiply_opacity(t);
            theme::shadow(&p, r, R_XL, 8.0, 24.0, 0.45);
            theme::panel(&p, r, R_XL, col(MENU, 1.0), BORDER);
            // The title (`DropdownTitle`): the row's name.
            theme::text(&p, r.left() + pad + 8.0, r.top() + pad + title_h * 0.5, Align::Min, &row.label, T_SM, false, white(FG_TERTIARY));
            let inner = Rect::from_min_max(pos2(r.left() + pad, r.top() + pad + title_h), pos2(r.right() - pad, r.bottom() - pad));
            let max_scroll = (list_h - vis_h).max(0.0);
            let ptr = ui.ctx().input(|i| i.pointer.hover_pos());
            if ptr.is_some_and(|q| r.contains(q)) {
                let d = wheel_points(ui.ctx());
                if let Some(pp) = &mut self.popup {
                    pp.scroll = (pp.scroll - d).clamp(0.0, max_scroll);
                }
            }
            let want = self.popup.as_ref().map_or(0.0, |pp| pp.scroll);
            let scroll = self.anim.follow(ui.ctx(), Id::unique("popup-scroll"), want, 18.0, 0.3);
            let lp = p.with_clip_rect(inner);
            let right = inner.right() - if max_scroll > 0.0 { 6.0 } else { 0.0 };
            for j in 0..n {
                let ey = inner.top() + j as f32 * MENU_ITEM - scroll;
                let er = Rect::from_min_max(pos2(inner.left(), ey), pos2(right, ey + MENU_ITEM));
                let vis = er.intersect(inner);
                if vis.height() < 2.0 {
                    continue;
                }
                let id = Id::unique(("entry", item, j));
                let resp = ui.interact(vis, id, Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
                hits.push((Target::Entry(j), vis));
                let hot = self.anim.unit(ui.ctx(), id.with("h"), resp.hovered(), 26.0);
                let hot = if hl == Some(j) { hot.max(kb_a) } else { hot };
                if hot > 0.0 {
                    lp.rect_filled(er, radius(R_MD), white(HOVER * hot));
                }
                if hl == Some(j) {
                    theme::focus_ring(&lp, er.shrink(2.5), R_MD - 2.0, kb_a);
                }
                if resp.clicked() {
                    chosen = Some(j);
                }
                if resp.secondary_clicked() {
                    reset = true;
                }
                let mid = er.center().y;
                let label = theme::fit(&lp, &values[j].1, T_SM, false, er.width() - 16.0 - def_w - 40.0);
                let lr = theme::text(&lp, er.left() + 8.0, mid, Align::Min, &label, T_SM, false, white(FG));
                if Some(j) == default_at && !values[j].1.to_lowercase().starts_with("default") {
                    theme::text(&lp, lr.right() + 8.0, mid, Align::Min, "Default", T_SM, false, white(FG_TERTIARY));
                }
                if j == at {
                    theme::glyph(&lp, Glyph::Check, pos2(er.right() - 15.0, mid), 13.0, white(FG), icons);
                }
            }
            if max_scroll > 0.0 {
                let th = (inner.height() * vis_h / list_h).max(24.0);
                let ty = inner.top() + (inner.height() - th) * (scroll / max_scroll);
                p.rect_filled(Rect::from_min_max(pos2(r.right() - 7.0, ty), pos2(r.right() - 3.0, ty + th)), radius(2.0), white(0.18));
            }
        });
        self.hits.extend(hits);
        if let Some(j) = chosen {
            acts.push(Act::Choose(item, j));
            return;
        }
        if reset {
            acts.push(Act::Reset(item));
            acts.push(Act::ClosePopup);
            return;
        }
        // A press anywhere else closes it.
        let (pressed, ptr) = ctx.input(|i| (i.pointer.any_pressed(), i.pointer.interact_pos()));
        if let Some(q) = ptr {
            if pressed && !rect.contains(q) && !anchor.contains(q) && now > opened + 0.05 {
                acts.push(Act::ClosePopup);
            }
        }
    }

    // ---- the tooltip ----------------------------------------------------------------------------------------------

    fn tooltip(&mut self, ctx: &egui::Context, now: f64) {
        let pressed = ctx.input(|i| i.pointer.any_down());
        match self.tip_want.take() {
            Some((id, text, anchor, delay)) if !pressed => {
                let keep = self.tip.as_ref().is_some_and(|t| t.id == id);
                if keep {
                    if let Some(t) = &mut self.tip {
                        t.text = text;
                        t.anchor = anchor;
                    }
                } else {
                    self.tip = Some(Tip { id, text, anchor, since: now, delay });
                }
            }
            _ => self.tip = None,
        }
        let Some(tip) = &self.tip else { return };
        let shown_at = tip.since + tip.delay;
        if now < shown_at {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(shown_at - now + 0.01));
            return;
        }
        let a = ease_out(((now - shown_at) / 0.14) as f32);
        if a < 1.0 {
            ctx.request_repaint();
        }
        let mp = ctx.layer_painter(egui::LayerId::new(Order::Tooltip, Id::unique("tip")));
        let max_w = 380.0;
        let g = theme::wrapped(&mp, &tip.text, T_SM, white(0.92), max_w, 18.0);
        let size = g.size() + vec2(16.0, 10.0);
        let screen = ctx.content_rect();
        let mut pos = pos2(tip.anchor.left(), tip.anchor.bottom() + 4.0);
        if pos.y + size.y > screen.bottom() - 8.0 {
            pos.y = tip.anchor.top() - 4.0 - size.y;
        }
        pos.x = pos.x.min(screen.right() - 8.0 - size.x).max(screen.left() + 8.0);
        pos.y += (1.0 - a) * 3.0;
        let r = Rect::from_min_size(pos, size);
        let mut p = mp.clone();
        p.multiply_opacity(a);
        theme::shadow(&p, r, R_ROW, 4.0, 12.0, 0.35);
        theme::panel(&p, r, R_ROW, col(MENU, 1.0), BORDER);
        p.galley(r.min + vec2(8.0, 5.0), g, white(0.92));
    }

    // ---- the toast: what happened last (a note of the launcher's) -----------------------------------------------

    fn toast(&mut self, ctx: &egui::Context, now: f64) {
        let Some((text, tone, at)) = &self.l.note else { return };
        let age = at.elapsed().as_secs_f64();
        if age >= TOAST_TIME {
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_secs_f64((TOAST_TIME - age).min(0.05).max(0.016)));
        let _ = now;
        let a_in = ease_out((age / 0.22) as f32);
        let a_out = ((TOAST_TIME - age) / 0.3).clamp(0.0, 1.0) as f32;
        let a = a_in * a_out;
        let m = self.main_rect;
        let p0 = ctx.layer_painter(egui::LayerId::new(Order::Foreground, Id::unique("toast")));
        let room = (m.width() - 80.0).min(560.0);
        let text = theme::fit(&p0, text, T_SM, false, room - 44.0);
        let w = theme::measure(&p0, &text, T_SM, false) + 44.0 + 16.0;
        let h = 40.0;
        let r = Rect::from_min_size(pos2((m.center().x - w * 0.5).round(), m.bottom() - 24.0 - h + (1.0 - a_in) * 12.0), vec2(w, h));
        let mut p = p0.clone();
        p.multiply_opacity(a);
        theme::shadow(&p, r, R_XL, 6.0, 20.0, 0.45);
        theme::panel(&p, r, R_XL, col(ELEVATED, 0.98), BORDER);
        let (glyph, ink) = match tone {
            Tone::Fixed => (Glyph::Warning, col(WARNING, 1.0)),
            Tone::Now => (Glyph::Check, col(SUCCESS, 1.0)),
            Tone::Later => (Glyph::Info, col(WARNING, 0.9)),
            Tone::Dim => (Glyph::Info, white(FG_SECONDARY)),
        };
        theme::glyph(&p, glyph, pos2(r.left() + 22.0, r.center().y), 14.0, ink, self.icons);
        theme::text(&p, r.left() + 38.0, r.center().y, Align::Min, &text, T_SM, false, white(0.92));
    }

    // ---- pictures ---------------------------------------------------------------------------------------------

    fn shots_step(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        let Some(shots) = &mut self.shots else { return };
        ctx.request_repaint();
        match shots.phase {
            Phase::Start => {
                let step = &mut shots.steps[shots.at];
                let page = step.page;
                let mut frames: VecDeque<Vec<Input>> = std::mem::take(&mut step.frames).into();
                frames.push_front(vec![Input::Gone]);
                self.inject = frames;
                shots.phase = Phase::Delay(now + 0.5);
                if let Some(p) = page {
                    self.popup = None;
                    self.set_page(p, now);
                }
            }
            Phase::Delay(until) => {
                if now >= until {
                    shots.phase = Phase::Input;
                }
            }
            Phase::Input => {
                if self.inject.is_empty() {
                    shots.phase = Phase::Settle(now + 1.0);
                }
            }
            Phase::Settle(until) => {
                if now >= until {
                    let tx = shots.tx.clone();
                    let c = ctx.clone();
                    ctx.request_screenshot(move |img| {
                        let _ = tx.send(img);
                        c.request_repaint();
                    });
                    shots.phase = Phase::Wait(now);
                }
            }
            Phase::Wait(since) => {
                if let Ok(img) = shots.rx.try_recv() {
                    let [w, h] = img.resolution();
                    let bytes: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_array()).collect();
                    let path = shots.dir.join(format!("{}-{}.png", shots.stem, shots.steps[shots.at].name));
                    if shots.screen {
                        let (maxed, inner) = ctx.input(|i| (i.viewport().maximized, i.viewport().inner_rect));
                        println!("{}: maximized {:?}, inner {:?}, {w}x{h} pixels", shots.steps[shots.at].name, maxed, inner);
                    }
                    match crate::png::write(&path, w as u32, h as u32, &bytes) {
                        Ok(()) => shots.saved.push(path),
                        Err(e) => shots.failed = Some(format!("{}: {e}", path.display())),
                    }
                    shots.at += 1;
                    if shots.at >= shots.steps.len() || shots.failed.is_some() {
                        self.exit_code.store(if shots.failed.is_some() { 1 } else { 0 }, AtomicOrdering::SeqCst);
                        ctx.send_viewport_cmd(ViewportCommand::Close);
                    } else {
                        shots.phase = Phase::Start;
                    }
                } else if now - since > 6.0 {
                    shots.failed = Some("no picture came back from the window within 6 s".into());
                    self.exit_code.store(1, AtomicOrdering::SeqCst);
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                }
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.l.poll();
        if self.l.minimise {
            self.l.minimise = false;
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }
        if self.l.restore {
            self.l.restore = false;
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.frame(ui);
        let ctx = ui.ctx().clone();
        self.shots_step(&ctx);
        if let Some(dir) = self.check.take() {
            let code = self.feature_checks(&ctx, &dir);
            self.exit_code.store(code, AtomicOrdering::SeqCst);
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    /// The pictures' run: the step's pointer events, aimed at where the last frame drew their targets.
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        self.inject(ctx, raw);
        // The pointer in use hides the keyboard's ring.
        if raw.events.iter().any(|e| matches!(e, egui::Event::PointerMoved(_) | egui::Event::PointerButton { .. } | egui::Event::MouseWheel { .. })) {
            self.kb_show = false;
        }
        // The keys are the launcher's own (`keys`): egui gets none, so none moves egui's focus, clicks by Enter or
        // zooms by its own Ctrl+Plus.
        let mut got = Vec::new();
        if self.typing.is_some() {
            for e in &raw.events {
                if let egui::Event::Key { key, pressed: true, .. } = e {
                    match key {
                        egui::Key::Enter => self.typing_done = Some(true),
                        egui::Key::Escape => self.typing_done = Some(false),
                        _ => {}
                    }
                }
            }
            raw.events.retain(|e| !matches!(e, egui::Event::Key { key: egui::Key::Enter | egui::Key::Escape | egui::Key::Tab, .. }));
            return;
        }
        raw.events.retain(|e| match e {
            egui::Event::Key { key, pressed, modifiers, .. } => {
                if *pressed {
                    got.push((*key, modifiers.shift, modifiers.ctrl || modifiers.command));
                }
                false
            }
            egui::Event::Text(_) => false,
            _ => true,
        });
        self.keys.extend(got);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        if self.backdrop {
            return [0.0; 4];
        }
        [SIDEBAR[0] as f32 / 255.0, SIDEBAR[1] as f32 / 255.0, SIDEBAR[2] as f32 / 255.0, 1.0]
    }
}

impl App {
    /// The pictures' run: the step's pointer events and keys, aimed at where the last frame drew their targets.
    fn inject(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let Some(shots) = &mut self.shots else { return };
        if !matches!(shots.phase, Phase::Input) {
            return;
        }
        let Some(frame) = self.inject.pop_front() else { return };
        for input in frame {
            let at = |t: Target| self.hits.iter().rev().find(|h| h.0 == t).map(|h| h.1.center());
            let target = match input {
                Input::Gone => {
                    raw.events.push(egui::Event::PointerGone);
                    continue;
                }
                Input::Idle => continue,
                Input::Key(key, shift, ctrl) => {
                    let modifiers = egui::Modifiers { shift, ctrl, command: ctrl, ..Default::default() };
                    for pressed in [true, false] {
                        raw.events.push(egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers });
                    }
                    continue;
                }
                Input::Size(w, h) => {
                    ctx.send_viewport_cmd(ViewportCommand::InnerSize(vec2(w, h)));
                    continue;
                }
                Input::Move(t) | Input::Press(t, _, _) | Input::Wheel(t, _) => t,
            };
            let Some(pos) = at(target) else {
                shots.failed = Some(format!("{}: {target:?} was not drawn", shots.steps[shots.at].name));
                self.exit_code.store(1, AtomicOrdering::SeqCst);
                self.inject.clear();
                ctx.send_viewport_cmd(ViewportCommand::Close);
                return;
            };
            raw.events.push(match input {
                Input::Move(_) => egui::Event::PointerMoved(pos),
                Input::Press(_, secondary, pressed) => egui::Event::PointerButton {
                    pos,
                    button: if secondary { egui::PointerButton::Secondary } else { egui::PointerButton::Primary },
                    pressed,
                    modifiers: Default::default(),
                },
                Input::Wheel(_, lines) => egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Line,
                    delta: vec2(0.0, lines),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Wheel,
                    modifiers: Default::default(),
                },
                Input::Gone | Input::Idle | Input::Key(..) | Input::Size(..) => egui::Event::PointerGone,
            });
        }
    }
}

// ---- helpers ----------------------------------------------------------------------------------------------------

/// The wheel's turn this frame in points (down is negative, as egui gives it); a line is 48 points.
fn wheel_points(ctx: &egui::Context) -> f32 {
    ctx.input(|i| {
        i.events
            .iter()
            .map(|e| match e {
                egui::Event::MouseWheel { unit, delta, .. } => match unit {
                    egui::MouseWheelUnit::Line => delta.y * 48.0,
                    egui::MouseWheelUnit::Point => delta.y,
                    egui::MouseWheelUnit::Page => delta.y * 400.0,
                },
                _ => 0.0,
            })
            .sum()
    })
}

fn segments_width(p: &Painter, labels: &[String]) -> f32 {
    labels.iter().map(|l| theme::measure(p, l, T_SM, false) + 22.0).sum::<f32>() + 4.0
}


/// `a` toward `b` by `t` (0..1), unmultiplied.
fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let [ar, ag, ab, aa] = a.to_srgba_unmultiplied();
    let [br, bg, bb, ba] = b.to_srgba_unmultiplied();
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(m(ar, br), m(ag, bg), m(ab, bb), m(aa, ba))
}

/// The help's first sentence (up to its first full stop and space).
fn first_sentence(s: &str) -> String {
    let s = s.trim();
    match s.find(". ") {
        Some(i) => s[..=i].to_owned(),
        None => s.to_owned(),
    }
}

/// "RAY TRACING" as "Ray tracing"; a short name of capitals stays as it is.
fn title_case(t: &str) -> String {
    if t.len() <= 3 || !t.is_ascii() {
        return t.to_owned();
    }
    let mut first = true;
    t.chars()
        .map(|c| {
            let o = if first { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() };
            first = false;
            o
        })
        .collect()
}

/// A preset's first comment, without "Launcher preset 'X'" in front.
fn clean_blurb(b: Option<String>, name: &str) -> String {
    let Some(b) = b else { return format!("presets\\{name}.ini") };
    let mut s = b.as_str();
    if let Some(rest) = s.strip_prefix("Launcher preset '") {
        s = rest.split_once('\'').map_or(rest, |x| x.1);
    }
    let s = s.trim().trim_start_matches(':').trim();
    let s = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')).unwrap_or(s);
    if s.is_empty() { format!("presets\\{name}.ini") } else { crate::launcher::capital(s) }
}

/// How long ago `t` was, in words.
fn ago(t: std::time::SystemTime) -> String {
    let s = t.elapsed().map_or(0, |d| d.as_secs());
    match s {
        0..=59 => "just now".into(),
        60..=3599 => format!("{} min ago", s / 60),
        3600..=86_399 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86_400),
    }
}

