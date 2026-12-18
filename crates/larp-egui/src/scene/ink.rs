//! The shapes of the old ImGui drawing (Dear ImGui 1.93's `ImDrawList`, as the panels used it), made here in the
//! frame's pixels as one egui mesh on the glyphs' atlas, vertex for vertex as ImGui made them: filled rectangles (on
//! whole pixels: square ones as two triangles, rounded ones as nine slices with ImGui's baked corners), other
//! rectangles and convex outlines with ImGui's smoothed edge (a pixel wide, half in, half out), strokes as ImGui lays
//! them (centred, or inside a closed outline) on its baked line textures, arcs and circles with ImGui's points (its
//! table of 48 directions and its count of segments for a radius), and text: the glyphs on whole pixels.
//!
//! ImGui's line textures and rounded corners are baked into the atlas here as ImGui bakes them into its own ([`bake`],
//! next to the white texels the shapes take their colour from), so a shape's pixels come out as ImGui's did.
//!
//! Colours are ImGui's: straight (not premultiplied), sRGB, a smoothed edge the same colour with no alpha. The mesh is
//! drawn between `super::Straight` marks, blended as ImGui blended (in linear light where the card can, `gpu`).
//!
//! (Not as ImGui: an outline stroked on whole pixels with whole rounding, the plates' faint rim, is stroked on the
//! line textures here; ImGui 1.93 draws its corners from baked stroke corners. The rim's alpha is 10 of 255.)

use egui::epaint::{Mesh, TextureId, Vertex};
use egui::{Color32, Pos2, Rect, Shape, pos2};

use crate::dwrite::{Face, Glyphs};

/// A colour as ImGui's vertices held it: red, green, blue, alpha; straight, sRGB.
pub(crate) type Col = [u8; 4];

/// ImGui's `IM_ROUND`: half up, then toward zero (for the positive values it is meant for, the nearest whole).
pub(crate) fn im_round(v: f32) -> f32 {
    (v + 0.5).trunc()
}

/// The corners a rectangle rounds (ImGui's `ImDrawFlags_Round*`; none of them given: all).
pub(crate) const TL: u8 = 1;
pub(crate) const TR: u8 = 2;
pub(crate) const BL: u8 = 4;
pub(crate) const BR: u8 = 8;
pub(crate) const ALL: u8 = TL | TR | BL | BR;
pub(crate) const TOP: u8 = TL | TR;
pub(crate) const BOTTOM: u8 = BL | BR;
const LEFT: u8 = TL | BL;
const RIGHT: u8 = TR | BR;

/// The largest error a circle's segments may make, pixels (ImGui's `CircleTessellationMaxError`).
const CIRCLE_ERROR: f32 = 0.30;
/// The directions of ImGui's quick arcs (`IM_DRAWLIST_ARCFAST_TABLE_SIZE`).
const ARC_FAST: i32 = 48;
/// The width of a smoothed edge, pixels (ImGui's fringe at a framebuffer scale of 1).
const FRINGE: f32 = 1.0;
/// Miter limits (`IM_POLYLINE_MITER_LIMIT`, `IM_POLYLINE_MITER_ANGLE_LIMIT`).
const MITER_LIMIT: f32 = 4.0;
const MITER_ANGLE_LIMIT: f32 = -0.999_961_9;

// ---- the baked tables (ImGui's `ImFontAtlasBuildUpdateTexDataLines` and `...Corners`, the filled ones) -----------

/// The white block at the atlas's corner: 2 x 2 texels.
const WHITE: usize = 2;
/// ImGui's line textures: widths 0 to 32 a row each, then 13 finer rows for 1 to 4 pixels; 34 texels a row.
const LINES_WIDTH_MAX: usize = 32;
const LINES_SAMPLES: usize = 4;
const LINES_DETAILED: usize = (4 - 1) * LINES_SAMPLES + 1;
const LINES_W: usize = LINES_WIDTH_MAX + 2;
const LINES_AT: [usize; 2] = [0, WHITE + 2];
/// ImGui's filled corners: radius 1 to 16, each (r + 1) square with a texel's border.
const CORNERS_MAX: usize = 16;
const CORNERS_AT: [usize; 2] = [0, LINES_AT[1] + LINES_WIDTH_MAX + 1 + LINES_DETAILED + 2];
/// The rows of the atlas the tables take; the glyphs' shelves start under them.
pub(crate) const BAKED_ROWS: usize = CORNERS_AT[1] + CORNERS_MAX + 3 + 1;

/// Writes the white block, the line textures and the filled corners into an atlas of `side` texels a row (coverage).
pub(crate) fn bake(cov: &mut [u8], side: usize) {
    for y in 0..WHITE {
        for x in 0..WHITE {
            cov[y * side + x] = 255;
        }
    }
    let [lx, ly] = LINES_AT;
    for n in 0..=LINES_WIDTH_MAX {
        let pad_left = (LINES_W - n) / 2;
        for i in 0..n {
            cov[(ly + n) * side + lx + pad_left + i] = 255;
        }
    }
    let ramp: [u8; LINES_SAMPLES] = std::array::from_fn(|i| ((i as f32 / LINES_SAMPLES as f32) * 255.0) as u8);
    for n in 0..LINES_DETAILED {
        let row = &mut cov[(ly + LINES_WIDTH_MAX + 1 + n) * side + lx..][..LINES_W];
        let mut i = 0;
        for r in ramp {
            row[i] = r;
            i += 1;
        }
        for _ in 0..1 + n {
            row[i] = 255;
            i += 1;
        }
        for r in ramp.iter().rev() {
            row[i] = *r;
            i += 1;
        }
    }
    let [cx, cy] = CORNERS_AT;
    let mut x = cx;
    for n in 0..CORNERS_MAX {
        let rounding = n + 1;
        let size = rounding + 1;
        let lines = corner_geometry(1.0 + rounding as f32, rounding as f32);
        for ly in 0..size + 2 {
            for lx in 0..size + 2 {
                let (px, py) = (lx as f32 + 0.5, ly as f32 + 0.5);
                let d = lines.iter().map(|(nx, ny, dist)| nx * px + ny * py + dist).fold(f32::MIN, f32::max);
                cov[(cy + ly) * side + x + lx] = ((1.0 - (d + 0.5)).clamp(0.0, 1.0) * 255.0) as u8;
            }
        }
        x += size + 2;
    }
}

