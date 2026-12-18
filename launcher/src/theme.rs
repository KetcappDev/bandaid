//! The look: a dark desktop theme (neutral greys, soft borders, rounded controls) with the in-game menu's pink as
//! its accent.
//!
//! Faces: Segoe UI (Regular for text, Semibold for headings) and Segoe Fluent Icons for the line icons, all
//! read from the system's font folder; egui's own faces stand in when they are missing.

use std::collections::HashMap;
use std::sync::Arc;

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Galley, Id, Mesh, Painter, Pos2,
    Rect, Shape, Stroke, StrokeKind, pos2, text::LayoutJob, vec2,
};

use crate::launcher::Icon;

// ---- colours ----------------------------------------------------------------------------------------------------

pub type Rgb = [u8; 3];

/// The main surface.
pub const SURFACE: Rgb = [24, 24, 24];
/// The left panel: at 60 % over the dark window.
pub const SIDEBAR: Rgb = [31, 31, 31];
/// Menus, tooltips.
pub const MENU: Rgb = [45, 45, 45];
/// Toasts.
pub const ELEVATED: Rgb = [54, 54, 54];
/// The text on a primary (white) button.
pub const INK_ON_PRIMARY: Rgb = [13, 13, 13];
pub const WHITE: Rgb = [255, 255, 255];

/// The accent: the in-game menu's pink (the old larp-imgui `menu_style`; larp-egui `theme::ACCENT`).
pub const ACCENT: Rgb = [239, 138, 191];
/// The accent for text and icons: mix(accent, white, 0.3 + 0.6 x 0.15).
pub const ACCENT_INK: Rgb = [245, 184, 216];

/// Status colours: success, warning, error.
pub const SUCCESS: Rgb = [64, 201, 119];
pub const WARNING: Rgb = [255, 133, 73];
pub const ERROR: Rgb = [255, 103, 100];

// The foreground's alphas.
pub const FG: f32 = 1.0;
pub const FG_MUTED: f32 = 0.85;
pub const FG_SECONDARY: f32 = 0.70;
pub const FG_TERTIARY: f32 = 0.50;
// White overlays.
pub const BORDER: f32 = 0.08;
pub const BORDER_HEAVY: f32 = 0.157;
pub const BORDER_LIGHT: f32 = 0.04;
pub const FOG: f32 = 0.025;
pub const SECONDARY_BG: f32 = 0.05;
pub const HOVER: f32 = 0.08;
pub const ACTIVE: f32 = 0.12;

// Radii.
pub const R_SM: f32 = 6.0;
pub const R_MD: f32 = 8.0;
pub const R_ROW: f32 = 10.0;
pub const R_XL: f32 = 12.0;
pub const R_2XL: f32 = 16.0;
pub const R_CARD: f32 = 20.0;

// Type sizes.
pub const T_XS: f32 = 12.0;
pub const T_SM: f32 = 13.0;
pub const T_BASE: f32 = 14.0;
pub const T_LG: f32 = 16.0;
pub const T_HEADING: f32 = 22.0;

/// `c` at alpha `a` (0..1).
pub fn col(c: Rgb, a: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(c[0], c[1], c[2], (a.clamp(0.0, 1.0) * 255.0).round() as u8)
}

pub fn white(a: f32) -> Color32 {
    col(WHITE, a)
}

pub fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    [m(a[0], b[0]), m(a[1], b[1]), m(a[2], b[2])]
}

pub fn radius(r: f32) -> CornerRadius {
    CornerRadius::same(r.round().clamp(0.0, 255.0) as u8)
}

// ---- faces ------------------------------------------------------------------------------------------------------

pub const SEMIBOLD: &str = "semibold";
pub const ICONS: &str = "icons";
/// Segoe UI's capitals over its em (1434 / 2048).
const SEGOE_CAP: f32 = 0.7;

pub fn font(size: f32, semibold: bool) -> FontId {
    if semibold { FontId::new(size, FontFamily::Name(SEMIBOLD.into())) } else { FontId::new(size, FontFamily::Proportional) }
}

