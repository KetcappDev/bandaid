//! `LARP_MENU=egui` (off by default; `imgui`, its old name, still taken) with `LARP_OVERLAY_OURS=1`: the alternative
//! performance panel in the corner drawn with egui (`larp-egui`) in the settings menu's style, in place of the text
//! panel. Not on an HDR output (the text panel stays there), nor on a back buffer of a format other than 8- or 10-bit
//! UNORM.
//!
//! (Without the oplite look the settings menu stays the text one: the egui drawing is given no menu, only the
//! corner panel. Each present while the panel shows, [`record`]
//! builds the frame and draws it into the back buffer, on the present's list.)

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::overlay as root;

/// Whether the switch is on (read once).
fn switched_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_MENU")
            .is_ok_and(|v| v.trim().eq_ignore_ascii_case("egui") || v.trim().eq_ignore_ascii_case("imgui"));
        if on {
            tracing::info!("overlay: the performance panel is drawn with egui (LARP_MENU=egui)");
        }
        on
    })
}

/// Whether the panel is to be drawn with egui now: the switch is on, the output is not HDR and the drawing did not
/// fail to start. Else the text panel (`super::super::show_in_corner`).
fn on() -> bool {
    switched_on() && !crate::hdr::hdr_active() && !FAILED.load(Ordering::Relaxed)
}

/// Whether `LARP_MENU_LOOK=oplite` is set with `LARP_MENU=egui` and `LARP_OVERLAY_OURS=1` (read once; off by default):
/// the F10 menu and the F9 panel drawn here in the oplite look ([`larp_egui::look`]), F9 stepping whole, compact and
/// off.
/// Not with `LARP_OPLITE_UI=1` (its GDI drawing of the same look).
pub(crate) fn look() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = switched_on()
            && super::on()
            && !crate::overlay::oplite::on()
            && std::env::var("LARP_MENU_LOOK").is_ok_and(|v| v.trim().eq_ignore_ascii_case("oplite"));
        if on {
            tracing::info!("overlay: the menu and the performance panel in the oplite look, drawn with egui (LARP_MENU_LOOK=oplite)");
        }
        on
    })
}

/// With the oplite look: the panel's figures made last (`super::sampler`) and the F8 window's figures while it
/// shows (`super::look::cores_frame`).
static LOOK_PERF: Mutex<Option<std::sync::Arc<larp_egui::look::Perf>>> = Mutex::new(None);
static LOOK_CORES: Mutex<Option<std::sync::Arc<larp_egui::look::Cores>>> = Mutex::new(None);

pub(crate) fn set_look_perf(perf: larp_egui::look::Perf) {
    *LOOK_PERF.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(perf));
}

/// The F8 window's figures, or none while it is hidden.
pub(crate) fn set_look_cores(cores: Option<larp_egui::look::Cores>) {
    *LOOK_CORES.lock().unwrap_or_else(|e| e.into_inner()) = cores.map(std::sync::Arc::new);
}

/// Whether the F8 window is drawn here, on a back buffer of `format`.
pub(crate) fn takes_cores(format: DXGI_FORMAT) -> bool {
    look() && on() && takes(format) && LOOK_CORES.lock().unwrap_or_else(|e| e.into_inner()).is_some()
}

// ---- the F10 menu with the oplite look ----------------------------------------------
//
// With `LARP_MENU_LOOK=oplite` the settings menu is our own egui menu (`larp-egui`
// `scene/menu.rs`, the in-game demo's panel), drawn here at each present: `larp_hle`'s settings menu gives it as a
// `MenuView` (`crate::overlay::show_menu`) in place of its text panel, and hides it with the overlay's `hide`.

/// The menu shown, made ready for the drawing; and when it was hidden, for its closing fade.
static MENU_VIEW: Mutex<Option<std::sync::Arc<larp_egui::PreparedMenu>>> = Mutex::new(None);
static MENU_HIDDEN_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// How long the menu's closing fade is drawn after it is hidden.
const MENU_FADE: std::time::Duration = std::time::Duration::from_millis(250);

/// Whether the settings menu is to be given here (`larp_hle`): the look is on and the egui drawing can draw.
pub(crate) fn menu_drawn() -> bool {
    look() && on()
}

/// The settings menu as it stands, shown from the next present.
pub(crate) fn show_view(view: &larp_egui::MenuView, keys: Option<&larp_egui::Keys>) {
    let mut view = view.clone();
    let measured = measure_vram(&mut view);
    *MENU_VIEW.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::sync::Arc::new(larp_egui::PreparedMenu::new(&view, keys)));
    *MENU_GIVEN.lock().unwrap_or_else(|e| e.into_inner()) = Some((view, keys.cloned(), std::time::Instant::now(), measured));
    *MENU_HIDDEN_AT.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The menu as last given, with when its card's memory was measured and what it measured (for [`refresh_vram`]).
#[allow(clippy::type_complexity)]
static MENU_GIVEN: Mutex<Option<(larp_egui::MenuView, Option<larp_egui::Keys>, std::time::Instant, (f32, f32))>> = Mutex::new(None);

/// The menu's video memory card (where its page has one) given the card's memory as the system counts it now: in
/// use and the budget it gives the game, and the card's own size. Megabytes measured, (0, 0) without.
fn measure_vram(view: &mut larp_egui::MenuView) -> (f32, f32) {
    let Some(card) = view.vram.as_mut() else { return (0.0, 0.0) };
    let mb = |b: u64| (b as f64 / (1024.0 * 1024.0)) as f32;
    if let Some([budget, used, ..]) = crate::host::host().and_then(|h| h.video_memory()) {
        card.budget_mb = mb(budget);
        card.used_mb = mb(used);
    }
    card.card_mb = mb(crate::heaps::dedicated());
    (card.used_mb, card.budget_mb)
}

