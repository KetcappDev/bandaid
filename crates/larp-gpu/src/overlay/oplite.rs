//! `LARP_OPLITE_UI=1` (off by default): the oplite on-screen interface in
//! place of the default look. The settings menu (F10) is drawn in the
//! oplite look ([`menu_look`]: smooth Windows text, rounded shapes, an
//! accent bar before the title and the page's header, the tabs as pills,
//! values in pills, the selected setting's description on a card), and so
//! is the pipelines' progress at the top; the performance panel in the
//! corner is the oplite ([`perf`]), which F9 steps through full, compact
//! and off. The menu's colour, its background (a colour, or the player's
//! own picture) and how solid the panels are come from the menu
//! (`larp_hle`'s `settings::oplite`, through [`set_theme`] and
//! [`set_background_file`]).
//! The menu and the panels are dragged with the left button while the
//! pointer shows ([`poll_mouse`]); where they were put is kept for the next
//! start (`oplite-panels.txt` beside the layer's other data).
//!
//! Each panel is a painted picture
//! (`super::show_painted`, `super::show_painted_in_corner`) whose alpha is
//! the panels' opacity, blended over the frame by the overlay's own pass
//! (`super::blend`); the menu and the performance panel are drawn and put
//! into their upload buffers ahead, on threads of their own
//! (`super::copy::prepare`), so the present only blends them.
//!
//! With the switch unset nothing here runs: each hook in the rest of the
//! tree asks [`on`] (a `OnceLock`) first and goes on as before.

mod draw;
mod menu_look;
pub mod perf;
mod picture;
mod smooth;

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use super::{Painter, Panel, Place, SLOTS, Tone};

/// Whether `LARP_OPLITE_UI=1` is set (read once). Every entry of this module from the rest of the tree asks this
/// first.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_OPLITE_UI").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(
                "overlay: the oplite interface in place of the default one (LARP_OPLITE_UI=1): its F10 menu look, its F9 panel, \
                 its colours, opacity and background, panels dragged with the mouse"
            );
        }
        on
    })
}

/// What the panels call this look.
const NAME: &str = "Bandaid";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// ---------------------------------------------------------------- theme

/// The picked background and colour, as indices into [`BACKGROUNDS`] and
/// [`ACCENTS`]; the menu, the top's panel and F9 are all painted with them.
static THEME: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// dark, black, navy, purple, green, red, gray.
const BACKGROUNDS: [[u8; 3]; 7] =
    [[15, 16, 21], [0, 0, 0], [10, 18, 40], [24, 12, 36], [10, 26, 18], [34, 10, 14], [36, 38, 42]];
/// Magenta (the oplite), blue, cyan, green, red, orange, purple,
/// white.
const ACCENTS: [[u8; 3]; 8] = [
    [224, 22, 128], [40, 120, 240], [0, 180, 200], [40, 180, 90],
    [220, 50, 50], [240, 130, 20], [150, 80, 230], [190, 195, 205],
];

/// The background choice that is the player's own picture.
pub const PICTURE: usize = BACKGROUNDS.len();

/// [`set_theme`]'s choices: the background, the colour, how solid the panels are, the F9 panel's size.
pub const BACKGROUND: usize = 0;
pub const COLOUR: usize = 1;
pub const OPACITY_CHOICE: usize = 2;
pub const PANEL_SIZE_CHOICE: usize = 3;

/// The F9 panel's size: 0 medium, 1 small, 2 large.
static PANEL_SIZE: AtomicUsize = AtomicUsize::new(0);
/// How solid the panels are, in percent.
static OPACITY: AtomicU32 = AtomicU32::new(100);
/// That picture, while it is the choice; read again each time it is chosen.
static IMAGE: Mutex<Option<picture::Image>> = Mutex::new(None);

/// The F9 panel's size picked in the menu, as a factor of its medium size.
fn panel_size_factor() -> f32 {
    match PANEL_SIZE.load(Ordering::Relaxed) {
        1 => 0.85,
        2 => 1.25,
        _ => 1.0,
    }
}