/// A rounded corner's outline as half spaces (normal, distance), its centre at (c, c) (`InitCornerGeometry`).
fn corner_geometry(c: f32, rounding: f32) -> Vec<(f32, f32, f32)> {
    let (step, count) = corner_step(segments_calc(rounding));
    let mut points = vec![(c - rounding, c + 1.0)];
    let da = (step as f32 / ARC_FAST as f32) * std::f32::consts::PI * 2.0;
    let mut a = std::f32::consts::PI;
    for _ in 0..=count {
        points.push((c + a.cos() * rounding, c + a.sin() * rounding));
        a += da;
    }
    points.push((c + 1.0, c - rounding));
    points
        .windows(2)
        .map(|w| {
            let (dx, dy) = (w[1].0 - w[0].0, w[1].1 - w[0].1);
            let inv = 1.0 / (dx * dx + dy * dy).sqrt();
            let (nx, ny) = (dy * inv, -dx * inv);
            (nx, ny, -(w[0].0 * nx + w[0].1 * ny))
        })
        .collect()
}

/// A filled corner's place in the atlas (texels): its image's first and last texel corners (`TexUvCorners`).
fn corner_uv(rounding: usize) -> [f32; 4] {
    let n = rounding - 1;
    let x = CORNERS_AT[0] + (0..n).map(|i| i + 4).sum::<usize>();
    let size = (rounding + 1) as f32;
    let (x, y) = (x as f32 + 1.0, CORNERS_AT[1] as f32 + 1.0);
    [x, y, x + size, y + size]
}

/// ImGui's segments for a whole circle of `r` (`IM_DRAWLIST_CIRCLE_AUTO_SEGMENT_CALC`).
fn segments_calc(r: f32) -> i32 {
    let n = (std::f32::consts::PI / (1.0 - CIRCLE_ERROR.min(r) / r).acos()).ceil() as i32;
    (((n + 1) / 2) * 2).clamp(4, 512)
}

/// ImGui's segments for a whole circle of `radius`, through its table of whole radii (`_CalcCircleAutoSegmentCount`).
fn auto_segments(radius: f32) -> i32 {
    let at = (radius + 0.999) as i32;
    if (0..64).contains(&at) {
        if at == 0 { ARC_FAST } else { segments_calc(at as f32) }
    } else {
        segments_calc(radius)
    }
}

/// The radius past which ImGui's arcs stop using its table (`ArcFastRadiusCutoff`).
fn arc_fast_cutoff() -> f32 {
    CIRCLE_ERROR / (1.0 - (std::f32::consts::PI / ARC_FAST as f32).cos())
}

/// A direction of the table: `i` of 48 parts of a turn from east, clockwise on the screen.
fn arc_fast_dir(i: i32) -> (f32, f32) {
    let a = (i as f32 * 2.0 * std::f32::consts::PI) / ARC_FAST as f32;
    (a.cos(), a.sin())
}

/// A corner's step through the table and its steps for a quarter (`CalcCornerArcStepAndCount`).
fn corner_step(segments: i32) -> (i32, i32) {
    let mut step = (ARC_FAST / segments).clamp(1, ARC_FAST / 4);
    let count = (ARC_FAST / 4) / step;
    if step * count != ARC_FAST / 4 {
        step = (ARC_FAST / 4) / count;
    }
    (step, count)
}

fn has_rounding(r: f32) -> bool {
    r >= 0.25 * FRINGE
}

fn whole(v: f32) -> bool {
    v.trunc() == v
}

fn times_alpha(c: Col, k: f32) -> Col {
    [c[0], c[1], c[2], (f32::from(c[3]) * k) as u8]
}

/// A rectangle's rounding held to its size (ImGui's: half the side where two corners of it round, less a pixel).
fn held_rounding(r: f32, w: f32, h: f32, corners: u8) -> f32 {
    let half_x = corners & TOP == TOP || corners & BOTTOM == BOTTOM;
    let half_y = corners & LEFT == LEFT || corners & RIGHT == RIGHT;
    r.min(w.abs() * if half_x { 0.5 } else { 1.0 } - 1.0).min(h.abs() * if half_y { 0.5 } else { 1.0 } - 1.0)
}

/// Where a stroke lies against its path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Side {
    /// Across it, half each side (ImGui's `StrokeCenter`, the open paths').
    Center,
    /// Inside a closed outline (ImGui's `StrokeInside`, `AddRect`'s and `AddCircle`'s).
    Inside,
}

/// The shapes and text of a part, in pixels.
pub(crate) struct Ink {
    mesh: Mesh,
    /// The atlas's side, for the texels' places in it.
    side: f32,
    path: Vec<Pos2>,
}

impl Ink {
    pub(crate) fn new(texture: TextureId, glyphs: &Glyphs) -> Ink {
        Ink { mesh: Mesh::with_texture(texture), side: glyphs.side(), path: Vec::new() }
    }