/// While the menu stands open, its card's figures measured again each second; the menu made anew only when they
/// moved by 16 MB or more (so a still menu is not drawn again for nothing).
fn refresh_vram() {
    let mut given = MENU_GIVEN.lock().unwrap_or_else(|e| e.into_inner());
    let Some((view, keys, at, last)) = given.as_mut() else { return };
    if view.vram.is_none() || at.elapsed() < std::time::Duration::from_secs(1) {
        return;
    }
    *at = std::time::Instant::now();
    let measured = measure_vram(view);
    if (measured.0 - last.0).abs() < 16.0 && (measured.1 - last.1).abs() < 16.0 {
        return;
    }
    *last = measured;
    let mut shown = MENU_VIEW.lock().unwrap_or_else(|e| e.into_inner());
    if shown.is_some() {
        *shown = Some(std::sync::Arc::new(larp_egui::PreparedMenu::new(view, keys.as_ref())));
    }
}

/// The settings menu hidden: it fades out over the next presents.
pub(crate) fn hide_view() {
    *MENU_GIVEN.lock().unwrap_or_else(|e| e.into_inner()) = None;
    if MENU_VIEW.lock().unwrap_or_else(|e| e.into_inner()).take().is_some() {
        *MENU_HIDDEN_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    }
}

/// Whether the menu (or its fade) is drawn here, on a back buffer of `format`.
fn takes_menu(format: DXGI_FORMAT) -> bool {
    look()
        && on()
        && takes(format)
        && (MENU_VIEW.lock().unwrap_or_else(|e| e.into_inner()).is_some()
            || MENU_HIDDEN_AT.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < MENU_FADE))
}

/// With the oplite look, the pipelines' progress at the top (`crate::pipeline`'s panel at the
/// top, `root::Place::Top`) drawn here as a pill: whether it is, on a back buffer of `format`.
pub(crate) fn takes_top(format: DXGI_FORMAT) -> bool {
    look()
        && on()
        && takes(format)
        && root::SLOTS[root::Place::Top as usize].shown.load(Ordering::Acquire)
        && matches!(
            root::SLOTS[root::Place::Top as usize].panel.lock().unwrap_or_else(|e| e.into_inner()).as_ref(),
            Some((_, root::Content::Panel(_)))
        )
}

/// The top's panel (the pipelines' progress: its title and count, its meter) as the pill's: its words, the count and
/// the part done.
fn top_view() -> Option<larp_egui::look::Top> {
    let slot = root::SLOTS[root::Place::Top as usize].panel.lock().unwrap_or_else(|e| e.into_inner());
    let root::Content::Panel(panel) = &slot.as_ref()?.1 else { return None };
    let words = panel.rows.first()?;
    let title = words.spans.first().map(|s| s.text.trim().to_owned()).unwrap_or_default();
    let count = words.spans.get(1).map(|s| s.text.trim().to_owned()).unwrap_or_default();
    let part = panel.rows.iter().find_map(|r| match &r.band {
        root::Band::Meter { parts, .. } => Some(parts.iter().map(|p| f32::from(p.0)).sum::<f32>() / f32::from(u16::MAX)),
        _ => None,
    });
    Some(larp_egui::look::Top { title, count, part: part.unwrap_or(0.0) })
}

/// The drawing could not start (no font, no device objects): the text panel from then on.
static FAILED: AtomicBool = AtomicBool::new(false);
static UI: Mutex<Option<larp_egui::Ui>> = Mutex::new(None);

/// Whether the drawing takes a back buffer of `format`: 8- or 10-bit UNORM, not HDR.
fn takes(format: DXGI_FORMAT) -> bool {
    matches!(format, DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM)
        && !crate::hdr::hdr_active()
}

/// Whether the performance panel in the corner is drawn here, in the menu's style, on a back buffer of `format`
/// (and not as the text panel, `super::super::copy`). (Port: `LARP_OVERLAY_OURS=1` asked first.)
pub(crate) fn takes_corner(format: DXGI_FORMAT) -> bool {
    // `LARP_OPLITE_UI=1`: the corner is its panel's then, `crate::overlay::oplite`.
    super::on() && !crate::overlay::oplite::on() && on() && takes(format) && root::SLOTS[root::Place::Corner as usize].shown.load(Ordering::Acquire)
}

/// Whether a present of `format` is to call [`record`]. (Port: the corner panel only; the layer's settings menu is
/// not drawn here.)
pub(crate) fn drawing(format: DXGI_FORMAT) -> bool {
    // (Port check: each change of the gate's parts is written once, to see where the panel stops.)
    if super::on() {
        let bits = u32::from(on())
            | u32::from(takes(format)) << 1
            | u32::from(root::SLOTS[root::Place::Corner as usize].shown.load(Ordering::Acquire)) << 2
            | u32::from(crate::hdr::hdr_active()) << 3
            | u32::from(root::shown()) << 4;
        static LAST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);
        if LAST.swap(bits, Ordering::Relaxed) != bits {
            tracing::info!(
                egui = on(),
                format_takes = takes(format),
                format = format.0,
                corner_shown = bits & 4 != 0,
                hdr = bits & 8 != 0,
                any_shown = bits & 16 != 0,
                "overlay (ours): the present's panel gate"
            );
        }
    }
    // With the oplite look the settings menu, the F8 window and the pipelines' pill are drawn here
    // too.
    takes_corner(format) || takes_menu(format) || takes_cores(format) || takes_top(format)
}

