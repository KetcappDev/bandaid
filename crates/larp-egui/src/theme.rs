//! The look: the in-game demo's (`ingame-egui-demo` `theme.rs`): a dark theme of neutral greys, soft borders and
//! rounded controls with the menu's pink as its accent; the F9 panel's old colours (`perf.rs`).
//!
//! Faces: Segoe UI (Regular for text, Semibold for headings), Segoe Fluent Icons (else Segoe MDL2 Assets) for the
//! line icons and Cascadia Mono (else Consolas) for figures all as wide, read from the system's font folder; egui's
//! own faces stand in when they are missing.

use std::sync::Arc;

use egui::{
    Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Galley, Mesh, Painter, Pos2, Rect, Shape,
    Stroke, StrokeKind, pos2, text::LayoutJob, vec2,
};

// ---- colours ----------------------------------------------------------------------------------------------------

pub type Rgb = [u8; 3];

/// The main surface.
pub const SURFACE: Rgb = [24, 24, 24];
/// The panel's frame and its bar.
pub const SIDEBAR: Rgb = [31, 31, 31];
/// Menus, tooltips.
pub const MENU: Rgb = [45, 45, 45];
pub const WHITE: Rgb = [255, 255, 255];

/// The accent: the in-game menu's pink.
pub const ACCENT: Rgb = [239, 138, 191];
/// The accent for text and icons.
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
pub const SECONDARY_BG: f32 = 0.05;
pub const HOVER: f32 = 0.08;
pub const ACTIVE: f32 = 0.12;
/// Borders, and the cards' fill over the panel.
pub const BORDER: f32 = 0.08;
pub const FOG: f32 = 0.025;

// Radii.
pub const R_MD: f32 = 8.0;
pub const R_ROW: f32 = 10.0;
pub const R_XL: f32 = 12.0;

// Type sizes.
pub const T_XS: f32 = 12.0;
pub const T_SM: f32 = 13.0;
pub const T_BASE: f32 = 14.0;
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

pub fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_premultiplied(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()), m(a.a(), b.a()))
}

pub fn radius(r: f32) -> CornerRadius {
    CornerRadius::same(r.round().clamp(0.0, 255.0) as u8)
}

// ---- faces ------------------------------------------------------------------------------------------------------

pub const SEMIBOLD: &str = "semibold";
pub const ICONS: &str = "icons";
/// Segoe UI's capitals over its em (1434 / 2048).
pub const SEGOE_CAP: f32 = 0.7;

pub fn font(size: f32, semibold: bool) -> FontId {
    if semibold { FontId::new(size, FontFamily::Name(SEMIBOLD.into())) } else { FontId::new(size, FontFamily::Proportional) }
}

pub fn mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

/// What the system's font folder gave.
#[derive(Clone, Copy, Debug, Default)]
#[allow(dead_code)]
pub struct Faces {
    pub regular: bool,
    pub semibold: bool,
    pub icons: bool,
    pub mono: bool,
}

/// Segoe UI (text), Segoe UI Semibold (`SEMIBOLD`), Segoe Fluent Icons (`ICONS`, else Segoe MDL2 Assets) and
/// Cascadia Mono (else Consolas, the monospace family) from the system's font folder, Segoe UI Symbol after them,
/// egui's own faces last.
pub fn load_fonts(ctx: &egui::Context) -> Faces {
    let dir = std::env::var_os("WINDIR").map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), std::path::PathBuf::from).join("Fonts");
    let mut defs = FontDefinitions::default();
    let fallback = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let mono_fallback = defs.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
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
    let cascadia = load("cascadia-mono", "CascadiaMono.ttf");
    let consolas = !cascadia && load("consolas", "consola.ttf");
    let chain = |first: &[(&str, bool)], tail: &[String]| -> Vec<String> {
        let mut v: Vec<String> = first.iter().filter(|f| f.1).map(|f| f.0.to_owned()).collect();
        if symbols {
            v.push("segoe-symbol".into());
        }
        v.extend(tail.iter().cloned());
        v
    };
    defs.families.insert(FontFamily::Proportional, chain(&[("segoe", regular)], &fallback));
    defs.families.insert(FontFamily::Name(SEMIBOLD.into()), chain(&[("segoe-semibold", semibold), ("segoe", regular)], &fallback));
    defs.families.insert(FontFamily::Name(ICONS.into()), chain(&[("segoe-fluent", fluent), ("segoe-mdl2", mdl2)], &fallback));
    defs.families.insert(
        FontFamily::Monospace,
        chain(&[("cascadia-mono", cascadia), ("consolas", consolas), ("segoe", regular)], &mono_fallback),
    );
    ctx.set_fonts(defs);
    Faces { regular, semibold, icons: fluent || mdl2, mono: cascadia || consolas }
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
    pos2(left, mid + size * SEGOE_CAP * 0.5 - baseline(g))
}

