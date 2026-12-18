//! The F9 panel as the old ImGui drawing (0.0.1's `menu.cpp`, the oplite look) drew it, ported line for line: its
//! layout, shapes, colours and text sizes in its design units (a unit is `s` pixels), drawn with ImGui's shapes
//! (`ink`) on its plate (`mod_plate`) in its faces (`dwrite`). One column: the frame block (the rate, large; the
//! frame's ms; the bound as a pill), the frame-time graph and the statistics; the processor's rings (the title's
//! update, its render side, our submitting) and the card's, the one that holds the frame back pulsing to red; RAM and
//! VRAM, a line and a bar each; the processor's and the card's names. F9's compact step is a strip (`strip`).
//!
//! The panel sits in its corner `margin` pixels from the output's edges, made smaller in eighths of its scale until it
//! fits, its content `PAD` units from every edge of the plate, the top and the foot measured by what is drawn (ink),
//! every text within its inner edges. Everything is laid out in the frame's pixels and handed to egui in points.

use egui::{Pos2, Rect, pos2};

use super::ink::{self, ALL, Col, Ink, im_round};
use super::{Draw, StripMotion};
use crate::dwrite::{Face, Glyphs};
use crate::look::{Bound, DEFAULT_GROUND, Perf, PerfView, Place, STRIP_RATE};

pub(super) type C3 = [u8; 3];

// Its default theme (BACKGROUNDS[0], ACCENTS[0]) and its tones.
pub(super) const GROUND: C3 = [15, 16, 21];
pub(super) const ACCENT: C3 = [224, 22, 128];
pub(super) const HEADING: C3 = [238, 241, 246];
pub(super) const TEXT: C3 = [214, 220, 230];
pub(super) const FIXED: C3 = [228, 182, 100];
pub(super) const VALUE: C3 = [ACCENT[0] / 2 + 127, ACCENT[1] / 2 + 127, ACCENT[2] / 2 + 127];
// Labels a little brighter than the menu's dim; the rate frame generation shows at; spikes.
pub(super) const LABEL_DIM: C3 = [172, 180, 194];
const GENERATED: C3 = [132, 204, 148];
pub(super) const BAD: C3 = [255, 98, 124];
/// The whole picture's see-through (the old plate's): every part is laid at it.
const ALPHA: f32 = 0.93;

pub(super) const fn shade(by: u8) -> C3 {
    [GROUND[0].saturating_add(by), GROUND[1].saturating_add(by), GROUND[2].saturating_add(by)]
}
pub(super) const CARD: C3 = shade(9);
pub(super) const TRACK: C3 = shade(24);

pub(super) fn mixc(a: C3, b: C3, t: f32) -> C3 {
    let t = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| im_round(f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * t) as u8)
}

/// A colour at `a` of the picture's see-through.
pub(super) fn colr(c: C3, a: f32) -> Col {
    [c[0], c[1], c[2], im_round(a.clamp(0.0, 1.0) * ALPHA * 255.0) as u8]
}

/// Text at size 1: units to the em and the baseline below the top a text is placed at; Segoe UI's capitals' height as
/// a part of its em (the GDI drawing it was laid out for).
pub(super) const EM: f32 = 19.0;
pub(super) const BASELINE: f32 = 14.0;
const SEGOE_CAP: f32 = 1434.0 / 2048.0;

/// The faces by the part a text plays: its text (our body), its figures and headings (our bold), the large rate.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Text,
    Strong,
    Big,
}

fn face(r: Role) -> Face {
    match r {
        Role::Text => Face::Body,
        Role::Strong => Face::Bold,
        Role::Big => Face::Big,
    }
}

pub(super) const DOT: &str = " \u{00B7} ";

pub(super) fn ms(v: f32) -> String {
    crate::look::fmt::ms(v)
}
fn gb(b: u64) -> f64 {
    b as f64 / f64::from(1u32 << 30)
}

/// The canvas of design units, `s` pixels a unit from (x0, y0), with ImGui's shapes; with no ink it only measures.
pub(super) struct Canvas<'a> {
    pub ink: Option<&'a mut Ink>,
    pub g: &'a mut Glyphs,
    pub x0: f32,
    pub y0: f32,
    pub s: f32,
    /// Where text may lie, units: a text is moved in and cut to these, so nothing is drawn past a panel's inner edges.
    pub lim0: f32,
    pub lim1: f32,
    /// The drawn parts' extent down the canvas, pixels from y0 (glyphs by their boxes, shapes by their edges), kept
    /// whether or not anything is drawn.
    pub ink_top: f32,
    pub ink_bottom: f32,
    /// The panel's column and its statistics' pitch, units (the F8 window's width in its column).
    pub column: f32,
    pub pitch: f32,
    /// The time, seconds, and whether something drawn turns on its own.
    pub now: f64,
    pub ticking: bool,
}