/// Sets the background ([`BACKGROUND`]: 0 to 6 a colour, [`PICTURE`] the player's picture), the colour
/// ([`COLOUR`]), how solid the panels are ([`OPACITY_CHOICE`]: 0 solid, each step after it a tenth more of the game
/// through them, to 6) or the F9 panel's size ([`PANEL_SIZE_CHOICE`]: 0 medium, 1 small, 2 large). (The
/// picture is read on a thread of its own, and the menu drawn again with it; the settings menu opens the file
/// window itself, [`set_background_file`].)
pub fn set_theme(which: usize, index: usize) {
    if which == PANEL_SIZE_CHOICE {
        PANEL_SIZE.store(index.min(2), Ordering::Relaxed);
        return;
    }
    if which == OPACITY_CHOICE {
        OPACITY.store(100 - 10 * index.min(6) as u32, Ordering::Relaxed);
        return;
    }
    let Some(slot) = THEME.get(which) else { return };
    let index = index.min(if which == BACKGROUND { PICTURE } else { ACCENTS.len() - 1 });
    if slot.swap(index, Ordering::Relaxed) == index || which != BACKGROUND {
        return;
    }
    if index == PICTURE {
        load_picture();
    } else {
        *lock(&IMAGE) = None;
    }
}

/// Port: the player's picture is now the file at `path` (picked here's menu with the shell's Open window):
/// kept for the next starts, and read if the picture is the background.
pub fn set_background_file(path: &std::path::Path) {
    picture::keep(path);
    if picked(BACKGROUND) == PICTURE {
        load_picture();
    }
}