/// `s` with its capitals' middle at `mid` and its left, middle or right at `x`. Its box.
#[allow(clippy::too_many_arguments)]
pub fn text(p: &Painter, x: f32, mid: f32, align: Align, s: &str, size: f32, semibold: bool, c: Color32) -> Rect {
    text_in(p, x, mid, align, s, font(size, semibold), c)
}

/// [`text`] in face `f`.
pub fn text_in(p: &Painter, x: f32, mid: f32, align: Align, s: &str, f: FontId, c: Color32) -> Rect {
    let size = f.size;
    let g = p.layout_no_wrap(s.to_owned(), f, c);
    let at = place(&g, x, mid, align, size);
    let r = Rect::from_min_size(at, g.size());
    p.galley(at, g, c);
    r
}

/// `s` with its baseline at `base` and its left or right at `x`. Its width.
pub fn text_on_baseline(p: &Painter, x: f32, base: f32, align: Align, s: &str, f: FontId, c: Color32) -> f32 {
    let g = p.layout_no_wrap(s.to_owned(), f, c);
    let w = g.size().x;
    let left = match align {
        Align::Min => x,
        Align::Center => x - w * 0.5,
        Align::Max => x - w,
    };
    let top = base - baseline(&g);
    p.galley(pos2(left, top), g, c);
    w
}

pub fn measure(p: &Painter, s: &str, size: f32, semibold: bool) -> f32 {
    measure_in(p, s, font(size, semibold))
}

pub fn measure_in(p: &Painter, s: &str, f: FontId) -> f32 {
    p.layout_no_wrap(s.to_owned(), f, Color32::WHITE).size().x
}

/// `s` at `x` (its capitals' middle at `mid`), cut at `room` with its last 16 points fading out instead of an
/// ellipsis. Its width.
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
    let mut job = egui::text::LayoutJob::default();
    if let Some(row) = g.rows.first() {
        for gl in &row.row.glyphs {
            let gx = gl.pos.x;
            if gx >= room {
                break;
            }
            let right = gx + gl.advance_width;
            let a = if right <= room - fade { 1.0 } else { ((room - gx) / (fade + gl.advance_width)).clamp(0.0, 1.0) };
            job.append(&gl.chr.to_string(), 0.0, egui::TextFormat { font_id: f.clone(), color: c.gamma_multiply(a), ..Default::default() });
        }
    }
    let g2 = p.layout_job(job);
    let at = place(&g2, x, mid, Align::Min, size);
    p.with_clip_rect(Rect::from_min_max(pos2(x, mid - size * 2.0), pos2(x + room, mid + size * 2.0)).intersect(p.clip_rect())).galley(at, g2, c);
    room
}

/// `s` cut at a character with an ellipsis so that it is at most `room` wide in face `f`.
pub fn fit_in(p: &Painter, s: &str, f: &FontId, room: f32) -> String {
    if room <= 0.0 {
        return String::new();
    }
    if measure_in(p, s, f.clone()) <= room {
        return s.to_owned();
    }
    let chars: Vec<char> = s.chars().collect();
    let (mut lo, mut hi) = (0usize, chars.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let t: String = chars[..mid].iter().collect::<String>().trim_end().to_owned() + "\u{2026}";
        if measure_in(p, &t, f.clone()) <= room { lo = mid } else { hi = mid - 1 }
    }
    if lo == 0 {
        return String::new();
    }
    chars[..lo].iter().collect::<String>().trim_end().to_owned() + "\u{2026}"
}

pub fn fit(p: &Painter, s: &str, size: f32, semibold: bool, room: f32) -> String {
    fit_in(p, s, &font(size, semibold), room)
}

/// Wrapped text, at most `width` wide and `rows` rows (the last ending in an ellipsis where cut).
pub fn wrapped(p: &Painter, s: &str, size: f32, c: Color32, width: f32, line_height: f32, rows: usize) -> Arc<Galley> {
    let mut job = LayoutJob::single_section(
        s.to_owned(),
        egui::TextFormat { font_id: font(size, false), color: c, line_height: Some(line_height), ..Default::default() },
    );
    job.wrap = egui::text::TextWrapping { max_width: width, max_rows: rows.max(1), break_anywhere: false, overflow_character: Some('\u{2026}') };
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

/// A name in title case: "UPSCALING" "Upscaling", "HDR" stays.
pub fn title_case(t: &str) -> String {
    if t.len() <= 3 {
        return t.to_owned();
    }
    let lower = t.to_lowercase();
    let mut c = lower.chars();
    c.next().map_or_else(String::new, |f| f.to_uppercase().chain(c).collect())
}

// ---- motion -----------------------------------------------------------------------------------------------------

/// An ease-out curve: a quick start, a long settle.
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(4)
}