/// Frames the drawing's buffers are kept for: more than the presents in flight, frame generation's included.
const FRAMES: u32 = 16;

/// Draws the panel into `back` (`width` x `height` of `format`), on `list`. `back` is in the copy-destination state
/// before and after.
pub(crate) fn record(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    back: &ID3D12Resource,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
) {
    if !takes(format) {
        return;
    }
    let _zone = larp_tracy::zone!("overlay: egui menu");
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_secs_f64();
    let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
    if ui.is_none() {
        // SAFETY: the host's device, which lives as long as the process.
        *ui = unsafe { larp_egui::Ui::new(device.as_raw(), FRAMES) };
        if ui.is_none() {
            tracing::warn!("overlay: the egui drawing could not start; the text panel is shown");
            FAILED.store(true, Ordering::Relaxed);
            return;
        }
    }
    let Some(ui) = ui.as_mut() else { return };
    let (framed, has_corner) = if look() {
        // The F9 panel in its look, at its size times the output's scale (1 on a 2560 x 1440 output,
        // `copy::output_scale`) times the panel size picked in the menu (`panel_scale`), in its corner as our own
        // panel stands. (the F8 window in the other corner of the same edge, not over the F9 panel; the settings menu
        // our own in the oplite colours, at the output's scale; the pipelines' pill at the top.)
        if takes_menu(format) {
            refresh_vram();
        }
        let menu = if takes_menu(format) { MENU_VIEW.lock().unwrap_or_else(|e| e.into_inner()).clone() } else { None };
        let perf = if takes_corner(format) { LOOK_PERF.lock().unwrap_or_else(|e| e.into_inner()).clone() } else { None };
        let cores = LOOK_CORES.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let top = if takes_top(format) { top_view() } else { None };
        let (right, bottom) = crate::overlay::panels::sides();
        let place = larp_egui::look::Place {
            // Our own menu's scale (the output's).
            menu_scale: root::copy::menu_scale(width, height),
            panel_scale: root::copy::menu_scale(width, height) * crate::overlay::panels::scale(),
            // As far from the output's edges as our own corner panel stands, `corner`.
            margin: (root::copy::CORNER_INSET as f32 * root::copy::corner_scale(width, height)).round(),
            right: i32::from(right),
            bottom: i32::from(bottom),
            cores_right: i32::from(!right),
            cores_bottom: i32::from(bottom),
            // The panels' ground: the colour and the opacity picked in the menu.
            ground: larp_egui::look::ground_of(crate::overlay::panels::colour_key()),
            opacity: crate::overlay::panels::opacity(),
        };
        strips_frame(MENU_VIEW.lock().unwrap_or_else(|e| e.into_inner()).is_some(), width, height);
        let fading = MENU_HIDDEN_AT.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|t| t.elapsed() < MENU_FADE);
        let framed = (menu.is_some() || fading || perf.is_some() || cores.is_some() || top.is_some())
            && ui.frame_look(menu.as_deref(), perf.as_deref(), cores.as_deref(), top.as_ref(), &place, width, height, now, format.0 as u32);
        (framed, perf.is_some())
    } else {
        let corner = if takes_corner(format) { corner(width, height) } else { None };
        (ui.frame(None, corner.as_ref(), width, height, root::copy::menu_scale(width, height), now, format.0 as u32), corner.is_some())
    };
    {
        let bits = u32::from(has_corner) | u32::from(framed) << 1;
        static LAST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);
        if LAST.swap(bits, Ordering::Relaxed) != bits {
            tracing::info!(corner = has_corner, framed, width, height, "overlay (ours): the egui panel's frame");
        }
    }
    if !framed {
        return;
    }
    let to = |from, next| {
        // SAFETY: the present's list, open; the back buffer it draws into.
        unsafe { list.ResourceBarrier(&[crate::host::transition(back, from, next)]) };
    };
    to(D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET);
    // SAFETY: the list is open; the back buffer is in the render-target state, of the frame's size and format.
    unsafe { ui.record(list.as_raw(), back.as_raw()) };
    to(D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_DEST);
}

/// `LARP_PANEL_FONT`: the corner panel's text in a font with letters all as wide (the default: Cascadia Mono, else
/// Consolas), with `pixel` in the overlay's own pixel font, or with `ui` in the menu's font; read once.
fn panel_font() -> PanelFont {
    static FONT: std::sync::OnceLock<PanelFont> = std::sync::OnceLock::new();
    *FONT.get_or_init(|| match std::env::var("LARP_PANEL_FONT").unwrap_or_default().trim() {
        "pixel" => PanelFont::Pixel,
        "ui" => PanelFont::Ui,
        _ => PanelFont::Mono,
    })
}

#[derive(Clone, Copy, PartialEq)]
enum PanelFont {
    Mono,
    Pixel,
    Ui,
}