    /// Adds the mesh to `p` (points), clipped to `clip` (pixels; the painter's own clip when `None`).
    pub(crate) fn emit(mut self, p: &egui::Painter, ppp: f32, clip: Option<Rect>) {
        if self.mesh.indices.is_empty() {
            return;
        }
        let k = 1.0 / ppp;
        for v in &mut self.mesh.vertices {
            v.pos = pos2(v.pos.x * k, v.pos.y * k);
        }
        let painter = match clip {
            Some(c) => p.with_clip_rect(Rect::from_min_max(pos2(c.min.x * k, c.min.y * k), pos2(c.max.x * k, c.max.y * k))),
            None => p.clone(),
        };
        painter.add(Shape::mesh(self.mesh));
    }

    /// A texel's corner in the atlas as a texture coordinate.
    fn uv(&self, x: f32, y: f32) -> Pos2 {
        pos2(x / self.side, y / self.side)
    }

    fn white(&self) -> Pos2 {
        self.uv(WHITE as f32 * 0.5, WHITE as f32 * 0.5)
    }

    fn vertex(&mut self, x: f32, y: f32, uv: Pos2, c: Col) -> u32 {
        let i = self.mesh.vertices.len() as u32;
        // (The bytes as they are: the panels' colours are straight, `gpu` blends them so.)
        self.mesh.vertices.push(Vertex { pos: pos2(x, y), uv, color: Color32::from_rgba_premultiplied(c[0], c[1], c[2], c[3]) });
        i
    }

    fn tri(&mut self, a: u32, b: u32, c: u32) {
        self.mesh.indices.extend([a, b, c]);
    }

    /// A rectangle, no smoothing (`PrimRect`).
    pub(crate) fn prim_rect(&mut self, a: Pos2, c: Pos2, col: Col) {
        let uv = self.white();
        let i = self.vertex(a.x, a.y, uv, col);
        self.vertex(c.x, a.y, uv, col);
        self.vertex(c.x, c.y, uv, col);
        self.vertex(a.x, c.y, uv, col);
        self.tri(i, i + 1, i + 2);
        self.tri(i, i + 2, i + 3);
    }

    /// A glyph's quad: `x, y` its top left on the frame, `at` its place in the atlas, both `w` x `h` pixels.
    pub(crate) fn glyph(&mut self, x: f32, y: f32, w: f32, h: f32, at: [u16; 2], col: Col) {
        let (u0, v0) = (f32::from(at[0]), f32::from(at[1]));
        let (t0, t1) = (self.uv(u0, v0), self.uv(u0 + w, v0 + h));
        let i = self.vertex(x, y, t0, col);
        self.vertex(x + w, y, pos2(t1.x, t0.y), col);
        self.vertex(x + w, y + h, t1, col);
        self.vertex(x, y + h, pos2(t0.x, t1.y), col);
        self.tri(i, i + 1, i + 2);
        self.tri(i, i + 2, i + 3);
    }

    /// A convex outline filled, clockwise, its edge smoothed (`AddConvexPolyFilled`); `miter`: its corners all mitred
    /// (`ImDrawFlags_JoinMiter`), else very sharp ones bevelled.
    pub(crate) fn convex(&mut self, points: &[Pos2], col: Col, miter: bool) {
        let n = points.len();
        if n < 3 || col[3] == 0 {
            return;
        }
        let uv = self.white();
        let half = FRINGE * 0.5;
        let trans = [col[0], col[1], col[2], 0];
        let mut normals = vec![(0.0f32, 0.0f32); n];
        let mut lengths = vec![0.0f32; n];
        let mut i0 = n - 1;
        for i1 in 0..n {
            let (p0, p1) = (points[i0], points[i1]);
            let (mut dx, mut dy) = (p1.x - p0.x, p1.y - p0.y);
            let d2 = dx * dx + dy * dy;
            if d2 > 0.0 {
                let inv = 1.0 / d2.sqrt();
                dx *= inv;
                dy *= inv;
            }
            normals[i0] = (dy, -dx);
            lengths[i0] = d2;
            i0 = i1;
        }
        let inner = self.mesh.vertices.len() as u32;
        for p in points {
            self.vertex(p.x, p.y, uv, col);
        }
        let first_index = self.mesh.indices.len();
        let mut prev_outer = 0u32;
        let mut bevels = 0;
        let mut i0 = n - 1;
        for i1 in 0..n {
            let p1 = points[i1];
            let (n0, n1) = (normals[i0], normals[i1]);
            let cos = n0.0 * n1.0 + n0.1 * n1.1;
            let scale = (1.0 / (1.0 + cos.max(MITER_ANGLE_LIMIT))).min(1000.0);
            let (mut mx, mut my) = ((n0.0 + n1.0) * scale, (n0.1 + n1.1) * scale);
            let dist2 = mx * mx + my * my;
            let bevel = !miter && dist2 > MITER_LIMIT * MITER_LIMIT;
            if bevel {
                let limit = lengths[i0].max(lengths[i1]);
                let reach = dist2 * half * half;
                if reach > limit {
                    let k = (limit / reach).sqrt();
                    mx *= k;
                    my *= k;
                }
            }
            mx *= half;
            my *= half;
            self.mesh.vertices[inner as usize + i1].pos = pos2(p1.x - mx, p1.y - my);
            let (prev_inner, this_inner) = (inner + i0 as u32, inner + i1 as u32);
            let mut outer = self.mesh.vertices.len() as u32;
            if bevel && bevels < 2 {
                bevels += 1;
                self.vertex(p1.x + n0.0 * half, p1.y + n0.1 * half, uv, trans);
                self.vertex(p1.x + n1.0 * half, p1.y + n1.1 * half, uv, trans);
                self.tri(prev_outer, outer, this_inner);
                self.tri(prev_outer, this_inner, prev_inner);
                self.tri(outer, outer + 1, this_inner);
                outer += 1;
            } else {
                self.vertex(p1.x + mx, p1.y + my, uv, trans);
                self.tri(prev_outer, outer, this_inner);
                self.tri(prev_outer, this_inner, prev_inner);
            }
            prev_outer = outer;
            i0 = i1;
        }
        // The first edge joins the last outer vertex.
        self.mesh.indices[first_index] = prev_outer;
        self.mesh.indices[first_index + 3] = prev_outer;
        for i in 2..n as u32 {
            self.tri(inner, inner + i - 1, inner + i);
        }
    }