/// `v` moved toward `target` at `rate` a second over `dt`, snapping within `eps`. True while it still moves.
pub fn follow(v: &mut f32, target: f32, rate: f32, dt: f32, eps: f32) -> bool {
    if !v.is_finite() {
        *v = target;
        return false;
    }
    if (*v - target).abs() > eps {
        *v += (target - *v) * (1.0 - (-rate * dt).exp());
        if (*v - target).abs() <= eps {
            *v = target;
            false
        } else {
            true
        }
    } else {
        *v = target;
        false
    }
}

// ---- shapes -----------------------------------------------------------------------------------------------------

/// A soft drop shadow.
pub fn shadow(p: &Painter, r: Rect, rad: f32, offset_y: f32, blur: f32, alpha: f32) {
    let s = egui::epaint::Shadow {
        offset: [0, offset_y.round() as i8],
        blur: blur.round().clamp(0.0, 255.0) as u8,
        spread: 0,
        color: Color32::from_black_alpha((alpha.clamp(0.0, 1.0) * 255.0) as u8),
    };
    p.add(s.as_shape(r, radius(rad)));
}

/// A filled rounded rectangle with a hairline ring inside its edge.
pub fn panel(p: &Painter, r: Rect, rad: f32, fill: Color32, ring: f32) {
    p.rect_filled(r, radius(rad), fill);
    if ring > 0.0 {
        p.rect_stroke(r, radius(rad), Stroke::new(1.0, white(ring)), StrokeKind::Inside);
    }
}

/// A rectangle with a colour at each corner (top left, top right, bottom left, bottom right).
pub fn gradient(p: &Painter, r: Rect, c: [Color32; 4]) {
    let mut m = Mesh::default();
    m.colored_vertex(r.left_top(), c[0]);
    m.colored_vertex(r.right_top(), c[1]);
    m.colored_vertex(r.right_bottom(), c[3]);
    m.colored_vertex(r.left_bottom(), c[2]);
    m.add_triangle(0, 1, 2);
    m.add_triangle(0, 2, 3);
    p.add(Shape::mesh(m));
}

/// Button colours: secondary (a faint white fill).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tint {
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
    let press = if down { 0.04 } else { 0.0 };
    let (fill, ink) = match tint {
        Tint::Secondary => (white((SECONDARY_BG + (HOVER + 0.02 - SECONDARY_BG) * hot + press) * k), white(FG * k)),
        Tint::Outline => (white((FOG + (HOVER - FOG) * hot + press) * k), white(0.9 * k)),
        Tint::Ghost => (white((HOVER * hot + press) * k), white((FG_TERTIARY + (FG - FG_TERTIARY) * hot) * k)),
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
    p.rect_filled(r, radius(rad), white(0.16 + 0.06 * hot));
    if on > 0.0 {
        let c = if warn { WARNING } else { ACCENT };
        p.rect_filled(r, radius(rad), col(mix(c, WHITE, 0.08 * hot), on));
    }
    let knob = rad - 2.0;
    let c = pos2(r.left() + rad + (r.width() - 2.0 * rad) * on, r.center().y);
    p.circle_filled(c + vec2(0.0, 0.6), knob + 0.6, Color32::from_black_alpha(50));
    p.circle_filled(c, knob, white(1.0));
}

/// The keyboard's place: a thin accent ring just outside `r`, at `a` of its strength.
pub fn focus_ring(p: &Painter, r: Rect, rounding: f32, a: f32) {
    if a > 0.0 {
        p.rect_stroke(r.expand(2.5), radius(rounding + 2.5), Stroke::new(1.5, col(ACCENT, a)), StrokeKind::Outside);
    }
}