impl<'a> Canvas<'a> {
    pub(super) fn new(g: &'a mut Glyphs, ink: Option<&'a mut Ink>, s: f32) -> Canvas<'a> {
        Canvas {
            ink,
            g,
            x0: 0.0,
            y0: 0.0,
            s,
            lim0: f32::MIN,
            lim1: f32::MAX,
            ink_top: f32::MAX,
            ink_bottom: f32::MIN,
            column: 430.0,
            pitch: 430.0 / 3.0,
            now: 0.0,
            ticking: false,
        }
    }

    pub(super) fn drawing(&self) -> bool {
        self.ink.is_some()
    }

    fn mark(&mut self, top: f32, bottom: f32) {
        self.ink_top = self.ink_top.min(top);
        self.ink_bottom = self.ink_bottom.max(bottom);
    }
    fn mark_units(&mut self, y: f32, h: f32) {
        self.mark(y * self.s, (y + h) * self.s);
    }

    fn p(&self, x: f32, y: f32) -> Pos2 {
        pos2(self.x0 + x * self.s, self.y0 + y * self.s)
    }
    /// The same on whole pixels: a rectangle's edges each rounded on its own.
    fn snap(&self, x: f32, y: f32) -> Pos2 {
        let p = self.p(x, y);
        pos2(im_round(p.x), im_round(p.y))
    }
    /// A rectangle's corners on whole pixels, at least a pixel each way.
    fn snapped(&self, x: f32, y: f32, w: f32, h: f32) -> (Pos2, Pos2) {
        let p = self.snap(x, y);
        let mut q = self.snap(x + w, y + h);
        if q.x <= p.x {
            q.x = p.x + 1.0;
        }
        if q.y <= p.y {
            q.y = p.y + 1.0;
        }
        (p, q)
    }
    /// The pixels to the em for text at `size` and its capitals' height.
    fn em(&self, size: f32) -> f32 {
        im_round(EM * size * self.s).max(4.0)
    }
    fn cap(&self, size: f32) -> f32 {
        self.em(size) * SEGOE_CAP
    }

    /// A filled rectangle, its edges on whole pixels (at least a pixel each way).
    pub(super) fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, c: C3, a: f32) {
        if w > 0.0 && h > 0.0 {
            self.mark_units(y, h);
        }
        if !self.drawing() || w <= 0.0 || h <= 0.0 {
            return;
        }
        let (p, q) = self.snapped(x, y, w, h);
        if let Some(ink) = self.ink.as_deref_mut() {
            ink.convex(&[p, pos2(q.x, p.y), q, pos2(p.x, q.y)], colr(c, a), false);
        }
    }

    /// A rectangle with corners of radius `r` (units), its edges on whole pixels; `corners` none: all.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: C3, corners: u8) {
        if w > 0.0 && h > 0.0 {
            self.mark_units(y, h);
        }
        if !self.drawing() || w <= 0.0 || h <= 0.0 {
            return;
        }
        let (p, q) = self.snapped(x, y, w, h);
        let rp = (r * self.s).min(((q.x - p.x) * 0.5).min((q.y - p.y) * 0.5)).max(0.0);
        if let Some(ink) = self.ink.as_deref_mut() {
            ink.rect_filled(p, q, colr(c, 1.0), rp, corners);
        }
    }

    /// Arcs around `c` (pixels) at radius `mid`, `w` wide, each from..to (radians) in its colour, 96 segments a turn.
    fn arcs(&mut self, c: Pos2, mid: f32, w: f32, parts: &[(f32, f32, C3)]) {
        let Some(ink) = self.ink.as_deref_mut() else { return };
        for &(from, to, colour) in parts {
            if to - from <= 1e-4 {
                continue;
            }
            let n = (((to - from) / (2.0 * std::f32::consts::PI) * 96.0).ceil() as i32).max(2);
            ink.arc_n(c, mid, from, to, n);
            ink.stroke_path(colr(colour, 1.0), w);
        }
    }

    /// A ring gauge of two parts laid one after the other clockwise from the top around (cx, cy), `r` its outer
    /// radius and `thick` its width: `first` of it in `c1`, then `second` in `c2`, the rest in `track`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn ring2(&mut self, cx: f32, cy: f32, r: f32, thick: f32, first: f32, c1: C3, second: f32, c2: C3, track: C3) {
        self.mark_units(cy - r, 2.0 * r);
        if !self.drawing() {
            return;
        }
        let first = if first.is_finite() { first } else { 0.0 }.clamp(0.0, 1.0);
        let second = if second.is_finite() { second } else { 0.0 }.clamp(0.0, 1.0 - first);
        let c = self.p(cx, cy);
        let outer = r * self.s;
        let inner = (outer - thick * self.s).max(0.0);
        let (mid, w) = ((outer + inner) * 0.5, outer - inner);
        let tau = 2.0 * std::f32::consts::PI;
        let a0 = -std::f32::consts::PI * 0.5;
        let a1 = a0 + tau * first;
        let a2 = a1 + tau * second;
        self.arcs(c, mid, w, &[(a0, a1, c1), (a1, a2, c2), (a2, a0 + tau, track)]);
    }

    /// A bar with round ends: a `track` the whole width and `parts` laid on it from the left (each its share and
    /// colour), cut to the track's rounded outline.
    pub(super) fn segments(&mut self, x: f32, y: f32, w: f32, h: f32, parts: &[(f32, C3)], track: C3) {
        self.round_rect(x, y, w, h, h * 0.5, track, 0);
        if !self.drawing() || w <= 0.0 || h <= 0.0 {
            return;
        }
        let (p, q) = self.snapped(x, y, w, h);
        let r = ((q.y - p.y) * 0.5).min((q.x - p.x) * 0.5);
        let Some(ink) = self.ink.as_deref_mut() else { return };
        ink.path_rect(p, q, r, 0);
        let outline = ink.take_path();
        let mut at = 0.0f32;
        for &(share, colour) in parts {
            let share = if share.is_finite() { share.max(0.0) } else { 0.0 };
            let from = p.x + (q.x - p.x) * at.min(1.0);
            let to = p.x + (q.x - p.x) * (at + share).min(1.0);
            at += share;
            if to <= from {
                continue;
            }
            // The outline cut to from <= x <= to (Sutherland-Hodgman, one side at a time).
            let mut poly = outline.clone();
            for side in 0..2 {
                if poly.len() < 3 {
                    break;
                }
                let edge = if side == 0 { from } else { to };
                let inside = |v: Pos2| if side == 0 { v.x >= edge } else { v.x <= edge };
                let mut out = Vec::with_capacity(poly.len() + 2);
                for i in 0..poly.len() {
                    let (a, b) = (poly[i], poly[(i + 1) % poly.len()]);
                    if inside(a) {
                        out.push(a);
                    }
                    if inside(a) != inside(b) {
                        let t = (edge - a.x) / (b.x - a.x);
                        out.push(pos2(edge, a.y + (b.y - a.y) * t));
                    }
                }
                poly = out;
            }
            if poly.len() >= 3 {
                ink.convex(&poly, colr(colour, 1.0), false);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn bar(&mut self, x: f32, y: f32, w: f32, h: f32, part: f32, fill: C3, track: C3) {
        self.segments(x, y, w, h, &[(part, fill)], track);
    }

    /// A graph of `values` (oldest first) across w x h, `top` its top value: the area under the line in `area` at
    /// `area_a`, the line in `line`, the pixel columns that hold a spike in `spiked`; each pixel column shows the
    /// largest value that falls in it, so a single long frame is never lost between columns.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn graph(&mut self, x: f32, y: f32, w: f32, h: f32, values: &[f32], top: f32, line: C3, area: C3, area_a: f32, median: f32, spiked: C3, spike_bars: bool) {
        let n = values.len();
        if !self.drawing() || n == 0 || top <= 0.0 {
            return;
        }
        let s = self.s;
        let (gx0, gx1, gy1) = (x * s, (x + w) * s, (y + h) * s);
        let gy0 = y * s;
        let columns = im_round(gx1 - gx0).max(1.0) as usize;
        let height = gy1 - gy0;
        let at = |v: f32| gy1 - (v / top).clamp(0.0, 1.0) * height;
        let spike = |v: f32| v > 1.5 * median && v > 4.0;
        let thick = (s * 1.5).max(1.0);
        let (x0, y0) = (self.x0, self.y0);
        let Some(ink) = self.ink.as_deref_mut() else { return };
        let mut before: Option<f32> = None;
        for c in 0..columns {
            let (mut i0, mut i1) = (0usize, 0usize);
            if n > 1 {
                i0 = im_round(c as f32 * (n - 1) as f32 / columns as f32) as usize;
                i1 = i0.max(im_round((c + 1) as f32 * (n - 1) as f32 / columns as f32) as usize);
                i0 = i0.min(n - 1);
                i1 = i1.min(n - 1);
            }
            let mut v = f32::MIN;
            let mut spiky = false;
            for &value in &values[i0..=i1] {
                v = v.max(value);
                spiky = spiky || spike(value);
            }
            let py = at(v);
            let colx = x0 + (gx0 + c as f32).trunc();
            let colx1 = colx + 1.0;
            ink.rect_filled(pos2(colx, y0 + py.ceil()), pos2(colx1, y0 + gy1.ceil()), colr(area, area_a), 0.0, 0);
            // The F8 window: a spike also as a bar from the foot to its value.
            if spike_bars && spiky {
                ink.rect_filled(pos2(colx, y0 + py.ceil()), pos2(colx1, y0 + gy1.ceil()), colr(spiked, 0.55), 0.0, 0);
            }
            let (a, b) = match before {
                Some(b) => (b.min(py), b.max(py)),
                None => (py, py),
            };
            let (from, to) = (a - thick * 0.5, b + thick * 0.5);
            // Whole rows solid, the ends at their share of a row.
            for row in (from.floor() as i32)..(to.ceil() as i32) {
                let k = (to.min(row as f32 + 1.0) - from.max(row as f32)).clamp(0.0, 1.0);
                if k > 0.0 {
                    let colour = colr(if spiky { spiked } else { line }, k);
                    ink.rect_filled(pos2(colx, y0 + row as f32), pos2(colx1, y0 + row as f32 + 1.0), colour, 0.0, 0);
                }
            }
            before = Some(py);
        }
    }

    /// `t`'s width in units at `size` in `r`'s face.
    pub(super) fn width(&mut self, r: Role, size: f32, t: &str) -> f32 {
        let cap = self.cap(size);
        ink::measure(self.g, face(r), cap, t) / self.s
    }

    /// `t` with its top at y (its baseline BASELINE * size below, on a whole pixel) and its pen at x (on a whole
    /// pixel); its width.
    pub(super) fn write(&mut self, r: Role, x: f32, y: f32, size: f32, t: &str, c: C3) -> f32 {
        let base = self.base_of(y, size);
        self.write_base(r, x, base, size, t, c)
    }

    /// `t` on the baseline `base` (whole pixels from y0) with its pen at x; its width.
    pub(super) fn write_base(&mut self, r: Role, x: f32, base: f32, size: f32, t: &str, c: C3) -> f32 {
        let f = face(r);
        let cp = self.cap(size);
        let mut x = x;
        let mut kept = t.to_owned();
        // Within the bounds: moved in at the left, cut ("..") at the right.
        if self.lim0 > f32::MIN && x < self.lim0 {
            x = self.lim0;
        }
        if self.lim1 < f32::MAX && x + ink::measure(self.g, f, cp, &kept) / self.s > self.lim1 {
            kept = self.fit(r, size, &kept, self.lim1 - x);
        }
        if !kept.is_empty() {
            let (top, bottom) = self.glyph_ink(r, size, &kept);
            if bottom > top {
                self.mark(base + top, base + bottom);
            }
        }
        if !kept.is_empty() && self.drawing() {
            let px = im_round(self.x0 + x * self.s);
            let b = self.y0 + base;
            let size_px = self.g.size_for(f, cp);
            let capital_top = b - im_round(size_px * self.g.cap(f));
            ink::text(self.ink.as_deref_mut(), self.g, f, cp, px, capital_top, colr(c, 1.0), &kept);
        }
        ink::measure(self.g, f, cp, &kept) / self.s
    }

    /// The baseline `write` puts a text with its top at y on, whole pixels from y0.
    pub(super) fn base_of(&self, y: f32, size: f32) -> f32 {
        im_round((y + BASELINE * size) * self.s)
    }

    /// `t`'s ink above (negative) and below its baseline, pixels, at `size` in `r`'s face: its glyphs' boxes.
    pub(super) fn glyph_ink(&mut self, r: Role, size: f32, t: &str) -> (f32, f32) {
        let f = face(r);
        let cap = self.cap(size);
        let size_px = self.g.size_for(f, cap);
        self.g.ink(f, size_px, t)
    }

    /// A small label on a backing of `back` (a graph's scale), so the graph's lines do not run through it.
    pub(super) fn label(&mut self, x: f32, y: f32, size: f32, t: &str, c: C3, back: C3) -> f32 {
        let w = self.width(Role::Text, size, t);
        self.round_rect(x - 3.0, y + 1.0, w + 6.0, EM * size - 2.0, 3.0, back, 0);
        self.write(Role::Text, x, y, size, t, c)
    }
    pub(super) fn text(&mut self, x: f32, y: f32, size: f32, t: &str, c: C3) -> f32 {
        self.write(Role::Text, x, y, size, t, c)
    }
    pub(super) fn write_right(&mut self, r: Role, right: f32, y: f32, size: f32, t: &str, c: C3) -> f32 {
        let left = right - self.width(r, size, t);
        self.write(r, left, y, size, t, c);
        left
    }
    pub(super) fn text_right(&mut self, right: f32, y: f32, size: f32, t: &str, c: C3) -> f32 {
        self.write_right(Role::Text, right, y, size, t, c)
    }

    /// `t` cut to `w` units, its end then "..".
    pub(super) fn fit(&mut self, r: Role, size: f32, t: &str, w: f32) -> String {
        if self.width(r, size, t) <= w {
            return t.to_owned();
        }
        let starts: Vec<usize> = t.char_indices().map(|(i, _)| i).collect();
        for &at in starts.iter().rev() {
            let cut = format!("{}..", &t[..at]);
            if self.width(r, size, &cut) <= w {
                return cut;
            }
        }
        String::new()
    }
}

// ---- the plate and the corner panel ------------------------------------------------------------------------------

/// The plate's colour and the strength of its ground: grey (47, 51, 54) at 180/255 by default; the panel colour and
/// opacity picked in the menu where they differ from the defaults (the default look is the old one).
#[derive(Clone, Copy)]
pub(super) struct Plate {
    rgb: C3,
    k: f32,
}

impl Plate {
    pub(super) fn of(place: &Place) -> Plate {
        let rgb = if place.ground == DEFAULT_GROUND { [47, 51, 54] } else { place.ground };
        let k = (0.7 + 0.25 * place.opacity.clamp(0.0, 1.0)) / 0.825;
        Plate { rgb, k }
    }
}

/// The plate of the strips, the F9 panel and the F8 window: its colour over a soft black shadow (`k` the scale of its
/// spread), a white rim at 10/255 inside its edge, its `corners` rounded by `r` pixels.
#[allow(clippy::too_many_arguments)]
pub(super) fn mod_plate(ink: &mut Ink, plate: Plate, a: Pos2, b: Pos2, r: f32, corners: u8, k: f32, fade: f32) {
    for i in (1..=6).rev() {
        let i = i as f32;
        let e = i * 1.5 * k;
        let alpha = fade * 100.0 * 0.22 * (1.0 - i / 7.0) * (1.0 - i / 7.0);
        ink.rect_filled(pos2(a.x - e, a.y - e), pos2(b.x + e, b.y + e), [0, 0, 0, alpha as u8], r + e, corners);
    }
    let alpha = (180.0 * fade * plate.k).min(255.0);
    ink.rect_filled(a, b, [plate.rgb[0], plate.rgb[1], plate.rgb[2], alpha as u8], r, corners);
    ink.rect_stroke(a, b, [255, 255, 255, (10.0 * fade) as u8], r, 1.0, corners);
}

/// The padding around the content and between blocks, units; a row; a text's box at size 1.
pub(super) const PAD: f32 = 9.0;
const GAP: f32 = 9.0;
const ROW: f32 = 25.0;
pub(super) const TEXT_H: f32 = 18.0;
/// The top's and the foot's gap: half again the side's.
const VPAD: f32 = 1.5 * PAD;
const CORNER_INSET: f32 = 16.0;

/// A layout run on a canvas; its height.
pub(super) type Lay<'l> = dyn FnMut(&mut Canvas<'_>) -> f32 + 'l;