/// What the system's font folder gave: Segoe UI, its Semibold, and an icon face.
pub struct Faces {
    pub regular: bool,
    pub semibold: bool,
    pub icons: bool,
}

/// Segoe UI (text), Segoe UI Semibold (`SEMIBOLD`) and Segoe Fluent Icons (`ICONS`, else Segoe MDL2 Assets) from
/// the system's font folder, Segoe UI Symbol after them, egui's own faces last.
pub fn load_fonts(ctx: &egui::Context) -> Faces {
    let dir = std::env::var_os("WINDIR").map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), std::path::PathBuf::from).join("Fonts");
    let mut defs = FontDefinitions::default();
    let fallback = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mut load = |name: &'static str, file: &str| -> bool {
        match std::fs::read(dir.join(file)) {
            Ok(bytes) => {
                defs.font_data.insert(name.to_owned(), Arc::new(FontData::from_owned(bytes)));
                true
            }
            Err(_) => false,
        }
    };
    let regular = load("segoe", "segoeui.ttf");
    let semibold = load("segoe-semibold", "seguisb.ttf");
    let fluent = load("segoe-fluent", "SegoeIcons.ttf");
    let mdl2 = !fluent && load("segoe-mdl2", "segmdl2.ttf");
    let symbols = load("segoe-symbol", "seguisym.ttf");
    let chain = |first: &[(&str, bool)]| -> Vec<String> {
        let mut v: Vec<String> = first.iter().filter(|f| f.1).map(|f| f.0.to_owned()).collect();
        if symbols {
            v.push("segoe-symbol".into());
        }
        v.extend(fallback.iter().cloned());
        v
    };
    defs.families.insert(FontFamily::Proportional, chain(&[("segoe", regular)]));
    defs.families.insert(FontFamily::Name(SEMIBOLD.into()), chain(&[("segoe-semibold", semibold), ("segoe", regular)]));
    defs.families.insert(FontFamily::Name(ICONS.into()), chain(&[("segoe-fluent", fluent), ("segoe-mdl2", mdl2)]));
    ctx.set_fonts(defs);
    Faces { regular, semibold, icons: fluent || mdl2 }
}

pub fn style(ctx: &egui::Context) {
    ctx.all_styles_mut(|s| {
        s.visuals = egui::Visuals::dark();
        s.visuals.override_text_color = Some(white(FG));
        s.interaction.tooltip_delay = 10_000.0;
    });
}

// ---- text -------------------------------------------------------------------------------------------------------

/// The baseline's distance from a galley's top.
pub fn baseline(g: &Galley) -> f32 {
    g.rows.first().map_or(g.size().y * 0.8, |r| r.pos.y + r.row.glyphs.first().map_or(g.size().y * 0.75, |gl| gl.pos.y))
}

fn place(g: &Galley, x: f32, mid: f32, align: Align, size: f32) -> Pos2 {
    let w = g.size().x;
    let left = match align {
        Align::Min => x,
        Align::Center => x - w * 0.5,
        Align::Max => x - w,
    };
    // The capitals' middle at `mid`.
    pos2(left.round(), (mid + size * SEGOE_CAP * 0.5 - baseline(g)).round())
}

/// `s` with its capitals' middle at `mid` and its left, middle or right at `x`. Its box.
#[allow(clippy::too_many_arguments)]
pub fn text(p: &Painter, x: f32, mid: f32, align: Align, s: &str, size: f32, semibold: bool, c: Color32) -> Rect {
    let g = p.layout_no_wrap(s.to_owned(), font(size, semibold), c);
    let at = place(&g, x, mid, align, size);
    let r = Rect::from_min_size(at, g.size());
    p.galley(at, g, c);
    r
}

pub fn measure(p: &Painter, s: &str, size: f32, semibold: bool) -> f32 {
    p.layout_no_wrap(s.to_owned(), font(size, semibold), Color32::WHITE).size().x
}