/// `LARP_PANEL_COLOURS`: the corner panel in the overlay's own colours (the default: each memory pool in its own
/// colour, the text white, the frame bars orange), with `blue` the values and the frame bars blue as the overlay's
/// own panel draws them, or with `series` in the menu's white, blue and pink; read once.
fn colours() -> Colours {
    static COLOURS: std::sync::OnceLock<Colours> = std::sync::OnceLock::new();
    *COLOURS.get_or_init(|| match std::env::var("LARP_PANEL_COLOURS").unwrap_or_default().trim() {
        "series" => Colours::Series,
        "blue" => Colours::Blue,
        _ => Colours::Orange,
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Colours {
    Orange,
    Blue,
    Series,
}

fn classic_colours() -> bool {
    colours() != Colours::Series
}

/// A tone in the orange colours: headings, text and values white, labels (and a value of less note, as the longest
/// frame's) a light grey, what is late or fixed pink-red; the rest as the overlay's own.
fn orange(tone: root::Tone) -> [u8; 3] {
    use root::Tone as T;
    match tone {
        T::Heading | T::Text | T::Value | T::Now => [238, 238, 242],
        T::Dim => [0xb8, 0xb5, 0xb9],
        T::Fixed | T::Later => [255, 104, 136],
        t => root::tone(t),
    }
}

/// Capitals' heights before scaling: a plain row's text and a head row's first span (the frame rate).
const BODY_CAP: f32 = 13.0;
const HEAD_CAP: f32 = 26.0;

/// `[r, g, b]` as the drawing's colour, opaque.
fn rgba([r, g, b]: [u8; 3]) -> u32 {
    u32::from(r) | u32::from(g) << 8 | u32::from(b) << 16 | 0xFF << 24
}

/// `[r, g, b]` at `a` (0..255) of opacity.
fn rgba_at([r, g, b]: [u8; 3], a: u8) -> u32 {
    rgba([r, g, b]) & 0x00FF_FFFF | u32::from(a) << 24
}

/// The panel's colours on the menu's plate: white, the values' blue and the series' pink.
const WHITE: [u8; 3] = [255, 255, 255];
const BLUE: [u8; 3] = [146, 210, 255];
const PINK: [u8; 3] = [252, 138, 179];
/// The dark rim of a meter and its knob.
const RIM: u32 = 0xff16_0c18;

/// A span's or a bar's tone in those colours: headings and text white, labels a dimmer white, values blue, what
/// is fixed, late or a hitch pink; a colour of its own (the memory pools', the generated rate's) through `own`.
fn ink(tone: root::Tone, own: &mut impl FnMut([u8; 3]) -> u32) -> u32 {
    use root::Tone as T;
    match tone {
        T::Heading | T::Text => rgba(WHITE),
        T::Dim => rgba_at(WHITE, 165),
        T::Value | T::Now => rgba(BLUE),
        T::Fixed | T::Later => rgba(PINK),
        T::Rgb(c) => own(c),
    }
}

/// A tone's colour: the overlay's own ([`root::tone`]) with `classic`, else the menu's ([`ink`]).
fn paint(classic: bool, tone: root::Tone, own: &mut impl FnMut([u8; 3]) -> u32) -> u32 {
    match colours() {
        _ if !classic => ink(tone, own),
        Colours::Orange => rgba(orange(tone)),
        _ => rgba(root::tone(tone)),
    }
}

/// A frame bar's colour: in the orange colours the overlay's own (larp's blue bars, a hitch amber), else as
/// [`paint`].
fn bar_paint(classic: bool, tone: root::Tone, own: &mut impl FnMut([u8; 3]) -> u32) -> u32 {
    match colours() {
        Colours::Orange => rgba(root::tone(tone)),
        _ => paint(classic, tone, own),
    }
}

/// The performance panel in the corner laid out for an output of `width` x `height`: where the text panel would be
/// at its size before scaling ([`root::Look::corner`] at 1, [`root::size`], the corner's inset), its bands where it has them
/// and its spans on its grid, the values against its right edge; `None` if it does not fit or none shows.
pub(super) fn corner(width: u32, height: u32) -> Option<larp_egui::PanelView> {
    use root::{Band, CELL_W, GLYPH_H, Look, copy, row_height, size, top};
    use larp_egui::{Align, Font, PanelRect, PanelText, PanelView};
    let slot = root::SLOTS[root::Place::Corner as usize].panel.lock().unwrap_or_else(|e| e.into_inner());
    // (Port: the layer's corner holds a text panel or a painted picture; only a text panel is drawn here.)
    let panel = match slot.as_ref()? {
        (_, root::Content::Panel(panel)) => panel,
        _ => return None,
    };
    // The text panel's size: scaled with the output as it is ([`copy::corner_scale`]), each edge and each text's
    // place on a whole pixel. With the overlay's own pixel font (the default) each glyph starts on a whole pixel and
    // each of its output pixels is lit whole or not at all, by whether the glyph covers half of it: sharp at any
    // scale (smoothing the coverage at 3/4 blurred it), the glyph as it is at a whole scale. With
    // `LARP_PANEL_FONT=ui` the text is the menu's font, its capitals' height on a whole pixel.
    let own_font = panel_font() == PanelFont::Pixel;
    let mono = panel_font() == PanelFont::Mono;
    let mut look = Look::corner(copy::corner_scale(width, height));
    let (w, h) = size(panel, &look);
    // (A panel larger than the output at its scale is drawn smaller to fit, not dropped: dropped, the panel would
    // vanish after its first frame. Its size is written at each change.)
    let fits = |look: &Look| look.px(w + 2 * copy::CORNER_INSET) <= width && look.px(h + 2 * copy::CORNER_INSET) <= height;
    if !fits(&look) {
        let wanted = look.scale;
        while !fits(&look) && look.scale > 0.25 {
            look = Look::corner(look.scale - 0.125);
        }
        static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let key = u64::from(w) << 32 | u64::from(h);
        if LAST.swap(key, Ordering::Relaxed) != key {
            tracing::info!(
                w, h, columns = panel.columns, rows = panel.rows.len(), wanted, scale = look.scale, width, height,
                "overlay (ours): the panel is larger than the output at its scale; drawn smaller"
            );
        }
        if !fits(&look) {
            return None;
        }
    }
    let s = look.scale;
    let inset = (copy::CORNER_INSET as f32 * s).round();
    let x = |v: f32| (inset + v * s).round();
    let y = |v: f32| (inset + v * s).round();
    let mut view = PanelView { x0: x(0.0), y0: y(0.0), x1: x(w as f32), y1: y(h as f32), ..PanelView::default() };
    // The memory pools' colours (and the generated rate's), each new one the next of pink, blue and white, then
    // the same dimmer: the pools' bar and their rows (largest first in both) agree. The pools' remainder and the
    // heaps' free space stay dim.
    // With the overlay's own colours (`colours`: orange, the default, or blue) every pool's colour is the panel's own.
    let classic = classic_colours();
    let mut seen: Vec<([u8; 3], u32)> = Vec::new();
    let mut own = move |c: [u8; 3]| {
        if classic {
            return rgba(c);
        }
        if let Some(&(_, v)) = seen.iter().find(|(k, _)| *k == c) {
            return v;
        }
        let n = seen.iter().filter(|(_, v)| *v >> 24 != 70).count();
        let dim = c[0].abs_diff(c[2]) < 60 && c[1].abs_diff(c[2]) < 60;
        let v = if dim { rgba_at(WHITE, 70) } else { rgba_at([PINK, BLUE, WHITE][n % 3], if n < 3 { 255 } else { 150 }) };
        seen.push((c, v));
        v
    };
    let track = rgba_at(WHITE, 40);
    // The settings' line between rows (white at 0.09).
    let line = rgba_at(WHITE, 23);
    let mut rects: Vec<PanelRect> = Vec::new();
    // In output pixels, at least one across and high.
    let mut rect = |x0: f32, y0: f32, x1: f32, y1: f32, c: u32| {
        rects.push(PanelRect { x0, y0, x1: x1.max(x0 + 1.0), y1: y1.max(y0 + 1.0), rgba: c });
    };
    let margin = look.margin as f32;
    let (left, right) = (margin, (w - look.margin) as f32);
    let (lx, rx) = (x(left), x(right));
    let columns = u32::from(panel.columns);
    let (body_cap, head_cap) = ((BODY_CAP * s).round(), (HEAD_CAP * s).round());
    let mut texts = Vec::new();
    // Each row's top and height in whole output pixels, its height rounded once: rows of a kind are all as high,
    // and their text sits at the same place in each.
    // The orange colours: a line along the panel's top edge in larp's blue, as the frame bars.
    if colours() == Colours::Orange {
        rect(x(0.0), y(0.0), x(w as f32), y(0.0) + (2.0 * s).round().max(2.0), rgba(root::tone(root::Tone::Value)));
    }
    let mut oy = y(top(panel, &look) as f32);
    for (i, row) in panel.rows.iter().enumerate() {
        let rh = (row_height(&row.band, &look) as f32 * s).round();
        match &row.band {
            Band::Bars(bars) => {
                // A baseline, and the bars standing on it in slots of three (two of bar, one of gap).
                let base = oy + rh - 1.0;
                rect(lx, base, rx, oy + rh, track);
                let slot = (3.0 * s).round().max(2.0);
                let bw = (slot - 1.0).max(1.0);
                let shown = bars.len().min(((rx - lx) / slot) as usize);
                let mut bx = rx - shown as f32 * slot;
                for &(tall, t) in &bars[bars.len() - shown..] {
                    let bar = (f32::from(tall) * (rh - 2.0) / 255.0).round().max(if tall > 0 { 1.0 } else { 0.0 });
                    rect(bx, base - bar, bx + bw, base, bar_paint(classic, t, &mut own));
                    bx += slot;
                }
            }
            Band::Meter { parts, mark, thick } => {
                // As the series' sliders: the bar in a dark rim a pixel wide, its fill, and at the fill's end a knob a
                // little taller than the bar, rimmed the same.
                let th = (f32::from(*thick) * s).round().max(1.0);
                let t = oy + ((rh - th) / 2.0).floor();
                let b = t + th;
                // The overlay's own: the bar and its fill alone, no rim or knob.
                if !classic {
                    rect(lx - 1.0, t - 1.0, rx + 1.0, b + 1.0, RIM);
                }
                rect(lx, t, rx, b, track);
                let along = |v: u64| lx + (v as f32 * (rx - lx) / f32::from(u16::MAX)).floor();
                let mut from = 0u64;
                let mut knob: Option<(f32, u32)> = None;
                for &(len, c) in parts {
                    let next = (from + u64::from(len)).min(u64::from(u16::MAX));
                    let v = own(c);
                    rect(along(from), t, along(next), b, v);
                    if v >> 24 != 70 && next > from {
                        knob = Some((along(next), v | 0xff00_0000));
                    }
                    from = next;
                }
                if let Some((e, v)) = knob.filter(|_| !classic) {
                    let e = e.clamp(lx + 2.0, rx - 2.0);
                    rect(e - 3.0, t - 2.0, e + 1.0, b + 2.0, RIM);
                    rect(e - 2.0, t - 1.0, e, b + 1.0, v);
                }
                if let Some(mark) = mark {
                    let mx = along(u64::from(*mark)).min(rx - 1.0);
                    rect(mx, oy, mx + 1.0, oy + rh, rgba(WHITE));
                }
            }
            Band::Rule => {
                let at = oy + (rh / 2.0).floor();
                rect(lx, at, rx, at + 1.0, track);
            }
            _ => {
                // Text: a head row's first span large, the others on its baseline; a span that ends at the
                // panel's edge set against it; in a head row, a span after the first follows the one before.
                let head = row.band == Band::Head;
                let cap = if head { head_cap } else { body_cap };
                let base = oy + ((rh - cap) / 2.0).round() + cap;
                // As the settings' rows: a line under each, where the next row is text too.
                if colours() != Colours::Orange
                    && row.band == Band::Plain
                    && panel.rows.get(i + 1).is_some_and(|r| r.band == Band::Plain)
                {
                    rect(lx, oy + rh - 1.0, rx, oy + rh, line);
                }
                if own_font {
                    // As the overlay's own panel set them: on its grid of columns, in the middle of the row; in a
                    // head row the first span twice the size and the others on its baseline (14 of a glyph's 18
                    // rows down).
                    let rh_units = row_height(&row.band, &look);
                    let first = rh_units.saturating_sub(GLYPH_H * if head { 2 } else { 1 }) / 2;
                    for (n, span) in row.spans.iter().enumerate() {
                        let (big, top_units) = match (head, n) {
                            (true, 0) => (2u32, first),
                            (true, _) => (1, first + 14),
                            (false, _) => (1, first),
                        };
                        let against = u32::from(span.column) + span.text.chars().count() as u32 >= columns;
                        let label = n == 0 && !against && span.tone == root::Tone::Dim;
                        let colour = if label && !classic { rgba_at(WHITE, 235) } else { paint(classic, span.tone, &mut own) };
                        let k = s * big as f32;
                        let ty = (oy + top_units as f32 * s).round();
                        for (i, c) in span.text.chars().enumerate() {
                            let column = u32::from(span.column) + i as u32 * big;
                            if column + big > columns {
                                break;
                            }
                            if c == ' ' {
                                continue;
                            }
                            let gx0 = x(margin + (column * CELL_W + big) as f32);
                            let glyph = root::font::glyph(c);
                            let (gw, gh) = (glyph[0].len(), glyph.len());
                            let (pw, ph) = ((gw as f32 * k).round() as usize, (gh as f32 * k).round() as usize);
                            // The share of output pixel (px, py) the glyph's set pixels cover.
                            let cover = |px: usize, py: usize| {
                                let (u0, u1) = (px as f32 / k, (px + 1) as f32 / k);
                                let (v0, v1) = (py as f32 / k, (py + 1) as f32 / k);
                                let mut c = 0.0f32;
                                for gy in (v0 as usize)..gh.min(v1.ceil() as usize) {
                                    let tall = v1.min(gy as f32 + 1.0) - v0.max(gy as f32);
                                    for gx in (u0 as usize)..gw.min(u1.ceil() as usize) {
                                        if glyph[gy][gx] {
                                            c += tall * (u1.min(gx as f32 + 1.0) - u0.max(gx as f32));
                                        }
                                    }
                                }
                                c / ((u1 - u0) * (v1 - v0))
                            };
                            for py in 0..ph {
                                let mut from: Option<usize> = None;
                                for px in 0..=pw {
                                    let on = px < pw && cover(px, py) >= 0.5;
                                    match (on, from) {
                                        (true, None) => from = Some(px),
                                        (false, Some(a)) => {
                                            let y0 = ty + py as f32;
                                            rect(gx0 + a as f32, y0, gx0 + px as f32, y0 + 1.0, colour);
                                            from = None;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    oy += rh;
                    continue;
                }
                for (n, span) in row.spans.iter().enumerate() {
                    let chars = span.text.chars().count() as u32;
                    let big = head && n == 0;
                    let against = u32::from(span.column) + chars >= columns;
                    let (px, align) = if against {
                        (rx, Align::Right)
                    } else if head && n > 0 {
                        (6.0 * s, Align::After)
                    } else {
                        (x(margin + f32::from(span.column) * CELL_W as f32), Align::Left)
                    };
                    // A row's label white, as the settings' are; the rest in its tone.
                    let label = n == 0 && !against && span.tone == root::Tone::Dim;
                    texts.push(PanelText {
                        text: span.text.clone(),
                        x: px,
                        baseline: base,
                        cap: if big { head_cap } else { body_cap },
                        rgba: if label && !classic { rgba_at(WHITE, 235) } else { paint(classic, span.tone, &mut own) },
                        font: if mono { Font::Mono } else if big { Font::Head } else { Font::Bold },
                        align,
                    });
                }
            }
        }
        oy += rh;
    }
    view.y1 = oy + (margin * s).round();
    view.rects = rects;
    view.texts = texts;
    cores_window(&mut view, width, height, s, body_cap);
    Some(view)
}


/// The owners' colours in the cores window: the title's update and render, builders, submitting, audio, the layer's
/// other threads, the driver and the system, other programs.
pub(super) const OWNER_COLOURS: [[u8; 3]; super::sides::OWNERS] = [
    [90, 160, 255],
    [70, 215, 190],
    [255, 165, 50],
    [255, 95, 85],
    [185, 125, 255],
    [235, 215, 80],
    [150, 150, 160],
    [75, 75, 88],
];

/// The cores window, a panel of its own at the right edge: each logical processor's busy time a frame split by
/// owner in colours, its ms, and each owner's total. Drawn with the corner panel.
fn cores_window(view: &mut larp_egui::PanelView, width: u32, height: u32, s: f32, cap: f32) {
    use super::sides::{OWNER_NAMES, OWNERS};
    use larp_egui::{Align, Font, PanelRect, PanelText};
    let Some(o) = super::sides::owners() else { return };
    let frame_ms = f32::from_bits(super::FRAME_MS.load(Ordering::Relaxed));
    let n = o.core_busy.len();
    if !(frame_ms > 0.0) || n == 0 {
        return;
    }
    let per_frame = |ms_per_s: f32| ms_per_s * frame_ms / 1000.0;
    let row = (20.0 * s).round();
    let pad = (12.0 * s).round();
    let w = (380.0 * s).round();
    // (And under the processors the layer's other threads by name, biggest first: a heading and a line each.)
    let named = o.layer_top.len();
    let lines = 3 + OWNERS + 1 + n + 1 + if named > 0 { 1 + named } else { 0 };
    let h = pad * 2.0 + row * lines as f32;
    let inset = (root::copy::CORNER_INSET as f32 * s).round();
    let (x0, y0) = ((width as f32 - inset - w).round(), inset);
    if x0 < view.x1 + inset || y0 + h > height as f32 {
        return;
    }
    let (x1, y1) = (x0 + w, y0 + h);
    let mut rects = vec![
        PanelRect { x0, y0, x1, y1, rgba: rgba_at([16, 18, 24], 235) },
        PanelRect { x0, y0, x1, y1: y0 + (2.0 * s).round().max(2.0), rgba: rgba(root::tone(root::Tone::Value)) },
    ];
    let mut texts = Vec::new();
    let baseline = |line: usize| (y0 + pad + row * line as f32 + (row + cap) / 2.0).round();
    let mut text = |t: String, x: f32, line: usize, c: u32, align: Align, font: Font| {
        texts.push(PanelText { text: t, x, baseline: baseline(line), cap, rgba: c, font, align });
    };
    let (lx, rx) = (x0 + pad, x1 - pad);
    let white = rgba(WHITE);
    let dim = rgba_at(WHITE, 150);
    let ours_ms = per_frame(o.process);
    let processors = n as f32;
    text("Cores".into(), lx, 0, white, Align::Left, Font::Bold);
    text(format!("{frame_ms:.1} ms frame"), rx, 0, dim, Align::Right, Font::Mono);
    text("all threads".into(), lx, 1, dim, Align::Left, Font::Body);
    text(format!("{ours_ms:.0} ms ({:.1} cores)", o.process / 1000.0), rx, 1, white, Align::Right, Font::Mono);
    let pc_ms = per_frame(o.core_busy.iter().sum::<f32>());
    text("whole PC".into(), lx, 2, dim, Align::Left, Font::Body);
    // (And what is left: the frame's time on every processor less what was busy.)
    let free_ms = (processors * frame_ms - pc_ms).max(0.0);
    text(format!("{pc_ms:.0} ms busy  {free_ms:.0} free"), rx, 2, white, Align::Right, Font::Mono);
    // Each owner: its colour, name, ms a frame and processors kept busy.
    for g in 0..OWNERS {
        let line = 3 + g;
        let top = y0 + pad + row * line as f32;
        let sq = (row * 0.5).round();
        rects.push(PanelRect { x0: lx, y0: top + (row - sq) / 2.0, x1: lx + sq, y1: top + (row + sq) / 2.0, rgba: rgba(OWNER_COLOURS[g]) });
        text(OWNER_NAMES[g].into(), lx + sq + (6.0 * s).round(), line, white, Align::Left, Font::Body);
        let v = o.total[g];
        text(format!("{:.1} ms  {:.2}", per_frame(v), v / 1000.0), rx, line, white, Align::Right, Font::Mono);
    }
    // Each logical processor: its number and kind, its busy time a frame as a bar split by owner (the whole bar is
    // the frame), and its ms.
    let label_w = (48.0 * s).round();
    let value_w = (96.0 * s).round();
    let (bx0, bx1) = (lx + label_w, rx - value_w);
    for c in 0..n {
        let line = 4 + OWNERS + c;
        let top = y0 + pad + row * line as f32;
        let slow = crate::front::lower_class(c);
        text(format!("{c:>2} {}", if slow { "S" } else { "F" }), lx, line, if slow { rgba(SLOW_TEXT) } else { dim }, Align::Left, Font::Mono);
        let (t, b) = (top + (row * 0.2).round(), top + (row * 0.8).round());
        // The bar's track, faint green: what is left shows as the green past the coloured parts.
        rects.push(PanelRect { x0: bx0, y0: t, x1: bx1, y1: b, rgba: rgba_at(LEFT_TEXT, 55) });
        let mut x = bx0;
        for g in 0..OWNERS {
            let part = per_frame(o.per_core[c][g]) / frame_ms * (bx1 - bx0);
            let next = (x + part).min(bx1);
            if next - x >= 0.5 {
                rects.push(PanelRect { x0: x.round(), y0: t, x1: next.round().max(x.round() + 1.0), y1: b, rgba: rgba(OWNER_COLOURS[g]) });
            }
            x = next;
        }
        // Its busy ms, and what is left of the frame on it (in green), the bar's empty part.
        let ms = per_frame(o.core_busy[c]).min(frame_ms);
        let left = (frame_ms - ms).max(0.0);
        text(format!("{ms:.1}"), rx - (48.0 * s).round(), line, if ms >= 0.9 * frame_ms { rgba([255, 90, 90]) } else { white }, Align::Right, Font::Mono);
        text(format!("{left:.1}"), rx, line, rgba(LEFT_TEXT), Align::Right, Font::Mono);
    }
    text("busy ms / left ms a frame; split by allowed cores (est.)".into(), lx, 4 + OWNERS + n, dim, Align::Left, Font::Body);
    // What makes the layer's other time: its biggest threads by name, with their ms a frame and cores kept busy.
    if named > 0 {
        let first = 5 + OWNERS + n;
        text("layer other, biggest".into(), lx, first, rgba(OWNER_COLOURS[5]), Align::Left, Font::Bold);
        for (k, (name, ms, count)) in o.layer_top.iter().enumerate() {
            let label = if *count > 1 { format!("{name}  x{count}") } else { name.clone() };
            text(label, lx, first + 1 + k, white, Align::Left, Font::Body);
            text(format!("{:.1} ms  {:.2}", per_frame(*ms), ms / 1000.0), rx, first + 1 + k, white, Align::Right, Font::Mono);
        }
    }
    view.rects.extend(rects);
    view.texts.extend(texts);
}

/// What is left of the frame on a core, in the cores window.
const LEFT_TEXT: [u8; 3] = [110, 230, 120];

/// The slow cores' label colour in the cores window.
const SLOW_TEXT: [u8; 3] = [255, 190, 120];

// ---- bandaid ------------------------
//
// The top-edge strips (F9's first step and the pipelines' progress, `larp-egui` `scene/strip.rs`) dragged with
// the mouse while the F10 menu is open, like windows: the left button held on one moves it along the edge,
// and it goes to the top or the bottom edge by the half of the screen the pointer is in. Their places are kept in
// `strips.txt` beside the game's data (`LARP_DATA_DIR`) or the exe. While the menu is closed: one query of the button.

struct Strips {
    kept: [Option<(f32, bool)>; 2],
    /// The strip held and where on it the pointer took it (pixels from its left).
    drag: Option<(usize, f32)>,
    was_down: bool,
    loaded: bool,
}

static STRIPS: Mutex<Strips> = Mutex::new(Strips { kept: [None, None], drag: None, was_down: false, loaded: false });

fn strips_file() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("LARP_DATA_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::current_exe().ok()?.parent().map(std::path::Path::to_path_buf))?;
    Some(dir.join("strips.txt"))
}

/// `strips.txt`: a line a strip, "x bottom" (x a share of the width, bottom 0 or 1), or "-" for its default place.
fn read_strips(text: &str) -> [Option<(f32, bool)>; 2] {
    let mut kept = [None, None];
    for (i, line) in text.lines().take(2).enumerate() {
        let mut parts = line.split_whitespace();
        if let (Some(Ok(x)), Some(b)) = (parts.next().map(str::parse::<f32>), parts.next())
            && x.is_finite()
        {
            kept[i] = Some((x.clamp(0.0, 1.0), b == "1"));
        }
    }
    kept
}

fn write_strips(kept: &[Option<(f32, bool)>; 2]) -> String {
    kept.iter().map(|k| k.map_or("-\n".to_owned(), |(x, b)| format!("{x:.4} {}\n", u8::from(b)))).collect()
}

/// The pointer in the game's window, in the back buffer's pixels (`width` x `height`), while it shows and the window is
/// in front.
fn pointer(width: u32, height: u32) -> Option<(f32, f32)> {
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, GetClientRect, GetCursorInfo, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
    };
    let mut at = POINT { x: 0, y: 0 };
    let mut client = RECT::default();
    // SAFETY: plain queries of the cursor, the foreground window (checked to be ours) and its client area.
    let ok = unsafe {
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
    (ok && client.right > 0 && client.bottom > 0).then(|| {
        (at.x as f32 * width as f32 / client.right as f32, at.y as f32 * height as f32 / client.bottom as f32)
    })
}

/// Before each frame of the look: the mouse on the strips while the menu is open, and their places for the drawing.
fn strips_frame(menu_open: bool, width: u32, height: u32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    let mut st = STRIPS.lock().unwrap_or_else(|e| e.into_inner());
    if !st.loaded {
        st.loaded = true;
        if let Some(text) = strips_file().and_then(|p| std::fs::read_to_string(p).ok()) {
            st.kept = read_strips(&text);
        }
    }
    // SAFETY: a plain query of the left button.
    let held = menu_open && unsafe { GetAsyncKeyState(0x01) } < 0;
    let at = if held || st.drag.is_some() { pointer(width, height) } else { None };
    let down = held && at.is_some();
    if let Some((x, y)) = at
        && down
        && !st.was_down
        && st.drag.is_none()
    {
        // The pipelines' strip first: it is drawn over the rate's.
        st.drag = [larp_egui::look::STRIP_PIPELINES, larp_egui::look::STRIP_RATE].into_iter().find_map(|i| {
            let [rx, ry, rw, rh] = larp_egui::look::strip_rect(i)?;
            (x >= rx && x < rx + rw && y >= ry && y < ry + rh).then_some((i, x - rx))
        });
    }
    if let Some((i, grab)) = st.drag {
        if down && let Some((x, y)) = at {
            st.kept[i] = Some((((x - grab) / width.max(1) as f32).clamp(0.0, 1.0), y > height as f32 * 0.5));
        } else {
            st.drag = None;
            if let Some(path) = strips_file()
                && let Err(e) = std::fs::write(&path, write_strips(&st.kept))
            {
                tracing::warn!(%e, "overlay: the strips' places could not be kept");
            }
        }
    }
    st.was_down = down;
    larp_egui::look::set_strips(st.kept, st.drag.map(|d| d.0));
}