/// `lay` run at scale `s` with no ink (`lims` its text's bounds, `layout` its column and pitch): how far down to move
/// its drawing (whole pixels) so its ink's top stands `gap` pixels below the plate's top, and the plate's height that
/// leaves `gap` pixels under its ink's foot.
fn ink_height(g: &mut Glyphs, s: f32, gap: f32, lims: (f32, f32), layout: (f32, f32), lay: &mut Lay<'_>) -> (f32, f32) {
    let mut probe = Canvas::new(g, None, s);
    (probe.lim0, probe.lim1) = lims;
    (probe.column, probe.pitch) = layout;
    lay(&mut probe);
    if probe.ink_top > probe.ink_bottom {
        return (im_round(gap), im_round(2.0 * gap));
    }
    let shift = im_round(gap - probe.ink_top);
    (shift, im_round(shift + probe.ink_bottom + gap).max(1.0))
}

/// A panel's top and height as drawn, pixels, and its column (units): what the F8 window stacks under.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Drawn {
    pub y: f32,
    pub h: f32,
    pub column: f32,
}

/// A corner panel laid out by `lay`, as wide as `width_at` says at a scale (which sets the canvas's column), its
/// content `PAD` units from every edge of the plate by ink; its scale from `scale` smaller in eighths until it and its
/// inset fit, placed in its corner `margin` from the output's edges (`size` pixels), `stack` pixels at its edge taken
/// by a panel before it; on the plate, every text within its inner edges. Its box.
#[allow(clippy::too_many_arguments)]
pub(super) fn corner_panel(
    d: &mut Draw,
    g: &mut Glyphs,
    plate: Plate,
    width_at: &mut Lay<'_>,
    scale: f32,
    margin: f32,
    corner: (bool, bool),
    size: (f32, f32),
    lay: &mut Lay<'_>,
    stack: f32,
) -> Option<Drawn> {
    let (right, bottom) = corner;
    let (width, height) = (size.0, size.1 - stack);
    let mut measure = |g: &mut Glyphs, s: f32| {
        let mut probe = Canvas::new(g, None, s);
        let uw = width_at(&mut probe);
        let layout = (probe.column, probe.pitch);
        let fit = ink_height(g, s, VPAD * s, (PAD, uw - PAD), layout, lay);
        (uw, layout, fit)
    };
    let mut s = scale;
    let (mut uw, mut layout, mut fit) = measure(g, s);
    let fits = |k: f32, uw: f32, h: f32| (uw + 2.0 * CORNER_INSET) * k <= width && h + 2.0 * CORNER_INSET * k <= height;
    while s > 0.25 && !fits(s, uw, fit.1) {
        s -= 0.125;
        (uw, layout, fit) = measure(g, s);
    }
    let w = im_round(uw * s).max(1.0);
    let h = fit.1;
    if w > width || h > height {
        return None;
    }
    let m = im_round(margin).max(0.0);
    let (room_x, room_y) = (width - w, height - h);
    let x0 = if right { (room_x - m).max(0.0) } else { m.min(room_x) };
    let y0 = if bottom { (room_y - m).max(0.0) } else { m.min(room_y) + stack };
    let texture = g.texture(d.p.ctx());
    let mut back = Ink::new(texture, g);
    mod_plate(&mut back, plate, pos2(x0, y0), pos2(x0 + w, y0 + h), im_round(7.0 * s).max(3.0), ALL, s, 1.0);
    back.emit(&d.p, d.ppp, None);
    let mut front = Ink::new(texture, g);
    let ticking = {
        let mut c = Canvas::new(g, Some(&mut front), s);
        c.x0 = x0;
        c.y0 = y0 + fit.0;
        (c.lim0, c.lim1) = (PAD, uw - PAD);
        (c.column, c.pitch) = layout;
        c.now = d.now;
        lay(&mut c);
        c.ticking
    };
    if ticking {
        d.ticking = true;
    }
    front.emit(&d.p, d.ppp, Some(Rect::from_min_max(pos2(x0, y0), pos2(x0 + w, y0 + h))));
    Some(Drawn { y: y0, h, column: layout.0 })
}