/// `s` at `x`, cut at `room` with its last 16 px fading out instead of an ellipsis. Its width.
#[allow(clippy::too_many_arguments)]
pub fn fade_text(p: &Painter, x: f32, mid: f32, s: &str, size: f32, semibold: bool, c: Color32, room: f32) -> f32 {
    if room <= 4.0 {
        return 0.0;
    }
    let f = font(size, semibold);
    let g = p.layout_no_wrap(s.to_owned(), f.clone(), c);
    if g.size().x <= room {
        let at = place(&g, x, mid, Align::Min, size);
        let w = g.size().x;
        p.galley(at, g, c);
        return w;
    }
    let fade = 16.0f32.min(room * 0.5);
    let mut job = LayoutJob::default();
    if let Some(row) = g.rows.first() {
        for gl in &row.row.glyphs {
            let gx = gl.pos.x;
            if gx >= room {
                break;
            }
            let right = gx + gl.advance_width;
            let a = if right <= room - fade { 1.0 } else { ((room - gx) / (fade + gl.advance_width)).clamp(0.0, 1.0) };
            let mut fc = c;
            fc = fc.gamma_multiply(a);
            job.append(&gl.chr.to_string(), 0.0, egui::TextFormat { font_id: f.clone(), color: fc, ..Default::default() });
        }
    }
    let g2 = p.layout_job(job);
    let at = place(&g2, x, mid, Align::Min, size);
    p.with_clip_rect(Rect::from_min_max(pos2(x, mid - size * 2.0), pos2(x + room, mid + size * 2.0)).intersect(p.clip_rect())).galley(at, g2, c);
    room
}

/// `s` cut at a character with an ellipsis so that it is at most `room` wide.
pub fn fit(p: &Painter, s: &str, size: f32, semibold: bool, room: f32) -> String {
    if room <= 0.0 {
        return String::new();
    }
    if measure(p, s, size, semibold) <= room {
        return s.to_owned();
    }
    let chars: Vec<char> = s.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let t: String = chars[..mid].iter().collect::<String>().trim_end().to_owned() + "\u{2026}";
        if measure(p, &t, size, semibold) <= room { lo = mid } else { hi = mid - 1 }
    }
    if lo == 0 {
        return String::new();
    }
    chars[..lo].iter().collect::<String>().trim_end().to_owned() + "\u{2026}"
}

/// Wrapped text at `pos` (its top-left), at most `width` wide. Its size.
pub fn paragraph(p: &Painter, pos: Pos2, s: &str, size: f32, c: Color32, width: f32, line_height: f32) -> egui::Vec2 {
    let g = wrapped(p, s, size, c, width, line_height);
    let sz = g.size();
    p.galley(pos, g, c);
    sz
}

pub fn wrapped(p: &Painter, s: &str, size: f32, c: Color32, width: f32, line_height: f32) -> Arc<Galley> {
    let mut job = LayoutJob::single_section(
        s.to_owned(),
        egui::TextFormat { font_id: font(size, false), color: c, line_height: Some(line_height), ..Default::default() },
    );
    job.wrap = egui::text::TextWrapping { max_width: width, max_rows: usize::MAX, break_anywhere: false, overflow_character: None };
    p.layout_job(job)
}

/// A section's title: small, medium weight, upper case, spaced.
pub fn caps(p: &Painter, x: f32, mid: f32, s: &str, c: Color32) {
    let mut job = LayoutJob::single_section(
        s.to_uppercase(),
        egui::TextFormat { font_id: font(T_XS, true), color: c, extra_letter_spacing: 0.6, ..Default::default() },
    );
    job.wrap.max_rows = 1;
    let g = p.layout_job(job);
    let at = place(&g, x, mid, Align::Min, T_XS);
    p.galley(at, g, c);
}

// ---- motion -----------------------------------------------------------------------------------------------------

/// An ease-out curve: a quick start, a long settle.
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(4)
}

/// Values that follow their targets (exponentially, snapping when close), asking for frames only while one still
/// moves: an idle window draws nothing.
#[derive(Default)]
pub struct Anim {
    values: HashMap<Id, f32>,
}