/// A key cap: a rounded box with the key's name; its width. `measure_only` draws nothing.
pub fn key_cap(p: &Painter, x: f32, mid: f32, key: &str, ink: Color32, measure_only: bool) -> f32 {
    let tw = measure(p, key, T_XS, true);
    let w = (tw + 12.0).max(22.0);
    if !measure_only {
        let r = Rect::from_min_max(pos2(x, mid - 11.0), pos2(x + w, mid + 11.0));
        p.rect_filled(r, radius(6.0), white(0.10));
        p.rect_stroke(r, radius(6.0), Stroke::new(1.0, white(0.14)), StrokeKind::Inside);
        p.rect_filled(Rect::from_min_max(pos2(r.left() + 2.0, r.bottom() - 2.0), pos2(r.right() - 2.0, r.bottom() - 1.0)), CornerRadius::ZERO, Color32::from_black_alpha(40));
        text(p, r.center().x, mid, Align::Center, key, T_XS, true, ink);
    }
    w
}

// ---- icons ------------------------------------------------------------------------------------------------------

/// A page's icon (the demo's set).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Icon {
    Monitor,
    Gauge,
    Sun,
    Color,
    Photo,
    Star,
    HalfCircle,
    Layers,
    Eye,
    Gamepad,
    Keyboard,
    Cog,
    Water,
    Speed,
    /// A processor (the Threads page).
    Chip,
}

impl Icon {
    fn code(self) -> char {
        match self {
            Icon::Star => '\u{E734}',
            Icon::Cog => '\u{E713}',
            Icon::Monitor => '\u{E7F4}',
            Icon::Gauge => '\u{E740}',
            Icon::Sun => '\u{E706}',
            Icon::HalfCircle => '\u{E793}',
            Icon::Gamepad => '\u{E7FC}',
            Icon::Keyboard => '\u{E765}',
            Icon::Color => '\u{E790}',
            Icon::Photo => '\u{EB9F}',
            Icon::Layers => '\u{E81E}',
            Icon::Eye => '\u{E890}',
            // Segoe's "Drop" (MDL2 and Fluent).
            Icon::Water => '\u{EB42}',
            // Segoe's "SpeedHigh".
            Icon::Speed => '\u{EC4A}',
            // Segoe "Processing".
            Icon::Chip => '\u{E9F5}',
        }
    }

    /// The icon of a menu page by its (English, upper case) name; by its place among the eight (or nine, with
    /// Performance) pages of the layer's menu where the name is another language's; a cog for the others.
    pub fn of_tab(name: &str, index: usize, count: usize) -> Icon {
        match name.trim().to_uppercase().as_str() {
            "DISPLAY" => Icon::Monitor,
            "UPSCALING" => Icon::Gauge,
            "HDR" => Icon::Color,
            "CONTROLS" | "MOUSE AND KEYS" => Icon::Keyboard,
            "CONTROLLER" => Icon::Gamepad,
            "GRAPHICS" | "EFFECTS" => Icon::Photo,
            "QUALITY" => Icon::Star,
            "SHADOWS" => Icon::HalfCircle,
            "TEXTURES" => Icon::Layers,
            "WATER" => Icon::Water,
            "RAY TRACING" | "PICTURE" => Icon::Sun,
            "HUD" => Icon::Eye,
            "PERFORMANCE" => Icon::Speed,
            "THREADS" => Icon::Chip,
            _ if count == 8 => [
                Icon::Monitor,
                Icon::Gauge,
                Icon::Color,
                Icon::Keyboard,
                Icon::Photo,
                Icon::HalfCircle,
                Icon::Layers,
                Icon::Water,
            ][index.min(7)],
            // The layer's menu with its Performance page.
            _ if count == 9 => [
                Icon::Monitor,
                Icon::Gauge,
                Icon::Color,
                Icon::Keyboard,
                Icon::Photo,
                Icon::HalfCircle,
                Icon::Layers,
                Icon::Water,
                Icon::Speed,
            ][index.min(8)],
            // With the Threads page too.
            _ if count == 10 => [
                Icon::Monitor,
                Icon::Gauge,
                Icon::Color,
                Icon::Keyboard,
                Icon::Photo,
                Icon::HalfCircle,
                Icon::Layers,
                Icon::Water,
                Icon::Speed,
                Icon::Chip,
            ][index.min(9)],
            _ => Icon::Cog,
        }
    }
}

/// `icon` centred on `c`, `size` high, from the icon face where it was loaded, else drawn in lines.
pub fn icon(p: &Painter, icon: Icon, c: Pos2, size: f32, color: Color32, font_icons: bool) {
    if font_icons {
        let gal = p.layout_no_wrap(icon.code().to_string(), FontId::new(size, FontFamily::Name(ICONS.into())), color);
        let s = gal.size();
        p.galley(pos2(c.x - s.x * 0.5, c.y - s.y * 0.5), gal, color);
        return;
    }
    drawn_icon(p, icon, c.x, c.y, size, color);
}