/// Port: the picture read on a thread of its own (the caller is the menu's input), then the menu drawn again with
/// it. A later ask's reading wins over an earlier one still running.
fn load_picture() {
    static WANTED: AtomicU64 = AtomicU64::new(0);
    let asked = WANTED.fetch_add(1, Ordering::AcqRel) + 1;
    let spawned = std::thread::Builder::new().name("larp-oplite-picture".into()).spawn(move || {
        let image = picture::load();
        if WANTED.load(Ordering::Acquire) == asked && picked(BACKGROUND) == PICTURE {
            *lock(&IMAGE) = image;
            repaint_menu();
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("menu background: not read ({e})");
    }
}

fn picked(which: usize) -> usize {
    THEME[which].load(Ordering::Relaxed)
}

/// The background, `by` steps lighter.
fn shade(by: u8) -> [u8; 3] {
    BACKGROUNDS.get(picked(BACKGROUND)).unwrap_or(&BACKGROUNDS[0]).map(|c| c.saturating_add(by))
}

fn accent() -> [u8; 3] {
    ACCENTS[picked(COLOUR).min(ACCENTS.len() - 1)]
}

fn tone(tone: Tone) -> [u8; 3] {
    match tone {
        Tone::Heading => [238, 241, 246],
        Tone::Text => [214, 220, 230],
        Tone::Dim => [150, 160, 174],
        // The picked colour, half way to white, so it reads on the background.
        Tone::Value => accent().map(|c| c / 2 + 127),
        Tone::Fixed => [228, 182, 100],
        Tone::Now => [132, 204, 148],
        Tone::Later => [212, 170, 112],
        Tone::Rgb(colour) => colour,
    }
}

/// The player's picture, while it is the background, laid under `pixels`
/// (`width` x `height`, filled with the background).
fn picture_under(pixels: &mut [[u8; 3]], width: u32, height: u32) {
    if let Some(image) = lock(&IMAGE).as_ref() {
        for (at, pixel) in pixels.iter_mut().enumerate() {
            let under = image.fit(at as u32 % width, at as u32 / width, width, height);
            // Low bits dropped: fewer colours for the HDR encoder to work out.
            *pixel = std::array::from_fn(|n| ((u16::from(under[n]) * 45 + u16::from(pixel[n]) * 55) / 100) as u8 & 0xFC);
        }
    }
}

/// A panel drawn: `width` x `height` pixels, RGB, rows top to bottom.
pub(super) struct Painted {
    width: u32,
    height: u32,
    pixels: Vec<[u8; 3]>,
}

/// Port: `p` with each pixel as solid as the panels are ([`OPACITY`]), for the overlay's blend.
fn with_alpha(p: Painted) -> (u32, u32, Vec<[u8; 4]>) {
    // Every panel a little see-through as our own plate is (the old ImGui drawing's `PLATE_ALPHA` 0.93, kept by `larp-egui` `scene/panel.rs`, times the
    // panel opacity chosen in the menu), with its corners rounded (a radius of 4 % of its smaller side, 6 to 20
    // pixels), edged smoothly.
    let opacity = OPACITY.load(Ordering::Relaxed).min(100) as f32 / 100.0 * PLATE_ALPHA;
    let (w, h) = (p.width as f32, p.height as f32);
    let r = (w.min(h) * 0.04).clamp(6.0, 20.0);
    let pixels = p
        .pixels
        .into_iter()
        .enumerate()
        .map(|(i, [cr, cg, cb])| {
            let (x, y) = ((i as u32 % p.width) as f32 + 0.5, (i as u32 / p.width) as f32 + 0.5);
            let qx = (x - w / 2.0).abs() - (w / 2.0 - r);
            let qy = (y - h / 2.0).abs() - (h / 2.0 - r);
            let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
            let cover = (0.5 - outside).clamp(0.0, 1.0);
            [cr, cg, cb, (opacity * cover * 255.0).round() as u8]
        })
        .collect();
    (p.width, p.height, pixels)
}

/// Our own plate's see-through (`larp-egui` `scene/panel.rs` `PLATE_ALPHA`).
const PLATE_ALPHA: f32 = 0.93;

/// Our own panels' plate (`larp-egui` `scene/panel.rs`, the old ImGui drawing's `plate`): dark, laid corner to corner, lightest at the top right and
/// darkest at the foot on the left, filled over `pixels` (`width` x `height`) as the ground of an oplite panel; a
/// chosen background picture is laid over it afterwards ([`picture_under`]).
pub(super) fn plate_under(pixels: &mut [draw::Rgb], width: u32, height: u32) {
    const TL: [f32; 3] = [17.0, 19.0, 25.0];
    const TR: [f32; 3] = [26.0, 29.0, 38.0];
    const BR: [f32; 3] = [15.0, 17.0, 22.0];
    const BL: [f32; 3] = [11.0, 12.0, 17.0];
    if width == 0 || height == 0 {
        return;
    }
    let (fw, fh) = ((width.max(2) - 1) as f32, (height.max(2) - 1) as f32);
    for (i, px) in pixels.iter_mut().enumerate() {
        let (u, v) = ((i as u32 % width) as f32 / fw, (i as u32 / width) as f32 / fh);
        for k in 0..3 {
            let top = TL[k] + (TR[k] - TL[k]) * u;
            let foot = BL[k] + (BR[k] - BL[k]) * u;
            px[k] = (top + (foot - top) * v).round() as u8;
        }
    }
}

/// The panels' scale from the output's size (`super::copy::output_scale`, as our own panels size themselves: a unit a
/// pixel at 2560 x 1440, the smaller of the width's and the height's shares), in eighths. `times` keeps the oplite own
/// sizes on a 1440-row output (its menu 1.25, its top panel 1).
pub(super) fn screen_scale(output_width: u32, output_height: u32, times: f32) -> f32 {
    ((super::copy::output_scale(output_width, output_height) * times * 8.0).round() / 8.0).clamp(0.5, 4.0)
}

// --------------------------------------------------------- the overlay's hooks

/// The back buffer the panels were last put into (`super::LAST_OUTPUT`, kept with the switch on): width, height and
/// format.
fn output() -> Option<(u32, u32, i32)> {
    let v = super::LAST_OUTPUT.load(Ordering::Relaxed);
    (v != 0).then(|| ((v & 0xFFFF) as u32, (v >> 16 & 0xFFFF) as u32, (v >> 32) as i32))
}

/// The overlay's hook (`super::copy::record`): the back buffer is another than before; the menu is drawn for it.
pub(super) fn output_changed() {
    if lock(&MENU).is_some() {
        wake_painter();
    }
}

/// The panel at `place` put into its upload buffer for the back buffer the present last had, here and now, so the
/// present only blends it.
fn prepare(place: Place) {
    let (Some(host), Some((width, height, format))) = (crate::host::host(), output()) else { return };
    super::copy::prepare(host, windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(format), width, height, place);
}

/// The overlay's hook (`super::copy`): `panel` at `place` drawn in the oplite look for an output `width` x
/// `height`, with each pixel as solid as the panels are, and how far it stands in from the output's top edge
/// (`Some(None)` when it does not fit). `None` with the switch off, and for the corner: the tree's own drawing
/// then.
pub(super) fn panel_picture(place: Place, panel: &Panel, width: u32, height: u32) -> Option<Option<(super::Picture, u32)>> {
    if !on() || place == Place::Corner {
        return None;
    }
    let menu = place == Place::Middle;
    let sheet = menu_look::adapt(panel, menu);
    let scale = if menu { menu_look::scale(&sheet, width, height) } else { menu_look::top_scale(&sheet, width, height) };
    let Some(scale) = scale else { return Some(None) };
    let inset = if menu { 0 } else { (menu_look::TOP_INSET * scale).round() as u32 };
    let (w, h, rgba) = with_alpha(menu_look::paint(&sheet, scale));
    let pixels = rgba.iter().map(|&[r, g, b, _]| [r, g, b]).collect();
    Some(Some((super::Picture { width: w, height: h, pixels, rgba: Some(rgba) }, inset)))
}

// ---------------------------------------------------------------- the menu

/// The menu's panel as last shown, and its number (one more at each show); none while it is hidden.
static MENU: Mutex<Option<(u64, Panel)>> = Mutex::new(None);
static MENU_NUMBER: AtomicU64 = AtomicU64::new(0);

/// The overlay's hook (`super::show`): the menu's `panel`, drawn in the oplite look on the painter's thread and
/// shown from then on. Before the back buffer is known it is shown at once, drawn where the present asks for it.
pub(super) fn show_menu(panel: Panel) {
    let number = MENU_NUMBER.fetch_add(1, Ordering::Relaxed) + 1;
    let mut menu = lock(&MENU);
    *menu = Some((number, panel.clone()));
    if output().is_none() {
        super::show_painted(menu_painter(panel, None));
        return;
    }
    drop(menu);
    wake_painter();
}

/// The overlay's hook (`super::hide`): the menu is hidden; a drawing under way is not shown.
pub(super) fn hide_menu() {
    *lock(&MENU) = None;
}

/// The menu drawn again as it stands (the background's picture was read).
fn repaint_menu() {
    let menu = lock(&MENU).clone();
    if let Some((_, panel)) = menu {
        show_menu(panel);
    }
}

/// The menu's `panel` as the overlay asks for it ([`Painter`]): the one drawn for the back buffer of `ready`, else
/// drawn for the one asked for.
fn menu_painter(panel: Panel, ready: Option<((u32, u32), Arc<(u32, u32, Vec<[u8; 4]>)>)>) -> Painter {
    Arc::new(move |w, h| match &ready {
        Some((at, p)) if *at == (w, h) => Some((p.0, p.1, p.2.clone())),
        _ => paint_menu(&panel, w, h),
    })
}

/// The menu's `panel` drawn for an output `width` x `height`; none if it does not fit.
fn paint_menu(panel: &Panel, width: u32, height: u32) -> Option<(u32, u32, Vec<[u8; 4]>)> {
    let sheet = menu_look::adapt(panel, true);
    let scale = menu_look::scale(&sheet, width, height)?;
    Some(with_alpha(menu_look::paint(&sheet, scale)))
}

/// The thread that draws the menu ([`paint_loop`]), started at its first show.
static PAINTER: OnceLock<std::thread::Thread> = OnceLock::new();

fn wake_painter() {
    PAINTER
        .get_or_init(|| match std::thread::Builder::new().name("larp-oplite-menu".into()).spawn(paint_loop) {
            Ok(handle) => handle.thread().clone(),
            Err(_) => std::thread::current(),
        })
        .unpark();
}

/// The painter: while the menu shows, draws it anew whenever its panel or the
/// back buffer changed since its last drawing, hands it to the overlay and
/// puts it into its upload buffer ([`prepare`]). Parked otherwise: nothing
/// runs while the menu is hidden or unchanged.
fn paint_loop() {
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    let mut done: Option<(u64, u64)> = None;
    loop {
        let menu = lock(&MENU).clone();
        let (Some((number, panel)), Some((width, height, _))) = (menu, output()) else {
            done = None;
            std::thread::park();
            continue;
        };
        let key = (number, super::LAST_OUTPUT.load(Ordering::Relaxed));
        if done == Some(key) {
            std::thread::park();
            continue;
        }
        done = Some(key);
        let ready = paint_menu(&panel, width, height).map(|p| ((width, height), Arc::new(p)));
        let shown = {
            let menu = lock(&MENU);
            let current = menu.as_ref().is_some_and(|m| m.0 == number);
            if current {
                super::show_painted(menu_painter(panel, ready));
            }
            current
        };
        if shown {
            prepare(Place::Middle);
        }
    }
}

// ---------------------------------------------------------------- dragging

/// Where the player dragged a place's panel, as a part of the room left beside it (0 the left or top edge, 1 the
/// right or bottom one), so that it stays there at any output size and panel size. `None`: where it stands by itself.
static MOVED: Mutex<[Option<[f32; 2]>; 3]> = Mutex::new([None; 3]);
/// Where each place's panel was last put: x, y, width, height, the back buffer's width and height.
static RECTS: Mutex<[Option<[u32; 6]>; 3]> = Mutex::new([None; 3]);

#[derive(Default)]
struct Drag {
    was_down: bool,
    /// The place held, and the cursor's offset into its panel (back buffer pixels).
    held: Option<(usize, [f32; 2])>,
    moved: bool,
}

static DRAG: Mutex<Drag> = Mutex::new(Drag { was_down: false, held: None, moved: false });

/// Where a panel of `size` goes on an `output`: dragged to `moved`, else `home`.
fn placed_at(moved: Option<[f32; 2]>, home: (u32, u32), size: (u32, u32), output: (u32, u32)) -> (u32, u32) {
    let Some([fx, fy]) = moved else { return home };
    let at = |f: f32, room: u32| (f.clamp(0.0, 1.0) * room as f32).round() as u32;
    (at(fx, output.0.saturating_sub(size.0)), at(fy, output.1.saturating_sub(size.1)))
}

/// The overlay's hook (`super::copy`): where the panel at `place`, of `size`, goes on an `output`, `home` where it
/// stands by itself; with the switch off, `home`.
pub(super) fn placed(place: Place, home: (u32, u32), size: (u32, u32), output: (u32, u32)) -> (u32, u32) {
    if !on() {
        return home;
    }
    kept_positions();
    let i = place as usize;
    let at = placed_at(lock(&MOVED)[i], home, size, output);
    lock(&RECTS)[i] = Some([at.0, at.1, size.0, size.1, output.0, output.1]);
    at
}

/// The mouse on the panels: the left button pressed on a shown panel drags it. `at` is the cursor in a window's
/// client area of `client` size. Returns true when a drag that moved a panel ends (time to keep [`positions`]).
fn drag(at: (i32, i32), client: (i32, i32), down: bool) -> bool {
    let mut drag = lock(&DRAG);
    let pressed = down && !drag.was_down;
    drag.was_down = down;
    if !down {
        drag.held = None;
        return std::mem::take(&mut drag.moved);
    }
    if client.0 <= 0 || client.1 <= 0 {
        return false;
    }
    let rects = *lock(&RECTS);
    let back = |r: &[u32; 6]| [at.0 as f32 * r[4] as f32 / client.0 as f32, at.1 as f32 * r[5] as f32 / client.1 as f32];
    if pressed {
        // The menu in the middle first: it is the one over the others.
        drag.held = (0..3).find_map(|i| {
            let r = rects[i].filter(|_| SLOTS[i].shown.load(Ordering::Acquire))?;
            let [x, y] = back(&r);
            let [dx, dy] = [x - r[0] as f32, y - r[1] as f32];
            ((0.0..r[2] as f32).contains(&dx) && (0.0..r[3] as f32).contains(&dy)).then_some((i, [dx, dy]))
        });
    }
    let Some((i, grip)) = drag.held else { return false };
    let Some(r) = rects[i] else { return false };
    let [x, y] = back(&r);
    let part = |to: f32, room: u32| if room == 0 { 0.0 } else { (to / room as f32).clamp(0.0, 1.0) };
    let new = [part(x - grip[0], r[4].saturating_sub(r[2])), part(y - grip[1], r[5].saturating_sub(r[3]))];
    let now = placed_at(Some(new), (0, 0), (r[2], r[3]), (r[4], r[5]));
    if now != (r[0], r[1]) {
        lock(&MOVED)[i] = Some(new);
        drag.moved = true;
    }
    false
}

/// The dragged places, a line each: the place's number and its two parts.
fn positions() -> String {
    lock(&MOVED).iter().enumerate().filter_map(|(i, m)| m.map(|[x, y]| format!("{i} {x:.4} {y:.4}\n"))).collect()
}

/// [`positions`] read back; lines that are not one are left out.
fn set_positions(text: &str) {
    let mut moved = lock(&MOVED);
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let mut next = || words.next()?.parse::<f32>().ok().filter(|v| v.is_finite());
        if let (Some(i), Some(x), Some(y)) = (next(), next(), next())
            && let Some(slot) = moved.get_mut(i as usize)
        {
            *slot = Some([x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)]);
        }
    }
}