impl Anim {
    /// `id`'s value moved toward `target` at `rate` a second; it starts at `target`, and snaps within `eps`.
    pub fn follow(&mut self, ctx: &egui::Context, id: Id, target: f32, rate: f32, eps: f32) -> f32 {
        let dt = ctx.input(|i| i.stable_dt).clamp(0.001, 1.0 / 30.0);
        let v = self.values.entry(id).or_insert(target);
        if (*v - target).abs() > eps {
            *v += (target - *v) * (1.0 - (-rate * dt).exp());
            if (*v - target).abs() <= eps {
                *v = target;
            } else {
                ctx.request_repaint();
            }
        } else {
            *v = target;
        }
        *v
    }

    /// A 0..1 value for a hover or a state: about 150 ms to settle at `rate` 22.
    pub fn unit(&mut self, ctx: &egui::Context, id: Id, on: bool, rate: f32) -> f32 {
        self.follow(ctx, id, if on { 1.0 } else { 0.0 }, rate, 0.004)
    }

    pub fn set(&mut self, id: Id, v: f32) {
        self.values.insert(id, v);
    }
}

// ---- shapes -----------------------------------------------------------------------------------------------------

/// A soft drop shadow (deepened a little: on a dark ground a shadow at its own
/// strength barely shows).
pub fn shadow(p: &Painter, r: Rect, rad: f32, offset_y: f32, blur: f32, alpha: f32) {
    let s = egui::epaint::Shadow {
        offset: [0, offset_y.round() as i8],
        blur: blur.round().clamp(0.0, 255.0) as u8,
        spread: 0,
        color: Color32::from_black_alpha((alpha.clamp(0.0, 1.0) * 255.0) as u8),
    };
    p.add(s.as_shape(r, radius(rad)));
}

/// A filled rounded rectangle with a hairline ring inside its edge (drawn 1 px at half the alpha).
pub fn panel(p: &Painter, r: Rect, rad: f32, fill: Color32, ring: f32) {
    p.rect_filled(r, radius(rad), fill);
    if ring > 0.0 {
        p.rect_stroke(r, radius(rad), Stroke::new(1.0, white(ring)), StrokeKind::Inside);
    }
}

/// A vertical gradient from `a` (top) to `b` (bottom).
pub fn vgradient(p: &Painter, r: Rect, a: Color32, b: Color32) {
    let mut m = Mesh::default();
    m.colored_vertex(r.left_top(), a);
    m.colored_vertex(r.right_top(), a);
    m.colored_vertex(r.right_bottom(), b);
    m.colored_vertex(r.left_bottom(), b);
    m.add_triangle(0, 1, 2);
    m.add_triangle(0, 2, 3);
    p.add(Shape::mesh(m));
}

/// Button colours: fill at rest, under the pointer, pressed; the text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tint {
    /// Primary: white with dark text.
    Primary,
    /// Secondary: a faint white fill.
    Secondary,
    /// Outlined: a border, a faint fill under the pointer.
    Outline,
    /// Ghost: no fill; a faint fill under the pointer; dim text.
    Ghost,
    /// Danger: a faint red fill, red text.
    Danger,
}

/// A button's face: `hot` 0..1 under the pointer, `down` pressed, `enabled`. The text's colour.
pub fn button_face(p: &Painter, r: Rect, rad: f32, tint: Tint, hot: f32, down: bool, enabled: bool) -> Color32 {
    let k = if enabled { 1.0 } else { 0.4 };
    let (fill, ink) = match tint {
        Tint::Primary => {
            let a = if down { 0.7 } else { 1.0 - 0.2 * hot };
            (white(a * k), col(INK_ON_PRIMARY, k))
        }
        Tint::Secondary => (white((SECONDARY_BG + (HOVER + 0.02 - SECONDARY_BG) * hot + if down { 0.04 } else { 0.0 }) * k), white(FG * k)),
        Tint::Outline => (white((FOG + (HOVER - FOG) * hot + if down { 0.04 } else { 0.0 }) * k), white(0.9 * k)),
        Tint::Ghost => (white((HOVER * hot + if down { 0.04 } else { 0.0 }) * k), white((FG_TERTIARY + (FG - FG_TERTIARY) * hot) * k)),
        Tint::Danger => (col(ERROR, (0.10 + 0.10 * hot + if down { 0.06 } else { 0.0 }) * k), col(ERROR, k)),
    };
    p.rect_filled(r, radius(rad), fill);
    if tint == Tint::Outline {
        p.rect_stroke(r, radius(rad), Stroke::new(1.0, white(BORDER * k)), StrokeKind::Inside);
    }
    ink
}