// ---- the F9 panel ----------------------------------------------------------------------------------------------

/// The rings: a ring's middle from its row's left, from one ring's middle to the next, and the card's heading after
/// the processor's last ring.
const RING_IN: f32 = 26.0;
const RING_STEP: f32 = 60.0;
const RING_GAP: f32 = 18.0;
const STAT_LABELS: [&str; 6] = ["Avg ms", "1% low fps", "0.1% low fps", "Min ms", "Max ms", "99th pct ms"];
/// Text sizes: values, labels, small print.
pub(super) const VALUE_SIZE: f32 = 0.95;
pub(super) const LABEL: f32 = 0.85;
pub(super) const SMALL: f32 = 0.75;

/// The panel's figures as the old drawing had them: not known is NaN.
struct V<'a> {
    v: &'a PerfView,
    fps: f32,
    frame_ms: f32,
    shown_fps: f32,
    gpu_ms: f32,
    /// 0 none, 1 the card, 2 the processor.
    bound: i32,
    gpu_load: f32,
    game: (f32, f32),
    render: (f32, f32),
    submit: (f32, f32),
}

impl<'a> V<'a> {
    fn of(v: &'a PerfView) -> V<'a> {
        let nan = |o: Option<f32>| o.unwrap_or(f32::NAN);
        let pair = |o: Option<(f32, f32)>| o.unwrap_or((f32::NAN, f32::NAN));
        V {
            v,
            fps: nan(v.fps),
            frame_ms: nan(v.frame_ms),
            shown_fps: nan(v.shown_fps),
            gpu_ms: nan(v.gpu_ms),
            bound: match v.bound {
                None => 0,
                Some(Bound::Gpu) => 1,
                Some(Bound::Cpu) => 2,
            },
            gpu_load: v.gpu.load.as_ref().map_or(f32::NAN, |l| l.0),
            game: pair(v.game),
            render: pair(v.render),
            submit: pair(v.submit),
        }
    }
}

/// A section's title: a short bar in the accent, the title, and `right` at the right edge of the `w` units it has.
fn header(c: &mut Canvas<'_>, x: f32, y: f32, w: f32, title: &str, right: &str) -> f32 {
    c.round_rect(x, y + 3.0, 3.0, 14.0, 1.5, ACCENT, 0);
    let tw = c.write(Role::Strong, x + 10.0, y + 1.0, VALUE_SIZE, title, HEADING);
    if !right.is_empty() {
        let fitted = c.fit(Role::Text, LABEL, right, w - tw - 24.0);
        c.text_right(x + w, y + 2.5, LABEL, &fitted, TEXT);
    }
    y + 28.0
}

/// `t` ending at `right`, cut to `room` units.
#[allow(clippy::too_many_arguments)]
fn fitted_right(c: &mut Canvas<'_>, r: Role, right: f32, y: f32, size: f32, t: &str, colour: C3, room: f32) -> f32 {
    let fitted = c.fit(r, size, t, room.max(0.0));
    c.write_right(r, right, y, size, &fitted, colour)
}

/// A frame-time graph on a card, `values` oldest first: the top a round 10 ms above the longest (at least 30 fps's),
/// a line at its half, its scale and count on backings of the card's colour. Returns the median.
#[allow(clippy::too_many_arguments)]
pub(super) fn frame_graph(c: &mut Canvas<'_>, x: f32, y: f32, w: f32, gh: f32, values: &[f32], spike_bars: bool, what: &str) -> f32 {
    c.round_rect(x, y, w, gh, 6.0, CARD, 0);
    let mut sorted = values.to_vec();
    sorted.sort_by(f32::total_cmp);
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let longest = sorted.last().copied().unwrap_or(0.0);
    let top = ((longest.max(1000.0 / 30.0) * 1.1) / 10.0).ceil() * 10.0;
    let (gx, gy, gw, h) = (x + 4.0, y + 6.0, w - 8.0, gh - 10.0);
    c.rect(gx, gy + h / 2.0, gw, 0.75, mixc(CARD, LABEL_DIM, 0.25), 1.0);
    c.graph(gx, gy, gw, h, values, top, VALUE, ACCENT, 0.18, median, BAD, spike_bars);
    c.label(x + 8.0, y + 4.0, SMALL, &format!("{top:.0} ms"), LABEL_DIM, CARD);
    c.label(x + 8.0, gy + h / 2.0 + 2.0, SMALL, &format!("{:.0}", top / 2.0), LABEL_DIM, CARD);
    let count = format!("{} frames", values.len());
    let cw = c.width(Role::Text, SMALL, &count);
    c.label(x + w - 8.0 - cw, y + gh - 16.0, SMALL, &count, LABEL_DIM, CARD);
    if !what.is_empty() {
        let ww = c.width(Role::Text, SMALL, what);
        c.label(x + w - 8.0 - ww, y + 4.0, SMALL, what, LABEL_DIM, CARD);
    }
    median
}

/// The rate's line and the rings alone in F9's first step; `full` adds the graph and the statistics.
fn top_block(c: &mut Canvas<'_>, v: &V<'_>, x: f32, y: f32, full: bool) -> f32 {
    let column = c.column;
    // The rate, large; after it FPS, and the rate shown with frame generation.
    const BIG: f32 = 2.4;
    let fps = if v.fps.is_finite() { format!("{:.0}", v.fps) } else { "-".to_owned() };
    let big_base = c.base_of(y - 4.0, BIG);
    let after = x + c.write_base(Role::Big, x, big_base, BIG, &fps, HEADING) + 6.0;
    // The two small lines span the large figure's height, by their ink: FPS's capitals' top level with the figure's
    // digits' top, the shown rate on the figure's baseline.
    let digit_top = c.glyph_ink(Role::Big, BIG, "0").0;
    let caps_top = c.glyph_ink(Role::Text, LABEL, "FPS").0;
    let fps_w = c.write_base(Role::Text, after, big_base + digit_top - caps_top, LABEL, "FPS", VALUE);
    let mut label_end = after + fps_w;
    if v.shown_fps.is_finite() {
        let shown = format!("{:.0} shown", v.shown_fps);
        label_end = label_end.max(after + c.write_base(Role::Text, after, big_base, SMALL, &shown, GENERATED));
    }
    let frame = if v.frame_ms.is_finite() { format!("{} ms", ms(v.frame_ms)) } else { "- ms".to_owned() };
    fitted_right(c, Role::Strong, x + column, y, 1.3, &frame, HEADING, x + column - (after + fps_w) - 12.0);
    // The bound, as a pill, and the card's busy time per frame.
    let mut right = x + column;
    let tag = if v.bound == 1 { "GPU-bound" } else { "CPU-bound" };
    {
        let g = if v.gpu_ms.is_finite() { format!("GPU {} ms", ms(v.gpu_ms)) } else { String::new() };
        let gw = if g.is_empty() { 0.0 } else { c.width(Role::Text, LABEL, &g) };
        let pill = if v.bound != 0 { c.width(Role::Text, SMALL, tag) + 14.0 + 8.0 } else { 0.0 };
        // The card's figure only where it fits beside the pill.
        if !g.is_empty() && right - gw - pill >= label_end + 6.0 {
            right = c.write_right(Role::Text, right, y + 29.0, LABEL, &g, TEXT) - 8.0;
        }
    }
    if v.bound != 0 {
        let tw = c.width(Role::Text, SMALL, tag);
        if right - tw - 14.0 >= label_end + 6.0 {
            c.round_rect(right - tw - 14.0, y + 27.0, tw + 14.0, 19.0, 9.5, mixc(ACCENT, GROUND, 0.65), 0);
            c.text(right - tw - 7.0, y + 30.0, SMALL, tag, VALUE);
        }
    }
    let mut y = y + 52.0;
    if !full {
        return y;
    }
    // The graph: the last frames' times, a spike (half again the median and more) in its own colour.
    const GH: f32 = 72.0;
    frame_graph(c, x, y, column, GH, &v.v.graph, false, "");
    y += GH + 10.0;
    // The statistics of the last minute: three to a row, value over label.
    let s = v.v.stats;
    let warn_max = s.is_some_and(|s| s.max_ms > 2.0 * s.avg_ms.max(1.0));
    let rate = |f: Option<f32>| match f {
        Some(f) if f.is_finite() => format!("{f:.0}"),
        _ => "-".to_owned(),
    };
    let values: [String; 6] = match s {
        Some(s) => [ms(s.avg_ms), rate(s.low_1), rate(s.low_01), ms(s.min_ms), ms(s.max_ms), ms(s.p99_ms)],
        None => std::array::from_fn(|_| "-".to_owned()),
    };
    let pitch = c.pitch;
    for (i, value) in values.iter().enumerate() {
        let cx = x + (i % 3) as f32 * pitch;
        let cy = y + (i / 3) as f32 * 42.0;
        let room = if i % 3 == 2 { column - 2.0 * pitch } else { pitch - 6.0 };
        let value = c.fit(Role::Strong, 1.1, value, room);
        c.write(Role::Strong, cx, cy, 1.1, &value, if i == 4 && warn_max { FIXED } else { HEADING });
        let label = c.fit(Role::Text, SMALL, STAT_LABELS[i], room);
        c.text(cx, cy + 21.0, SMALL, &label, LABEL_DIM);
    }
    y + 2.0 * 42.0 + 4.0
}

/// A ring of a stage of the frame: its ms a frame in the middle ("15.2" over a small "ms"), `label` under it; the arc
/// its share of `scale`, the part of it the stage stood held (`held` ms) in red at its end.
#[allow(clippy::too_many_arguments)]
fn ms_gauge(c: &mut Canvas<'_>, cx: f32, y: f32, value: f32, held: f32, scale: f32, label: &str, colour: C3, culprit: bool) {
    // The ring that bounds the frame pulses to red twice a second.
    let colour = if culprit {
        c.ticking = true;
        let t = c.now as f32;
        mixc(colour, BAD, 0.5 + 0.5 * (t * 2.0 * std::f32::consts::PI * 2.0).sin())
    } else {
        colour
    };
    let known = value.is_finite();
    let h = if known && held.is_finite() { held.clamp(0.0, value) } else { 0.0 };
    let k = if scale > 0.0 { 1.0 / scale } else { 0.0 };
    c.ring2(cx, y + 28.0, 26.0, 6.0, if known { (value - h) * k } else { 0.0 }, colour, h * k, BAD, TRACK);
    let n = if known { ms(value) } else { "-".to_owned() };
    // The figure's baseline 1 unit under the middle, the unit's 10 under it.
    let nw = c.width(Role::Strong, LABEL, &n);
    c.write(Role::Strong, cx - nw / 2.0, y + 29.0 - BASELINE * LABEL, LABEL, &n, HEADING);
    if known {
        let mw = c.width(Role::Text, SMALL, "ms");
        c.text(cx - mw / 2.0, y + 39.0 - BASELINE * SMALL, SMALL, "ms", LABEL_DIM);
    }
    let lw = c.width(Role::Text, SMALL, label);
    c.text(cx - lw / 2.0, y + 60.0, SMALL, label, LABEL_DIM);
}

/// The card's name without its maker's words ("NVIDIA GeForce RTX 4070": "RTX 4070").
pub(crate) fn card_name(name: &str) -> String {
    let mut card = name;
    for maker in ["NVIDIA ", "AMD ", "Intel(R) ", "Intel "] {
        if let Some(rest) = card.strip_prefix(maker) {
            card = rest;
            break;
        }
    }
    for line in ["GeForce ", "Radeon ", "Arc "] {
        if let Some(rest) = card.strip_prefix(line) {
            card = rest;
            break;
        }
    }
    card.to_owned()
}

/// Where the card's heading and ring start from the row's left.
fn gpu_offset() -> f32 {
    RING_IN + 2.0 * RING_STEP + RING_IN + RING_GAP
}

/// The process's processor time a frame over all its threads: its share of all logical processors times their count
/// times the frame's time; NaN where not known.
fn cpu_total_ms(v: &V<'_>) -> f32 {
    if let Some(t) = v.v.cpu_total.filter(|t| t.is_finite()) {
        return t;
    }
    let each = v.v.cpu.each.len();
    let logical = if each > 0 { each as f32 } else { v.v.cpu.threads as f32 };
    if !v.v.cpu.process.is_finite() || logical <= 0.0 || !v.frame_ms.is_finite() {
        return f32::NAN;
    }
    v.v.cpu.process / 100.0 * logical * v.frame_ms
}

fn total_text(total: f32) -> String {
    if total.is_finite() { format!("{} ms", ms(total)) } else { "- ms".to_owned() }
}

/// The frame's stages on the processor, Game, Render and Submit, each a ring of its ms (Game and Render with the part
/// their threads stood held in red), and the card's ring of its ms beside them, on one scale; beside CPU the process's
/// processor time a frame over all its threads, beside GPU the card's busy time a frame.
fn rings_row(c: &mut Canvas<'_>, v: &V<'_>, x: f32, y: f32) -> f32 {
    let column = c.column;
    let gpu_x = x + gpu_offset();
    {
        let total = total_text(cpu_total_ms(v));
        let with = format!("{total} total");
        let room = gpu_x - 16.0 - x - (10.0 + c.width(Role::Strong, VALUE_SIZE, "CPU") + 24.0);
        let right = if c.width(Role::Text, LABEL, &with) <= room { with } else { total };
        header(c, x, y, gpu_x - 16.0 - x, "CPU", &right);
    }
    {
        let g = total_text(v.gpu_ms);
        let room = x + column - gpu_x - (10.0 + c.width(Role::Strong, VALUE_SIZE, "GPU") + 24.0);
        let right = if c.width(Role::Text, LABEL, &g) <= room { g } else { String::new() };
        header(c, gpu_x, y, x + column - gpu_x, "GPU", &right);
    }
    let y = y + 28.0;
    // The one holding the frame back: the card when it bounds it, else the longest of the processor's three.
    let mut culprit = -1;
    if v.bound == 1 {
        culprit = 3;
    } else if v.bound != 0 {
        let s3 = [v.game.0, v.render.0, v.submit.0];
        let mut best = 0.0;
        for (i, s) in s3.iter().enumerate() {
            if s.is_finite() && *s > best {
                best = *s;
                culprit = i as i32;
            }
        }
    }
    let scale = v.v.ring_scale;
    ms_gauge(c, x + RING_IN, y, v.game.0, v.game.1, scale, "Game", ACCENT, culprit == 0);
    ms_gauge(c, x + RING_IN + RING_STEP, y, v.render.0, v.render.1, scale, "Render", ACCENT, culprit == 1);
    ms_gauge(c, x + RING_IN + 2.0 * RING_STEP, y, v.submit.0, 0.0, scale, "Submit", ACCENT, culprit == 2);
    let busy = if v.gpu_load.is_finite() { format!("{:.0}% busy", v.gpu_load) } else { "GPU".to_owned() };
    ms_gauge(c, gpu_x + RING_IN, y, v.gpu_ms, 0.0, scale, &busy, VALUE, culprit == 3);
    y + 78.0
}

/// The first of `forms` no wider than `room` at the small size, else the last.
fn shortest(c: &mut Canvas<'_>, forms: &[String], room: f32) -> String {
    for f in forms {
        if c.width(Role::Text, SMALL, f) <= room {
            return f.clone();
        }
    }
    forms.last().cloned().unwrap_or_default()
}

/// RAM and VRAM: a line each (the name, its figures against the right edge) and a bar under it.
fn memory_lines(c: &mut Canvas<'_>, v: &V<'_>, x: f32, y: f32) -> f32 {
    let column = c.column;
    let [ws, commit, used, total] = v.v.ram;
    let rw = c.write(Role::Strong, x, y + 1.0, VALUE_SIZE, "RAM", HEADING);
    // The panel no wider than its rings and figures need; the words shorten to fit (the words first, then the commit).
    let (gws, gc, gu, gt) = (gb(ws), gb(commit), gb(used), gb(total));
    let forms = [
        format!("{gws:.1} GB{DOT}commit {gc:.1}{DOT}system {gu:.1} / {gt:.1} GB"),
        format!("{gws:.1}{DOT}commit {gc:.1}{DOT}{gu:.1}/{gt:.1} GB"),
        format!("{gws:.1}{DOT}cm {gc:.1}{DOT}{gu:.1}/{gt:.1}"),
        format!("{gws:.1}{DOT}{gu:.1}/{gt:.1} GB"),
    ];
    let line = shortest(c, &forms, column - rw - 12.0);
    fitted_right(c, Role::Text, x + column, y + 3.0, SMALL, &line, LABEL_DIM, column - rw - 12.0);
    let mut y = y + ROW;
    let of = |b: u64| if total > 0 { b as f32 / total as f32 } else { 0.0 };
    c.segments(x, y, column, 8.0, &[(of(ws), ACCENT), (of(used.saturating_sub(ws)), mixc(ACCENT, TRACK, 0.6))], TRACK);
    y += 18.0;
    // VRAM: in use, the budget (a mark) and all of it.
    if let Some((vu, budget, vt)) = v.v.vram {
        let vw = c.write(Role::Strong, x, y + 1.0, VALUE_SIZE, "VRAM", HEADING);
        let (gvu, gbu, gvt) = (gb(vu), gb(budget), gb(vt));
        let forms = [
            format!("{gvu:.1} GB{DOT}budget {gbu:.1}{DOT}total {gvt:.1} GB"),
            format!("{gvu:.1}{DOT}budget {gbu:.1}{DOT}{gvt:.1} GB"),
            format!("{gvu:.1}{DOT}bg {gbu:.1}{DOT}{gvt:.1}"),
            format!("{gvu:.1}/{gvt:.1} GB"),
        ];
        let line = shortest(c, &forms, column - vw - 12.0);
        fitted_right(c, Role::Text, x + column, y + 3.0, SMALL, &line, if vu > budget { FIXED } else { LABEL_DIM }, column - vw - 12.0);
        y += ROW;
        let scale = vt.max(vu).max(1) as f32;
        c.bar(x, y, column, 8.0, vu as f32 / scale, VALUE, TRACK);
        c.rect(x + column * (budget as f32 / scale).min(1.0) - 1.0, y - 3.0, 2.0, 14.0, HEADING, 1.0);
        y += 18.0;
    }
    y
}

/// The processor's name without its maker's marks and trailing words ("AMD Ryzen 9 7950X3D 16-Core Processor": "AMD
/// Ryzen 9 7950X3D").
pub(crate) fn cpu_short(name: &str) -> String {
    let mut cpu = name.to_owned();
    for mark in ["(R)", "(TM)", "(tm)"] {
        cpu = cpu.replace(mark, "");
    }
    for tail in [" Processor", " CPU"] {
        if let Some(at) = cpu.find(tail) {
            cpu.truncate(at);
        }
    }
    if let Some(core) = cpu.find("-Core") {
        let start = cpu[..core].rfind(' ').unwrap_or(0);
        cpu.truncate(start);
    }
    while cpu.ends_with(' ') {
        cpu.pop();
    }
    while cpu.contains("  ") {
        cpu = cpu.replacen("  ", " ", 1);
    }
    cpu
}

/// The processor's and the card's names, one dim line at the panel's foot, cut to the column.
fn names_line(c: &mut Canvas<'_>, v: &V<'_>, x: f32, y: f32) -> f32 {
    let cpu = cpu_short(&v.v.cpu.name);
    let gpu = card_name(&v.v.gpu.name);
    let mut line = cpu;
    if !gpu.is_empty() {
        if !line.is_empty() {
            line += DOT;
        }
        line += &gpu;
    }
    if line.is_empty() {
        return y;
    }
    let column = c.column;
    let fitted = c.fit(Role::Text, SMALL, &line, column);
    c.text(x, y, SMALL, &fitted, LABEL_DIM);
    y + TEXT_H * SMALL
}

/// The panel's column at the canvas's scale (set on it with the statistics' pitch): as wide as the statistics' grid
/// at its closest, the card's ring with its "busy" word, and the frame block's top line need.
fn stats_column(c: &mut Canvas<'_>, v: &PerfView) -> f32 {
    let figure = c.width(Role::Strong, 1.1, "000.0");
    let widest = |c: &mut Canvas<'_>, col: usize| {
        let mut w = figure;
        for label in STAT_LABELS.iter().skip(col).step_by(3) {
            w = w.max(c.width(Role::Text, SMALL, label));
        }
        w
    };
    let w3 = widest(c, 2);
    // The grid at its closest: the first two columns as wide as their widest, 14 apart.
    let grid = widest(c, 0).max(widest(c, 1)) * 2.0 + 2.0 * 14.0 + w3;
    let left = c.width(Role::Big, 2.4, "000") + 6.0 + c.width(Role::Text, LABEL, "FPS").max(c.width(Role::Text, SMALL, "000 shown"));
    let busy_half = 0.5 * c.width(Role::Text, SMALL, "100% busy");
    let ring_end = gpu_offset() + RING_IN + RING_IN.max(busy_half);
    let least_head = left + 12.0 + c.width(Role::Strong, 1.3, "000.0 ms");
    let column = if v.compact { ring_end.max(least_head).ceil() } else { grid.max(ring_end).max(least_head).ceil() };
    // The grid's pitch: its third column ending at the right padding.
    c.column = column;
    c.pitch = (column - w3) / 2.0;
    column
}