/// Port: where the dragged places are kept: beside the layer's other data, else beside `larp.exe`. Read the first
/// time a panel is placed.
fn kept_positions() -> Option<&'static std::path::Path> {
    static KEPT: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
    KEPT.get_or_init(|| {
        let dir = std::env::var_os("LARP_DATA_DIR")
            .map(std::path::PathBuf::from)
            .or_else(|| std::env::current_exe().ok()?.parent().map(std::path::Path::to_path_buf))?;
        let path = dir.join("oplite-panels.txt");
        if let Ok(text) = std::fs::read_to_string(&path) {
            set_positions(&text);
        }
        Some(path)
    })
    .as_deref()
}

// The mouse on the panels. (Port: looked at here, at each of the title's frames, rather than at the input's poll; the
// pointer is free while the system shows it, which the layer's mouse does while the menu is open or the camera has let
// it go.)
/// The mouse on the panels, at each of the title's frames while the menu or the corner's panel shows: the left button
/// held on one drags it, while the pointer shows over the game's window. One query of the button while it is up and
/// was up; the window's queries only while it is down.
fn poll_mouse() {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, GetClientRect, GetCursorInfo, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
    };
    let any = [Place::Middle, Place::Corner].iter().any(|&p| SLOTS[p as usize].shown.load(Ordering::Acquire));
    // SAFETY: a plain query of the left button.
    let down = any && unsafe { GetAsyncKeyState(0x01) } < 0;
    if !down && !lock(&DRAG).was_down {
        return;
    }
    let mut at = POINT { x: 0, y: 0 };
    let mut client = RECT::default();
    // SAFETY: plain queries of the cursor (first: one call while the camera holds a hidden pointer), the foreground
    // window (checked to be ours) and its client area.
    let free = down
        && unsafe {
            let mut cursor = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
            GetCursorInfo(&mut cursor).is_ok() && cursor.flags.0 & CURSOR_SHOWING.0 != 0 && {
                let window = GetForegroundWindow();
                let mut pid = 0u32;
                !window.is_invalid()
                    && GetWindowThreadProcessId(window, Some(&mut pid)) != 0
                    && pid == std::process::id()
                    && GetCursorPos(&mut at).is_ok()
                    && ScreenToClient(window, &mut at).as_bool()
                    && GetClientRect(window, &mut client).is_ok()
            }
        };
    if drag((at.x, at.y), (client.right, client.bottom), free)
        && let Some(path) = kept_positions()
        && let Err(e) = std::fs::write(path, positions())
    {
        tracing::warn!(%e, "panels: their places could not be kept");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dragged_panel_stays_inside_the_output_at_any_size() {
        let size = (300, 200);
        assert_eq!(placed_at(None, (16, 16), size, (1920, 1080)), (16, 16));
        assert_eq!(placed_at(Some([1.0, 0.0]), (16, 16), size, (1920, 1080)), (1620, 0));
        assert_eq!(placed_at(Some([1.0, 1.0]), (16, 16), size, (1280, 720)), (980, 520));
        assert_eq!(placed_at(Some([2.0, -1.0]), (0, 0), size, (200, 100)), (0, 0));
    }

    #[test]
    fn positions_come_back_as_written() {
        set_positions("1 0.5000 0.2500\nnonsense\n9 1 1\n");
        assert_eq!(positions(), "1 0.5000 0.2500\n");
    }
}