/// A switch: a pill whose track fills with the accent as `on` (0..1) goes to 1, a white knob sliding over it.
pub fn switch(p: &Painter, r: Rect, on: f32, hot: f32, warn: bool) {
    let rad = r.height() * 0.5;
    let off_fill = white(0.16 + 0.06 * hot);
    p.rect_filled(r, radius(rad), off_fill);
    if on > 0.0 {
        let c = if warn { WARNING } else { ACCENT };
        p.rect_filled(r, radius(rad), col(mix(c, WHITE, 0.08 * hot), on));
    }
    let knob = rad - 2.0;
    let c = pos2(r.left() + rad + (r.width() - 2.0 * rad) * on, r.center().y);
    p.circle_filled(c + vec2(0.0, 0.6), knob + 0.6, Color32::from_black_alpha(50));
    p.circle_filled(c, knob, white(1.0));
}

// ---- icons ------------------------------------------------------------------------------------------------------

/// An icon: a glyph of Segoe Fluent Icons (or Segoe MDL2 Assets), else a few lines.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Glyph {
    Page(Icon),
    ChevronDown,
    Check,
    Minimise,
    Maximise,
    Restore,
    Close,
    Undo,
    FolderOpen,
    Info,
    Warning,
    Play,
}

impl Glyph {
    fn code(self) -> char {
        match self {
            Glyph::Page(i) => match i {
                Icon::Play => '\u{E768}',
                Icon::Star => '\u{E734}',
                Icon::Cog => '\u{E713}',
                Icon::Monitor => '\u{E7F4}',
                Icon::Gauge => '\u{E740}',
                Icon::Sun => '\u{E706}',
                Icon::HalfCircle => '\u{E793}',
                Icon::Folder => '\u{E8B7}',
                Icon::Gamepad => '\u{E7FC}',
                Icon::Keyboard => '\u{E765}',
            },
            Glyph::ChevronDown => '\u{E70D}',
            Glyph::Check => '\u{E73E}',
            Glyph::Minimise => '\u{E921}',
            Glyph::Maximise => '\u{E922}',
            Glyph::Restore => '\u{E923}',
            Glyph::Close => '\u{E8BB}',
            Glyph::Undo => '\u{E7A7}',
            Glyph::FolderOpen => '\u{E838}',
            Glyph::Info => '\u{E946}',
            Glyph::Warning => '\u{E7BA}',
            Glyph::Play => '\u{E768}',
        }
    }
}