    /// The line texture for a stroke `thickness` pixels wide (at least 1): its texture's ends (u0, u1, v, texels)
    /// and the fringe (`_SelectLineTexture`).
    fn line_texture(&self, thickness: f32) -> (f32, f32, f32, f32) {
        let [lx, ly] = LINES_AT.map(|v| v as f32);
        if thickness <= 4.0 {
            let n = ((thickness - 1.0) * LINES_SAMPLES as f32 + 0.5) as usize;
            let width = 1 + n;
            let row = ly + (LINES_WIDTH_MAX + 1 + n) as f32;
            let u0 = lx + 0.5;
            let u1 = lx - 0.5 + (LINES_SAMPLES * 2 + width) as f32;
            let inv = 1.0 / (1.0 + n as f32 / LINES_SAMPLES as f32);
            (u0, u1, row + 0.5, FRINGE * thickness * inv)
        } else {
            let n = if thickness < LINES_WIDTH_MAX as f32 - 1.5 { (thickness + 0.5) as usize } else { LINES_WIDTH_MAX - 1 };
            let pad_left = ((LINES_W - n) / 2) as f32;
            let u0 = lx + pad_left - 0.5;
            let u1 = lx + pad_left + n as f32 + 0.5;
            (u0, u1, ly + n as f32 + 0.5, FRINGE * thickness / n as f32)
        }
    }