/// A page's icon in lines, when no icon face is there.
fn drawn_icon(p: &Painter, which: Icon, cx: f32, cy: f32, s: f32, c: Color32) {
    use std::f32::consts::PI;
    let st = Stroke::new(1.3, c);
    let h = s * 0.5;
    let at = |x: f32, y: f32| pos2(cx + x * h, cy + y * h);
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
        Icon::Water => {
            let pts: Vec<Pos2> = (0..=16)
                .map(|i| {
                    let a = PI * (i as f32 / 16.0);
                    pos2(cx + a.cos() * h * 0.6, cy + 0.25 * h + a.sin() * h * 0.6)
                })
                .chain([at(0.0, -1.0)])
                .collect();
            p.add(Shape::closed_line(pts, st));
        }
        Icon::Star => {
            let pts: Vec<Pos2> = (0..10)
                .map(|i| {
                    let r = if i % 2 == 0 { 1.0 } else { 0.43 };
                    let a = -PI * 0.5 + PI / 5.0 * i as f32;
                    pos2(cx + a.cos() * r * h, cy + a.sin() * r * h)
                })
                .collect();
            p.add(Shape::closed_line(pts, st));
        }
        Icon::Keyboard => {
            p.rect_stroke(Rect::from_min_max(at(-1.0, -0.62), at(1.0, 0.62)), radius(2.0), st, StrokeKind::Middle);
        }
        Icon::HalfCircle | Icon::Cog | Icon::Color | Icon::Photo | Icon::Layers | Icon::Eye | Icon::Speed => {
            p.circle_stroke(pos2(cx, cy), h * 0.8, st);
        }
        Icon::Chip => {
            p.rect_stroke(Rect::from_min_max(at(-0.6, -0.6), at(0.6, 0.6)), radius(1.5), st, StrokeKind::Middle);
            for k in [-0.3f32, 0.3] {
                p.line_segment([at(k, -0.95), at(k, -0.6)], st);
                p.line_segment([at(k, 0.6), at(k, 0.95)], st);
                p.line_segment([at(-0.95, k), at(-0.6, k)], st);
                p.line_segment([at(0.6, k), at(0.95, k)], st);
            }
        }
    }
}

/// A small icon of the controls: a glyph of Segoe Fluent Icons (or Segoe MDL2 Assets), else a few lines.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Glyph {
    ChevronDown,
    Check,
    Close,
    Undo,
}

impl Glyph {
    fn code(self) -> char {
        match self {
            Glyph::ChevronDown => '\u{E70D}',
            Glyph::Check => '\u{E73E}',
            Glyph::Close => '\u{E8BB}',
            Glyph::Undo => '\u{E7A7}',
        }
    }
}

/// `g` centred on `c`, `size` high. `font_icons`: the icon face loaded.
pub fn glyph(p: &Painter, g: Glyph, c: Pos2, size: f32, color: Color32, font_icons: bool) {
    if font_icons {
        let gal = p.layout_no_wrap(g.code().to_string(), FontId::new(size, FontFamily::Name(ICONS.into())), color);
        let s = gal.size();
        p.galley(pos2(c.x - s.x * 0.5, c.y - s.y * 0.5), gal, color);
        return;
    }
    let st = Stroke::new(1.4, color);
    let h = size * 0.5;
    match g {
        Glyph::ChevronDown => {
            p.add(Shape::line(vec![pos2(c.x - h * 0.6, c.y - h * 0.25), pos2(c.x, c.y + h * 0.35), pos2(c.x + h * 0.6, c.y - h * 0.25)], st));
        }
        Glyph::Check => {
            p.add(Shape::line(vec![pos2(c.x - h * 0.7, c.y), pos2(c.x - h * 0.2, c.y + h * 0.5), pos2(c.x + h * 0.75, c.y - h * 0.5)], st));
        }
        Glyph::Close => {
            let d = h * 0.55;
            p.line_segment([pos2(c.x - d, c.y - d), pos2(c.x + d, c.y + d)], Stroke::new(1.0, color));
            p.line_segment([pos2(c.x - d, c.y + d), pos2(c.x + d, c.y - d)], Stroke::new(1.0, color));
        }
        Glyph::Undo => {
            let pts: Vec<Pos2> = (0..=12)
                .map(|k| {
                    let a = std::f32::consts::PI * (1.1 + 1.3 * k as f32 / 12.0);
                    pos2(c.x + a.cos() * h * 0.6, c.y + a.sin() * h * 0.6)
                })
                .collect();
            p.add(Shape::line(pts, st));
        }
    }
}