/// `g` centred on `c`, `size` px (`icon-2xs` 14, `icon-xs` 16, `icon-sm` 18). `font_icons`: the icon face loaded.
pub fn glyph(p: &Painter, g: Glyph, c: Pos2, size: f32, color: Color32, font_icons: bool) {
    if font_icons {
        let gal = p.layout_no_wrap(g.code().to_string(), FontId::new(size, FontFamily::Name(ICONS.into())), color);
        let s = gal.size();
        p.galley(pos2((c.x - s.x * 0.5).round(), (c.y - s.y * 0.5).round()), gal, color);
        return;
    }
    let st = Stroke::new(1.4, color);
    let h = size * 0.5;
    match g {
        Glyph::Page(i) => drawn_icon(p, i, c.x, c.y, size, color),
        Glyph::ChevronDown => {
            p.add(Shape::line(vec![pos2(c.x - h * 0.6, c.y - h * 0.25), pos2(c.x, c.y + h * 0.35), pos2(c.x + h * 0.6, c.y - h * 0.25)], st));
        }
        Glyph::Check => {
            p.add(Shape::line(vec![pos2(c.x - h * 0.7, c.y), pos2(c.x - h * 0.2, c.y + h * 0.5), pos2(c.x + h * 0.75, c.y - h * 0.5)], st));
        }
        Glyph::Minimise => {
            p.line_segment([pos2(c.x - h * 0.6, c.y), pos2(c.x + h * 0.6, c.y)], Stroke::new(1.0, color));
        }
        Glyph::Maximise => {
            let d = h * 0.55;
            p.rect_stroke(Rect::from_center_size(c, vec2(2.0 * d, 2.0 * d)), CornerRadius::same(1), Stroke::new(1.0, color), StrokeKind::Inside);
        }
        Glyph::Restore => {
            let d = h * 0.45;
            p.rect_stroke(Rect::from_center_size(c + vec2(-1.5, 1.5), vec2(2.0 * d, 2.0 * d)), CornerRadius::same(1), Stroke::new(1.0, color), StrokeKind::Inside);
            p.line_segment([pos2(c.x - d + 1.5, c.y - d - 1.5), pos2(c.x + d + 1.5, c.y - d - 1.5)], Stroke::new(1.0, color));
            p.line_segment([pos2(c.x + d + 1.5, c.y - d - 1.5), pos2(c.x + d + 1.5, c.y + d - 1.5)], Stroke::new(1.0, color));
        }
        Glyph::Close => {
            let d = h * 0.55;
            p.line_segment([pos2(c.x - d, c.y - d), pos2(c.x + d, c.y + d)], Stroke::new(1.0, color));
            p.line_segment([pos2(c.x - d, c.y + d), pos2(c.x + d, c.y - d)], Stroke::new(1.0, color));
        }
        Glyph::Undo => {
            let pts: Vec<Pos2> = (0..=12).map(|k| {
                let a = std::f32::consts::PI * (1.1 + 1.3 * k as f32 / 12.0);
                pos2(c.x + a.cos() * h * 0.6, c.y + a.sin() * h * 0.6)
            }).collect();
            p.add(Shape::line(pts, st));
        }
        Glyph::FolderOpen => drawn_icon(p, Icon::Folder, c.x, c.y, size, color),
        Glyph::Info | Glyph::Warning => {
            p.circle_stroke(c, h * 0.8, st);
            p.line_segment([pos2(c.x, c.y - h * 0.1), pos2(c.x, c.y + h * 0.4)], st);
            p.circle_filled(pos2(c.x, c.y - h * 0.4), 1.0, color);
        }
        Glyph::Play => drawn_icon(p, Icon::Play, c.x, c.y, size, color),
    }
}

/// A page's icon in lines, when no icon face is there.
fn drawn_icon(p: &Painter, which: Icon, cx: f32, cy: f32, s: f32, c: Color32) {
    let st = Stroke::new(1.3, c);
    let h = s * 0.5;
    let at = |x: f32, y: f32| pos2(cx + x * h, cy + y * h);
    use std::f32::consts::PI;
    match which {
        Icon::Monitor => {
            p.rect_stroke(Rect::from_min_max(at(-1.0, -0.8), at(1.0, 0.45)), radius(2.0), st, StrokeKind::Middle);
            p.line_segment([at(-0.5, 0.85), at(0.5, 0.85)], st);
        }
        Icon::Gamepad => {
            p.rect_stroke(Rect::from_min_max(at(-1.0, -0.5), at(1.0, 0.55)), radius(h * 0.5), st, StrokeKind::Middle);
        }
        Icon::Gauge => {
            let pts = vec![at(0.0, -1.0), at(0.22, -0.22), at(1.0, 0.0), at(0.22, 0.22), at(0.0, 1.0), at(-0.22, 0.22), at(-1.0, 0.0), at(-0.22, -0.22)];
            p.add(Shape::closed_line(pts, st));
        }
        Icon::Sun => {
            p.circle_stroke(pos2(cx, cy), h * 0.42, st);
            for i in 0..8 {
                let a = i as f32 * PI / 4.0;
                p.line_segment([pos2(cx + a.cos() * h * 0.66, cy + a.sin() * h * 0.66), pos2(cx + a.cos() * h, cy + a.sin() * h)], st);
            }
        }
        Icon::HalfCircle | Icon::Cog => {
            p.circle_stroke(pos2(cx, cy), h * 0.8, st);
        }
        Icon::Play => {
            p.add(Shape::closed_line(vec![at(-0.55, -0.8), at(0.8, 0.0), at(-0.55, 0.8)], st));
        }
        Icon::Star => {
            let pts: Vec<Pos2> = (0..10).map(|i| {
                let r = if i % 2 == 0 { 1.0 } else { 0.43 };
                let a = -PI * 0.5 + PI / 5.0 * i as f32;
                pos2(cx + a.cos() * r * h, cy + a.sin() * r * h)
            }).collect();
            p.add(Shape::closed_line(pts, st));
        }
        Icon::Folder => {
            p.add(Shape::closed_line(vec![at(-1.0, -0.72), at(-0.3, -0.72), at(-0.1, -0.48), at(1.0, -0.48), at(1.0, 0.78), at(-1.0, 0.78)], st));
        }
        Icon::Keyboard => {
            p.rect_stroke(Rect::from_min_max(at(-1.0, -0.62), at(1.0, 0.62)), radius(2.0), st, StrokeKind::Middle);
        }
    }
}