    /// A stroke `thickness` wide along `points` (closed or open, butt ends), on `side` of it, on ImGui's line
    /// textures (`_AddPolyline`): `miter` its joins all mitred, else very sharp ones bevelled; `max_inner` holds its
    /// inner reach (a circle's).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn polyline(&mut self, points: &[Pos2], col: Col, thickness: f32, closed: bool, miter: bool, side: Side, max_inner: f32) {
        let n = points.len();
        if n < 2 || col[3] == 0 {
            return;
        }
        let (mut col, mut thickness) = (col, thickness);
        if thickness < 1.0 {
            if thickness < 1.0 / 255.0 {
                return;
            }
            col = times_alpha(col, thickness);
            thickness = FRINGE;
        }
        let mut normals = vec![(0.0f32, 0.0f32); n];
        let mut lengths = vec![0.0f32; n];
        let normal = |a: Pos2, b: Pos2| {
            let (dx, dy) = (b.x - a.x, b.y - a.y);
            let d2 = dx * dx + dy * dy;
            let inv = if d2 > 0.0 { 1.0 / d2.sqrt() } else { 0.0 };
            ((-dy * inv, dx * inv), d2)
        };
        for i in 0..n - 1 {
            (normals[i], lengths[i]) = normal(points[i], points[i + 1]);
        }
        if closed {
            (normals[n - 1], lengths[n - 1]) = normal(points[n - 1], points[0]);
        } else {
            normals[n - 1] = normals[n - 2];
        }
        let (tu0, mut tu1, tv, fringe) = self.line_texture(thickness);
        let t0 = match side {
            Side::Center => (thickness + fringe) * 0.5,
            Side::Inside => fringe * 0.5,
        };
        let mut t1 = thickness + fringe - t0;
        let ratio = t0 / (t0 + t1);
        let uv2 = self.uv(tu0 + (tu1 - tu0) * ratio, tv);
        if t1 > max_inner {
            t1 = max_inner;
            let s = (t0 + t1) / (thickness + fringe);
            tu1 = tu0 + (tu1 - tu0) * s;
        }
        let (uv0, uv1) = (self.uv(tu0, tv), self.uv(tu1, tv));
        let mut base: u32;
        let (mut at, end) = if closed { (0, n) } else { (1, n - 1) };
        let mut n1;
        let mut len1;
        if !closed {
            let p1 = points[0];
            n1 = normals[0];
            len1 = lengths[0];
            base = self.vertex(p1.x - n1.0 * t0, p1.y - n1.1 * t0, uv0, col);
            self.vertex(p1.x + n1.0 * t1, p1.y + n1.1 * t1, uv1, col);
        } else {
            n1 = normals[n - 1];
            len1 = lengths[n - 1];
            // (Placed at the end, as the last point's.)
            base = self.vertex(0.0, 0.0, uv0, col);
            self.vertex(0.0, 0.0, uv1, col);
        }
        let first = base;
        while at < end {
            let n0 = n1;
            let len0 = len1;
            let p1 = points[at];
            n1 = normals[at];
            len1 = lengths[at];
            let cos = n0.0 * n1.0 + n0.1 * n1.1;
            let sin = n0.1 * n1.0 - n0.0 * n1.1;
            let scale = (1.0 / (1.0 + cos.max(MITER_ANGLE_LIMIT))).min(1000.0);
            let (mut mx, mut my) = ((n0.0 + n1.0) * scale, (n0.1 + n1.1) * scale);
            let dist2 = mx * mx + my * my;
            if !miter && dist2 > MITER_LIMIT * MITER_LIMIT {
                let reference = if sin < 0.0 { t1 } else { t0 };
                let limit = len0.max(len1).max(reference * reference);
                let reach = dist2 * reference * reference;
                if reach > limit {
                    let k = (limit / reach).sqrt();
                    mx *= k;
                    my *= k;
                }
                let (mut bx, mut by) = (n0.0 + n1.0, n0.1 + n1.1);
                let d2 = bx * bx + by * by;
                if d2 > 0.0 {
                    let inv = 1.0 / d2.sqrt();
                    bx *= inv;
                    by *= inv;
                }
                let side_offset = ((n0.0 * bx + n0.1 * by) - 1.0) / (n0.1 * bx - n0.0 * by);
                let (sx, sy) = (by * side_offset, -bx * side_offset);
                if sin < 0.0 {
                    self.vertex(p1.x - (bx + sx) * t0, p1.y - (by + sy) * t0, uv0, col);
                    self.vertex(p1.x, p1.y, uv2, col);
                    let next = self.vertex(p1.x - (bx - sx) * t0, p1.y - (by - sy) * t0, uv0, col);
                    self.vertex(p1.x + mx * t1, p1.y + my * t1, uv1, col);
                    self.tri(base, base + 2, base + 5);
                    self.tri(base, base + 5, base + 1);
                    self.tri(base + 3, base + 5, base + 2);
                    self.tri(base + 3, base + 2, base + 4);
                    self.tri(base + 3, base + 4, base + 5);
                    base = next;
                } else {
                    self.vertex(p1.x + (bx + sx) * t1, p1.y + (by + sy) * t1, uv1, col);
                    self.vertex(p1.x, p1.y, uv2, col);
                    let next = self.vertex(p1.x - mx * t0, p1.y - my * t0, uv0, col);
                    self.vertex(p1.x + (bx - sx) * t1, p1.y + (by - sy) * t1, uv1, col);
                    self.tri(base, base + 4, base + 2);
                    self.tri(base, base + 2, base + 1);
                    self.tri(base + 3, base + 2, base + 4);
                    self.tri(base + 3, base + 4, base + 5);
                    self.tri(base + 3, base + 5, base + 2);
                    base = next;
                }
            } else {
                let next = self.vertex(p1.x - mx * t0, p1.y - my * t0, uv0, col);
                self.vertex(p1.x + mx * t1, p1.y + my * t1, uv1, col);
                self.tri(base, base + 2, base + 3);
                self.tri(base, base + 3, base + 1);
                base = next;
            }
            at += 1;
        }
        if !closed {
            let p1 = points[n - 1];
            let n1 = normals[n - 1];
            self.vertex(p1.x - n1.0 * t0, p1.y - n1.1 * t0, uv0, col);
            self.vertex(p1.x + n1.0 * t1, p1.y + n1.1 * t1, uv1, col);
            self.tri(base, base + 2, base + 3);
            self.tri(base, base + 3, base + 1);
        } else {
            // The first pair is the last point's.
            let (a, b) = (self.mesh.vertices[base as usize], self.mesh.vertices[base as usize + 1]);
            self.mesh.vertices[first as usize] = a;
            self.mesh.vertices[first as usize + 1] = b;
        }
    }

    // ---- paths -------------------------------------------------------------------------------------------------

    /// ImGui's quick arc from table direction `a_min` to `a_max` (`_PathArcToFastEx`).
    fn arc_fast_ex(&mut self, c: Pos2, radius: f32, a_min: i32, a_max: i32, a_step: i32) {
        if !has_rounding(radius) {
            self.path.push(c);
            return;
        }
        let mut a_step = if a_step <= 0 { corner_step(auto_segments(radius)).0 } else { a_step.clamp(1, ARC_FAST / 4) };
        let range = (a_max - a_min).abs();
        let next_step = a_step;
        let mut extra = false;
        if a_step > 1 {
            let over = range % a_step;
            if over > 0 {
                extra = true;
                if range > 0 {
                    a_step -= (a_step - over) / 2;
                }
            }
        }
        let mut index = a_min.rem_euclid(ARC_FAST);
        let push = |path: &mut Vec<Pos2>, i: i32| {
            let (dx, dy) = arc_fast_dir(i);
            path.push(pos2(c.x + dx * radius, c.y + dy * radius));
        };
        if a_max >= a_min {
            let mut a = a_min;
            while a <= a_max {
                if index >= ARC_FAST {
                    index -= ARC_FAST;
                }
                push(&mut self.path, index);
                a += a_step;
                index += a_step;
                a_step = next_step;
            }
        } else {
            let mut a = a_min;
            while a >= a_max {
                if index < 0 {
                    index += ARC_FAST;
                }
                push(&mut self.path, index);
                a -= a_step;
                index -= a_step;
                a_step = next_step;
            }
        }
        if extra {
            push(&mut self.path, a_max.rem_euclid(ARC_FAST));
        }
    }

    /// ImGui's `PathArcToFast` (in twelfths of a turn).
    fn arc_fast(&mut self, c: Pos2, radius: f32, a_min_of_12: i32, a_max_of_12: i32) {
        if !has_rounding(radius) {
            self.path.push(c);
            return;
        }
        self.arc_fast_ex(c, radius, a_min_of_12 * ARC_FAST / 12, a_max_of_12 * ARC_FAST / 12, 0);
    }

    /// `n` segments from `a_min` to `a_max` (radians, clockwise on the screen), both ends included (`_PathArcToN`).
    pub(crate) fn arc_n(&mut self, c: Pos2, radius: f32, a_min: f32, a_max: f32, n: i32) {
        if !has_rounding(radius) {
            self.path.push(c);
            return;
        }
        for i in 0..=n {
            let a = a_min + (i as f32 / n as f32) * (a_max - a_min);
            self.path.push(pos2(c.x + a.cos() * radius, c.y + a.sin() * radius));
        }
    }

    /// A rectangle's outline with `corners` (none: all) rounded by `rounding` (`PathRect`).
    pub(crate) fn path_rect(&mut self, a: Pos2, b: Pos2, rounding: f32, corners: u8) {
        let corners = if corners == 0 { ALL } else { corners };
        if !has_rounding(rounding) {
            self.path.extend([a, pos2(b.x, a.y), b, pos2(a.x, b.y)]);
            return;
        }
        let r = held_rounding(rounding, b.x - a.x, b.y - a.y, corners);
        let at = |c: u8| if corners & c != 0 { r } else { 0.0 };
        let (tl, tr, br, bl) = (at(TL), at(TR), at(BR), at(BL));
        self.arc_fast(pos2(a.x + tl, a.y + tl), tl, 6, 9);
        self.arc_fast(pos2(b.x - tr, a.y + tr), tr, 9, 12);
        self.arc_fast(pos2(b.x - br, b.y - br), br, 0, 3);
        self.arc_fast(pos2(a.x + bl, b.y - bl), bl, 3, 6);
    }

    /// The path so far, taken (to cut it, as the panels' bars are cut).
    pub(crate) fn take_path(&mut self) -> Vec<Pos2> {
        std::mem::take(&mut self.path)
    }

    /// The path filled (convex, mitred) and cleared (`PathFillConvex`).
    pub(crate) fn fill_path(&mut self, col: Col) {
        let path = std::mem::take(&mut self.path);
        self.convex(&path, col, true);
        self.path = path;
        self.path.clear();
    }

    /// The path stroked and cleared (`PathStroke` with no flags: centred, open, sharp joins bevelled).
    pub(crate) fn stroke_path(&mut self, col: Col, thickness: f32) {
        let path = std::mem::take(&mut self.path);
        self.polyline(&path, col, thickness, false, false, Side::Center, f32::MAX);
        self.path = path;
        self.path.clear();
    }

    // ---- shapes ------------------------------------------------------------------------------------------------

    /// A filled rectangle from `a` to `b`, `corners` (none: all) rounded by `rounding` (`AddRectFilled`): on whole
    /// pixels, square ones as two triangles and rounded ones (up to 16 pixels) with the baked corners; else its
    /// outline filled with a smoothed edge.
    pub(crate) fn rect_filled(&mut self, a: Pos2, b: Pos2, col: Col, rounding: f32, corners: u8) {
        if col[3] == 0 {
            return;
        }
        let (mut w, mut h) = (b.x - a.x, b.y - a.y);
        let least = w.min(h);
        let mut col = col;
        if least < FRINGE {
            // Thinner than a pixel: a pixel at the alpha of its part of one.
            if least < FRINGE / 255.0 {
                return;
            }
            if w < FRINGE {
                col = times_alpha(col, w);
                w = FRINGE;
            }
            if h < FRINGE {
                col = times_alpha(col, h);
                h = FRINGE;
            }
            self.convex(&[a, pos2(a.x + w, a.y), pos2(a.x + w, a.y + h), pos2(a.x, a.y + h)], col, true);
            return;
        }
        let rounded = has_rounding(rounding);
        let corners = if corners == 0 { ALL } else { corners };
        let mut rounding = rounding;
        if [a.x, a.y, b.x, b.y, rounding].into_iter().all(whole) {
            if !rounded {
                self.prim_rect(a, b, col);
                return;
            }
            rounding = held_rounding(rounding, w, h, corners);
            let s = rounding as i32;
            if s <= 0 {
                self.prim_rect(a, b, col);
                return;
            }
            if s as usize <= CORNERS_MAX {
                let size = (s + 1) as f32;
                if size * 2.0 < least {
                    self.rect_filled_baked(a, b, col, size, corner_uv(s as usize), corners);
                    return;
                }
            }
        }
        if !rounded {
            self.convex(&[a, pos2(b.x, a.y), b, pos2(a.x, b.y)], col, true);
        } else {
            self.path_rect(a, b, rounding, corners);
            self.fill_path(col);
        }
    }

    /// A rounded rectangle in nine slices, its corners `r` pixels on the baked corner at `t` (`_AddRectFilledBaked`).
    fn rect_filled_baked(&mut self, a: Pos2, b: Pos2, col: Col, r: f32, t: [f32; 4], corners: u8) {
        let (tl, tr, br, bl) = (self.uv(t[0], t[1]), self.uv(t[2], t[1]), self.uv(t[2], t[3]), self.uv(t[0], t[3]));
        let at = |c: u8| if corners & c != 0 { r } else { 0.0 };
        let (r_tl, r_tr, r_br, r_bl) = (at(TL), at(TR), at(BR), at(BL));
        let idx = self.vertex(a.x, a.y, tl, col);
        self.vertex(a.x + r_tl, a.y, tr, col);
        self.vertex(b.x - r_tr, a.y, tr, col);
        self.vertex(b.x, a.y, tl, col);

        self.vertex(a.x, a.y + r_tl, bl, col);
        self.vertex(a.x + r_tl, a.y + r_tl, br, col);
        self.vertex(b.x - r_tr, a.y + r_tr, br, col);
        self.vertex(b.x, a.y + r_tr, bl, col);

        self.vertex(a.x, b.y - r_bl, bl, col);
        self.vertex(a.x + r_bl, b.y - r_bl, br, col);
        self.vertex(b.x - r_br, b.y - r_br, br, col);
        self.vertex(b.x, b.y - r_br, bl, col);

        self.vertex(a.x, b.y, tl, col);
        self.vertex(a.x + r_bl, b.y, tr, col);
        self.vertex(b.x - r_br, b.y, tr, col);
        self.vertex(b.x, b.y, tl, col);
        let mut i = idx;
        for _ in 0..3 {
            for _ in 0..3 {
                self.tri(i + 4, i, i + 1);
                self.tri(i + 4, i + 1, i + 5);
                i += 1;
            }
            i += 1;
        }
    }

    /// A rectangle's outline `thickness` wide inside its edge, `corners` (none: all) rounded by `rounding` (`AddRect`).
    pub(crate) fn rect_stroke(&mut self, a: Pos2, b: Pos2, col: Col, rounding: f32, thickness: f32, corners: u8) {
        if col[3] == 0 {
            return;
        }
        let (w, h) = (b.x - a.x, b.y - a.y);
        let half_min = w.min(h) * 0.5;
        if half_min <= thickness {
            self.rect_filled(a, b, col, rounding, corners);
            return;
        }
        let corners = if corners == 0 { ALL } else { corners };
        let r = if has_rounding(rounding) { held_rounding(rounding, w, h, corners) } else { rounding };
        if [a.x, a.y, b.x, b.y, r, thickness].into_iter().all(whole) {
            let t = thickness.trunc();
            if t <= 0.0 {
                return;
            }
            if r as i32 <= 0 {
                // On whole pixels, square: a frame of four quads.
                let uv = self.white();
                let i = self.vertex(a.x, a.y, uv, col);
                self.vertex(a.x + t, a.y + t, uv, col);
                self.vertex(b.x, a.y, uv, col);
                self.vertex(b.x - t, a.y + t, uv, col);
                self.vertex(b.x, b.y, uv, col);
                self.vertex(b.x - t, b.y - t, uv, col);
                self.vertex(a.x, b.y, uv, col);
                self.vertex(a.x + t, b.y - t, uv, col);
                for k in [0, 2, 4, 6] {
                    let next = (k + 2) % 8;
                    self.tri(i + k, i + next + 1, i + k + 1);
                    self.tri(i + k, i + next, i + next + 1);
                }
                return;
            }
            // (ImGui 1.93 draws these corners from baked stroke corners, not ported: stroked below instead.)
        }
        if !has_rounding(rounding) {
            self.polyline(&[a, pos2(b.x, a.y), b, pos2(a.x, b.y)], col, thickness, true, true, Side::Inside, half_min);
            return;
        }
        if thickness + 0.75 * FRINGE > r {
            self.rect_tiny_rounding(a, b, col, r, thickness, corners);
            return;
        }
        let at = |c: u8| if corners & c != 0 { r } else { 0.0 };
        let (tl, tr, br, bl) = (at(TL), at(TR), at(BR), at(BL));
        self.arc_fast(pos2(a.x + tl, a.y + tl), tl, 6, 9);
        self.arc_fast(pos2(b.x - tr, a.y + tr), tr, 9, 12);
        self.arc_fast(pos2(b.x - br, b.y - br), br, 0, 3);
        self.arc_fast(pos2(a.x + bl, b.y - bl), bl, 3, 6);
        let path = std::mem::take(&mut self.path);
        self.polyline(&path, col, thickness, true, true, Side::Inside, half_min);
        self.path = path;
        self.path.clear();
    }

    /// A rectangle's outline whose rounding is under its width, as a band of quads with its corners' arcs on the
    /// outer side (`_AddRectTinyRounding`).
    fn rect_tiny_rounding(&mut self, a: Pos2, b: Pos2, col: Col, rounding: f32, thickness: f32, corners: u8) {
        let (mut col, mut thickness) = (col, thickness);
        if thickness < 1.0 {
            if thickness < 1.0 / 255.0 {
                return;
            }
            col = times_alpha(col, thickness);
            thickness = FRINGE;
        }
        let (u_outer, u_inner, tv, fringe) = self.line_texture(thickness);
        let (_, count) = corner_step(auto_segments(rounding));
        let step = corner_step(auto_segments(rounding)).0;
        let points = count + 1;
        const OFFSET: [(f32, f32); 4] = [(1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0), (1.0, -1.0)];
        const CORNER: [u8; 4] = [TL, TR, BR, BL];
        let half = fringe * 0.5;
        let pos = [pos2(a.x - half, a.y - half), pos2(b.x + half, a.y - half), pos2(b.x + half, b.y + half), pos2(a.x - half, b.y + half)];
        let thickness = thickness + fringe;
        let rounding = rounding + half;
        let stem_offset = rounding.min(thickness);
        let ratio = stem_offset / thickness;
        let (outer_uv, inner_uv) = (self.uv(u_outer, tv), self.uv(u_inner, tv));
        let stem_uv = self.uv(u_outer + (u_inner - u_outer) * ratio, tv);
        let first = self.vertex(0.0, 0.0, inner_uv, col);
        self.vertex(0.0, 0.0, stem_uv, col);
        self.vertex(0.0, 0.0, outer_uv, col);
        let mut base = first;
        for corner in 0..4 {
            let (ox, oy) = (pos[corner].x, pos[corner].y);
            let (dx, dy) = OFFSET[corner];
            let arc = self.mesh.vertices.len() as u32;
            let rounded = corners & CORNER[corner] != 0;
            if rounded {
                let (cx, cy) = (ox + dx * rounding, oy + dy * rounding);
                let mut at = (ARC_FAST / 4) * corner as i32;
                for _ in 0..points {
                    let (vx, vy) = arc_fast_dir(at);
                    self.vertex(cx - vx * rounding, cy - vy * rounding, outer_uv, col);
                    at = (at + step) % ARC_FAST;
                }
            } else {
                self.vertex(ox, oy, outer_uv, col);
            }
            let stem = self.vertex(ox + dx * stem_offset, oy + dy * stem_offset, stem_uv, col);
            let inner = self.vertex(ox + dx * thickness, oy + dy * thickness, inner_uv, col);
            if rounded {
                for i in 0..points as u32 - 1 {
                    self.tri(stem, arc + i, arc + i + 1);
                }
            }
            self.tri(base, arc, stem);
            self.tri(base, stem, base + 1);
            self.tri(base + 1, stem, inner);
            self.tri(base + 1, inner, base + 2);
            base = stem - 1;
        }
        for k in 0..3 {
            self.mesh.vertices[(first + k) as usize] = self.mesh.vertices[(base + k) as usize];
        }
    }

    /// A filled circle of `n` segments, 0 for ImGui's own count (`AddCircleFilled`).
    pub(crate) fn circle_filled(&mut self, c: Pos2, radius: f32, col: Col, n: i32) {
        if col[3] == 0 {
            return;
        }
        let least = FRINGE * std::f32::consts::SQRT_2 * 0.5;
        let (mut radius, mut col) = (radius, col);
        if radius < least {
            if radius < least / 255.0 {
                return;
            }
            col = times_alpha(col, radius / least);
            radius = least;
        }
        if n <= 0 && radius <= arc_fast_cutoff() {
            self.arc_fast_ex(c, radius, 0, ARC_FAST, 0);
            self.path.pop();
        } else {
            let n = if n <= 0 { auto_segments(radius) } else { n }.clamp(3, 512);
            let a_max = (std::f32::consts::PI * 2.0) * (n as f32 - 1.0) / n as f32;
            self.arc_n(c, radius, 0.0, a_max, n - 1);
        }
        self.fill_path(col);
    }

    /// A circle's outline `thickness` wide inside `radius`, `n` segments (`AddCircle`).
    pub(crate) fn circle(&mut self, c: Pos2, radius: f32, col: Col, n: i32, thickness: f32) {
        if col[3] == 0 {
            return;
        }
        let radius = radius.max(0.01);
        if radius <= thickness {
            self.circle_filled(c, radius, col, n);
            return;
        }
        if n <= 0 && radius <= arc_fast_cutoff() {
            let step = ARC_FAST / auto_segments(radius);
            self.arc_fast_ex(c, radius, 0, ARC_FAST, step);
            self.path.pop();
        } else {
            let n = if n <= 0 { auto_segments(radius) } else { n }.clamp(3, 512);
            let a_max = (std::f32::consts::PI * 2.0) * (n as f32 - 1.0) / n as f32;
            self.arc_n(c, radius, 0.0, a_max, n - 1);
        }
        let path = std::mem::take(&mut self.path);
        if path.len() >= 3 {
            // How far its edge lies from its middle: the stroke reaches no further in (`ApproxApothem`).
            let u = 1.0 / path.len() as f32;
            let apothem = ((4.058_712 * u * u) - 4.934_802) * u * u + 1.0;
            self.polyline(&path, col, thickness, true, true, Side::Inside, radius * apothem);
        }
        self.path = path;
        self.path.clear();
    }

    /// A line from `a` to `b`, centred, butt ends (`AddLine`).
    #[allow(dead_code)]
    pub(crate) fn line(&mut self, a: Pos2, b: Pos2, col: Col, thickness: f32) {
        self.polyline(&[a, b], col, thickness, false, true, Side::Center, f32::MAX);
    }
}