/// The panel's parts; its height.
fn lay_out(c: &mut Canvas<'_>, v: &V<'_>) -> f32 {
    let x = PAD;
    // (The large rate's capitals stand 2 units above the block's top: the block starts lower by that.)
    let left = top_block(c, v, x, PAD + 2.0, !v.v.compact);
    let y = rings_row(c, v, x, left + GAP);
    if v.v.compact {
        return y - 4.0 + PAD;
    }
    let y = memory_lines(c, v, x, y + GAP);
    // (The last bar's foot is 10 units above the returned row.)
    let y = names_line(c, v, x, y - 10.0 + GAP);
    y + PAD
}

/// The frame's size in pixels.
pub(super) fn frame_size(d: &Draw) -> (f32, f32) {
    ((d.screen.width() * d.ppp).round(), (d.screen.height() * d.ppp).round())
}

/// The F9 panel's box when it was last drawn (the tests stack the F8 window under it, as the old previews did).
#[cfg(test)]
pub(crate) static LAST_F9: std::sync::Mutex<Option<Drawn>> = std::sync::Mutex::new(None);

/// Draws the panel, or its compact step (a strip); the panel's box when it was drawn (the F8 window stacks under it).
pub(crate) fn draw(d: &mut Draw, g: &mut Glyphs, perf: Option<&Perf>, place: &Place, motion: &mut StripMotion) -> Option<Drawn> {
    let Some(perf) = perf else {
        motion.at[STRIP_RATE] = None;
        return None;
    };
    if !g.ready() {
        return None;
    }
    let view = &perf.view;
    if view.compact {
        super::strip::compact(d, g, view, place, motion);
        return None;
    }
    motion.at[STRIP_RATE] = None;
    let v = V::of(view);
    let size = frame_size(d);
    let drawn = corner_panel(
        d,
        g,
        Plate::of(place),
        &mut |c: &mut Canvas<'_>| 2.0 * PAD + stats_column(c, view),
        place.panel_scale,
        place.margin,
        (place.right != 0, place.bottom != 0),
        size,
        &mut |c: &mut Canvas<'_>| lay_out(c, &v),
        0.0,
    );
    #[cfg(test)]
    if drawn.is_some() {
        *LAST_F9.lock().unwrap_or_else(|e| e.into_inner()) = drawn;
    }
    drawn
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_short() {
        assert_eq!(cpu_short("AMD Ryzen 9 7950X3D 16-Core Processor"), "AMD Ryzen 9 7950X3D");
        assert_eq!(cpu_short("Intel(R) Core(TM) i9-13900K CPU @ 3.00GHz"), "Intel Core i9-13900K");
        assert_eq!(card_name("NVIDIA GeForce RTX 3070"), "RTX 3070");
        assert_eq!(card_name("AMD Radeon RX 7900 XTX"), "RX 7900 XTX");
    }

    #[test]
    fn the_old_colours() {
        assert_eq!(VALUE, [239, 138, 191]);
        assert_eq!(CARD, [24, 25, 30]);
        assert_eq!(colr(HEADING, 1.0)[3], 237);
        assert_eq!(mixc(ACCENT, GROUND, 0.65), [88, 18, 58]);
    }
}