/// A solid play triangle (the primary button's), its middle at `c`, `s` high.
pub fn play_mark(p: &Painter, c: Pos2, s: f32, color: Color32) {
    let h = s * 0.5;
    p.add(Shape::convex_polygon(vec![pos2(c.x - h * 0.7, c.y - h), pos2(c.x + h * 0.95, c.y), pos2(c.x - h * 0.7, c.y + h)], color, Stroke::NONE));
}

/// The app's mark: a rounded tile in the surface's grey with the pink play mark (also the window's icon).
pub fn app_mark(p: &Painter, r: Rect) {
    p.rect_filled(r, radius(r.height() * 0.28), white(0.10));
    p.rect_stroke(r, radius(r.height() * 0.28), Stroke::new(1.0, white(BORDER)), StrokeKind::Inside);
    play_mark(p, r.center() + vec2(r.width() * 0.04, 0.0), r.height() * 0.46, col(ACCENT, 1.0));
}

/// The window's icon: the app's mark.
pub fn window_icon() -> egui::IconData {
    let n = 64usize;
    let mut rgba = vec![0u8; n * n * 4];
    let inside_round = |x: f32, y: f32| {
        let r = 16.0;
        let cx = x.clamp(r, n as f32 - r);
        let cy = y.clamp(r, n as f32 - r);
        (x - cx).powi(2) + (y - cy).powi(2) <= r * r
    };
    let tri = [vec2(23.0, 17.0), vec2(47.0, 32.0), vec2(23.0, 47.0)];
    let in_tri = |px: f32, py: f32| {
        let s = |a: egui::Vec2, b: egui::Vec2, c: egui::Vec2| (a.x - c.x) * (b.y - c.y) - (b.x - c.x) * (a.y - c.y);
        let p = vec2(px, py);
        let (d1, d2, d3) = (s(p, tri[0], tri[1]), s(p, tri[1], tri[2]), s(p, tri[2], tri[0]));
        !((d1 < 0.0 || d2 < 0.0 || d3 < 0.0) && (d1 > 0.0 || d2 > 0.0 || d3 > 0.0))
    };
    for y in 0..n {
        for x in 0..n {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            if !inside_round(fx, fy) {
                continue;
            }
            let c = if in_tri(fx, fy) { [ACCENT[0], ACCENT[1], ACCENT[2], 255] } else { [45, 45, 45, 255] };
            rgba[(y * n + x) * 4..][..4].copy_from_slice(&c);
        }
    }
    egui::IconData { rgba, width: n as u32, height: n as u32 }
}

/// The keyboard's place: a thin accent ring just outside `r` (`focus-visible:ring`), at `a` of its strength.
pub fn focus_ring(p: &Painter, r: Rect, rounding: f32, a: f32) {
    if a > 0.0 {
        p.rect_stroke(r.expand(2.5), radius(rounding + 2.5), Stroke::new(1.5, col(ACCENT, a)), StrokeKind::Outside);
    }
}