/// The text `t` in `face` at capitals `cap` pixels high, its capitals' top at `y` and its pen at `x` (the old
/// `text`: the pen on a whole pixel, the baseline the capitals' height under the top, both whole), drawn into `ink`
/// when given; its width.
#[allow(clippy::too_many_arguments)]
pub(crate) fn text(ink: Option<&mut Ink>, g: &mut Glyphs, face: Face, cap: f32, x: f32, y: f32, col: Col, t: &str) -> f32 {
    let size = g.size_for(face, cap);
    let laid = g.lay(face, size, t);
    if let Some(ink) = ink {
        let base = im_round(y) + im_round(size * g.cap(face));
        let mut pen = im_round(x);
        for l in &laid {
            if let Some(gl) = l.glyph {
                ink.glyph(pen + gl.left as f32, base + gl.top as f32, gl.w as f32, gl.h as f32, gl.at, col);
            }
            pen += l.advance;
        }
    }
    laid.iter().map(|l| l.advance).sum()
}

/// `t`'s width in `face` at capitals `cap` pixels high (the old `measure`).
pub(crate) fn measure(g: &mut Glyphs, face: Face, cap: f32, t: &str) -> f32 {
    let size = g.size_for(face, cap);
    g.measure(face, size, t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imgui_counts_rounding_and_tables() {
        assert_eq!(im_round(2.5), 3.0);
        assert_eq!(im_round(-2.7), -2.0);
        // r 7 at an error of 0.3: 12 segments a circle, a step of 4 of the 48 directions.
        assert_eq!(auto_segments(7.0), 12);
        assert_eq!(corner_step(12), (4, 3));
        assert!((arc_fast_cutoff() - 140.2).abs() < 0.5);
        let side = 1024;
        let mut cov = vec![0u8; side * side];
        bake(&mut cov, side);
        // A line 6 wide: 14 empty texels, 6 full; the finest rows ramp up to their middle.
        let row = |y: usize| &cov[y * side..y * side + LINES_W];
        assert_eq!(row(LINES_AT[1] + 6)[13..21], [0, 255, 255, 255, 255, 255, 255, 0]);
        assert_eq!(row(LINES_AT[1] + LINES_WIDTH_MAX + 1)[..9], [0, 63, 127, 191, 255, 191, 127, 63, 0]);
        // A filled corner: empty at its outer corner, full inside, its last texel in the tables' rows.
        let [x, y, x1, y1] = corner_uv(16);
        assert_eq!(cov[(y as usize - 1) * side + x as usize - 1], 0);
        assert_eq!(cov[(y1 as usize) * side + x1 as usize], 255);
        assert!((y1 as usize) < BAKED_ROWS);
    }
}
