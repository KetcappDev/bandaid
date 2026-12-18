// The canvas the oplite panels are drawn on, and the number formatting they share.
//! Small drawing helpers for panels drawn on the processor: a canvas of RGB
//! pixels and shapes laid on it in design units (one unit is `scale`
//! pixels, need not be whole): filled and rounded rectangles, ring gauges,
//! bars, segmented bars, a polyline graph and smooth text in a Windows font
//! ([`super::smooth`]).
//! Edges that do not fall on a pixel are blended by how much of the pixel
//! they cover. Also the number formatting the panels share ([`fmt`]).
//!
//! A canvas made with [`Canvas::measure`] has no pixels: every shape is
//! clipped away, so a layout can be run once to learn its height and once
//! more to draw.

pub(crate) use super::smooth::Face;
use super::smooth::font;

pub(crate) type Rgb = [u8; 3];

/// Text at size 1: units to the em, and the baseline below the top a text
/// is placed at (the pixel font's own, so layouts keep their rows).
pub(crate) const EM: f32 = 19.0;
pub(crate) const BASELINE: f32 = 14.0;

/// `a` moved toward `b` by `t` (0 `a`, 1 `b`).
pub(crate) fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    std::array::from_fn(|i| (f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * t).round() as u8)
}

pub(crate) struct Canvas {
    pub(crate) width: u32,
    pub(crate) height: u32,
    /// Pixels for one unit.
    pub(crate) scale: f32,
    pub(crate) pixels: Vec<Rgb>,
}

impl Canvas {
    /// A canvas `w` x `h` units at `scale`, filled with `ground`.
    pub(crate) fn new(w: f32, h: f32, scale: f32, ground: Rgb) -> Canvas {
        let (width, height) = (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1));
        Canvas { width, height, scale, pixels: vec![ground; (width * height) as usize] }
    }

    /// A canvas with no pixels, for measuring a layout.
    pub(crate) fn measure() -> Canvas {
        Canvas { width: 0, height: 0, scale: 1.0, pixels: Vec::new() }
    }

    fn px(&self, v: f32) -> f32 {
        v * self.scale
    }

    /// Lays `colour` over the pixel at `(x, y)` by `cover` (0 to 1).
    fn blend(&mut self, x: i32, y: i32, colour: Rgb, cover: f32) {
        if x < 0 || y < 0 || x as u32 >= self.width || y as u32 >= self.height || cover <= 0.0 {
            return;
        }
        let at = (y as u32 * self.width + x as u32) as usize;
        self.pixels[at] = if cover >= 1.0 { colour } else { mix(self.pixels[at], colour, cover) };
    }

    /// The pixel rows and columns a shape from `(x0, y0)` to `(x1, y1)`
    /// (pixels) touches, clipped to the canvas.
    fn span(&self, x0: f32, y0: f32, x1: f32, y1: f32) -> (i32, i32, i32, i32) {
        let clip = |v: f32, most: u32| (v.max(0.0) as i32).min(most as i32);
        (clip(x0.floor(), self.width), clip(y0.floor(), self.height), clip(x1.ceil(), self.width), clip(y1.ceil(), self.height))
    }

    /// A filled rectangle; its edges cover the pixels they cross in part.
    pub(crate) fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, colour: Rgb) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let (x0, y0, x1, y1) = (self.px(x), self.px(y), self.px(x + w), self.px(y + h));
        let (cx0, cy0, cx1, cy1) = self.span(x0, y0, x1, y1);
        for py in cy0..cy1 {
            let ky = (y1.min(py as f32 + 1.0) - y0.max(py as f32)).clamp(0.0, 1.0);
            for px in cx0..cx1 {
                let kx = (x1.min(px as f32 + 1.0) - x0.max(px as f32)).clamp(0.0, 1.0);
                self.blend(px, py, colour, kx * ky);
            }
        }
    }

    /// A rectangle with corners of radius `r` (units), its edge smoothed.
    pub(crate) fn round_rect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, colour: Rgb) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let (x0, y0, x1, y1) = (self.px(x), self.px(y), self.px(x + w), self.px(y + h));
        let r = self.px(r).min((x1 - x0) / 2.0).min((y1 - y0) / 2.0).max(0.0);
        let (cx, cy, hx, hy) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0, (x1 - x0) / 2.0, (y1 - y0) / 2.0);
        let (sx0, sy0, sx1, sy1) = self.span(x0, y0, x1, y1);
        for py in sy0..sy1 {
            for px in sx0..sx1 {
                let qx = (px as f32 + 0.5 - cx).abs() - (hx - r);
                let qy = (py as f32 + 0.5 - cy).abs() - (hy - r);
                let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r;
                self.blend(px, py, colour, (0.5 - outside).clamp(0.0, 1.0));
            }
        }
    }

    /// A ring gauge around `(cx, cy)`, `r` its outer radius and `thick` its
    /// width (units): `part` of it (0 to 1) in `fill`, clockwise from the
    /// top, the rest in `track`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn ring(&mut self, cx: f32, cy: f32, r: f32, thick: f32, part: f32, fill: Rgb, track: Rgb) {
        let (cx, cy, outer) = (self.px(cx), self.px(cy), self.px(r));
        let inner = (outer - self.px(thick)).max(0.0);
        let part = part.clamp(0.0, 1.0);
        let (x0, y0, x1, y1) = self.span(cx - outer, cy - outer, cx + outer, cy + outer);
        for py in y0..y1 {
            for px in x0..x1 {
                let (dx, dy) = (px as f32 + 0.5 - cx, py as f32 + 0.5 - cy);
                let d = (dx * dx + dy * dy).sqrt();
                let cover = (outer - d + 0.5).clamp(0.0, 1.0) * (d - inner + 0.5).clamp(0.0, 1.0);
                if cover <= 0.0 {
                    continue;
                }
                // Clockwise from the top, 0 to 1.
                let turn = (dx.atan2(-dy) / std::f32::consts::TAU).rem_euclid(1.0);
                self.blend(px, py, if turn < part { fill } else { track }, cover);
            }
        }
    }

    /// A bar with round ends: a `track` the whole width and `part` of it
    /// (0 to 1) from the left in `fill`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn bar(&mut self, x: f32, y: f32, w: f32, h: f32, part: f32, fill: Rgb, track: Rgb) {
        self.segments(x, y, w, h, &[(part, fill)], track);
    }

    /// A bar with round ends: a `track` the whole width and `parts` laid on
    /// it from the left, each its share of the width (0 to 1) and colour.
    pub(crate) fn segments(&mut self, x: f32, y: f32, w: f32, h: f32, parts: &[(f32, Rgb)], track: Rgb) {
        self.round_rect(x, y, w, h, h / 2.0, track);
        // The parts within the track's shape: each part a rectangle, the
        // ends' rounding kept by clipping to the track's rounded outline.
        let mut at = 0.0f32;
        let (x0, y0, x1, y1) = (self.px(x), self.px(y), self.px(x + w), self.px(y + h));
        let r = (y1 - y0) / 2.0;
        let (cy, hx, cx) = ((y0 + y1) / 2.0, (x1 - x0) / 2.0, (x0 + x1) / 2.0);
        for &(share, colour) in parts {
            let share = share.max(0.0);
            let (from, to) = (x0 + (x1 - x0) * at.min(1.0), x0 + (x1 - x0) * (at + share).min(1.0));
            at += share;
            if to <= from {
                continue;
            }
            let (sx0, sy0, sx1, sy1) = self.span(from, y0, to, y1);
            for py in sy0..sy1 {
                let ky = (y1.min(py as f32 + 1.0) - y0.max(py as f32)).clamp(0.0, 1.0);
                for px in sx0..sx1 {
                    let kx = (to.min(px as f32 + 1.0) - from.max(px as f32)).clamp(0.0, 1.0);
                    let qx = (px as f32 + 0.5 - cx).abs() - (hx - r);
                    let qy = (py as f32 + 0.5 - cy).abs();
                    let outside = (qx.max(0.0).powi(2) + qy.powi(2)).sqrt() - r;
                    let edge = if qx > 0.0 { (0.5 - outside).clamp(0.0, 1.0) } else { 1.0 };
                    self.blend(px, py, colour, kx * ky * edge);
                }
            }
        }
    }

    /// A graph of `values` (oldest first) across `w` x `h` units, `top` the
    /// value at its top: the area under the line in `area`, the line in
    /// `line`, and the pixels' columns that hold a value `spike` says yes
    /// to in `spiked`. Each pixel column shows the largest value that falls
    /// in it, so a single long frame is never lost between columns.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn graph(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        values: &[f32],
        top: f32,
        line: Rgb,
        area: (Rgb, f32),
        spike: impl Fn(f32) -> bool,
        spiked: Rgb,
    ) {
        if values.is_empty() || top <= 0.0 {
            return;
        }
        let (x0, y0, x1, y1) = (self.px(x), self.px(y), self.px(x + w), self.px(y + h));
        let columns = (x1 - x0).round().max(1.0) as usize;
        let n = values.len();
        let height = y1 - y0;
        let at = |v: f32| y1 - (v / top).clamp(0.0, 1.0) * height;
        let mut before: Option<f32> = None;
        let thick = (self.scale * 1.5).max(1.0);
        for c in 0..columns {
            // The values this column covers.
            let (i0, i1) = if n <= 1 {
                (0, 0)
            } else {
                let i0 = (c as f32 * (n - 1) as f32 / columns as f32).round() as usize;
                let i1 = (((c + 1) as f32 * (n - 1) as f32 / columns as f32).round() as usize).max(i0);
                (i0.min(n - 1), i1.min(n - 1))
            };
            let v = values[i0..=i1].iter().copied().fold(f32::MIN, f32::max);
            let colour = if values[i0..=i1].iter().any(|&v| spike(v)) { spiked } else { line };
            let py = at(v);
            let px = (x0 + c as f32) as i32;
            for row in (py.ceil() as i32)..(y1.ceil() as i32) {
                self.blend(px, row, area.0, area.1);
            }
            let (a, b) = match before {
                Some(p) => (p.min(py), p.max(py)),
                None => (py, py),
            };
            let (from, to) = (a - thick / 2.0, b + thick / 2.0);
            for row in (from.floor() as i32)..(to.ceil() as i32) {
                let k = (to.min(row as f32 + 1.0) - from.max(row as f32)).clamp(0.0, 1.0);
                self.blend(px, row, colour, k);
            }
            before = Some(py);
        }
    }

    /// The pixels to the em for text at `size`.
    fn em(&self, size: f32) -> u32 {
        (EM * size * self.scale).round().max(4.0) as u32
    }

    /// `text`'s width at `size` in `face`, in units (at this canvas's scale:
    /// the font's own advances and kerning at its pixel size).
    pub(crate) fn width(&self, face: Face, size: f32, text: &str) -> f32 {
        font(face, self.em(size)).width(text) as f32 / self.scale
    }

    /// `text` in `face` at `size`, its top at `y` and its pen starting at
    /// `x` (units), in `colour`. Returns its width.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write(&mut self, face: Face, x: f32, y: f32, size: f32, text: &str, colour: Rgb) -> f32 {
        let f = font(face, self.em(size));
        if self.width > 0 {
            let (px, baseline) = (self.px(x).round() as i32, self.px(y + BASELINE * size).round() as i32);
            f.draw(text, px, baseline, |x, y, cover| self.blend(x, y, colour, f32::from(cover) / 255.0));
        }
        f.width(text) as f32 / self.scale
    }

    /// `text` in the text face; returns its width.
    pub(crate) fn text(&mut self, x: f32, y: f32, size: f32, text: &str, colour: Rgb) -> f32 {
        self.write(Face::Text, x, y, size, text, colour)
    }

    /// `text` in the text face ending at `right`; returns where it starts.
    pub(crate) fn text_right(&mut self, right: f32, y: f32, size: f32, text: &str, colour: Rgb) -> f32 {
        self.write_right(Face::Text, right, y, size, text, colour)
    }

    /// `text` in `face` ending at `right`; returns where it starts.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn write_right(&mut self, face: Face, right: f32, y: f32, size: f32, text: &str, colour: Rgb) -> f32 {
        let left = right - self.width(face, size, text);
        self.write(face, left, y, size, text, colour);
        left
    }

    /// `text` cut to `width` units in `face` at `size`, its end then "..".
    pub(crate) fn fit(&self, face: Face, size: f32, text: &str, width: f32) -> String {
        if self.width(face, size, text) <= width {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        for keep in (0..chars.len()).rev() {
            let cut: String = chars[..keep].iter().chain(['.', '.'].iter()).collect();
            if self.width(face, size, &cut) <= width {
                return cut;
            }
        }
        String::new()
    }

    /// The canvas as a panel's picture.
    pub(crate) fn picture(self) -> super::Painted {
        super::Painted { width: self.width, height: self.height, pixels: self.pixels }
    }
}

/// Number formatting the panels share.
pub(crate) mod fmt {
    /// A time in ms: a decimal under 100, none from there.
    pub(crate) fn ms(v: f32) -> String {
        if !v.is_finite() {
            "-".into()
        } else if v < 99.95 {
            format!("{v:.1}")
        } else {
            format!("{v:.0}")
        }
    }

    /// `n` with a comma between each three digits.
    pub(crate) fn thousands(n: u64) -> String {
        let digits = n.to_string();
        let mut out = String::with_capacity(digits.len() + digits.len() / 3);
        for (i, c) in digits.chars().enumerate() {
            if i > 0 && (digits.len() - i) % 3 == 0 {
                out.push(',');
            }
            out.push(c);
        }
        out
    }

    /// Bytes as GB with a decimal from 1 GB on, else as MB.
    pub(crate) fn size(bytes: u64) -> String {
        if bytes >= 1 << 30 {
            format!("{:.1} GB", gb(bytes))
        } else {
            format!("{} MB", bytes >> 20)
        }
    }

    pub(crate) fn gb(bytes: u64) -> f64 {
        bytes as f64 / f64::from(1u32 << 30)
    }

    /// The card's fan: "stopped" at 0 % (the card's zero-RPM mode, cool and
    /// lightly loaded), else its share, with its turns a minute if known.
    pub(crate) fn fan(percent: u32, rpm: Option<u32>) -> String {
        match (percent, rpm) {
            (0, _) | (_, Some(0)) => "stopped (0 %)".into(),
            (p, Some(rpm)) => format!("{p} % \u{B7} {} rpm", thousands(u64::from(rpm))),
            (p, None) => format!("{p} %"),
        }
    }

    /// Seconds as `hh:mm:ss`.
    pub(crate) fn clock(seconds: u64) -> String {
        format!("{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
    }

    /// The processors of `mask` by number, runs of three or more as
    /// `first-last`: "0-7, 10, 12".
    pub(crate) fn processors(mask: u64) -> String {
        let mut out: Vec<String> = Vec::new();
        let mut i = 0u32;
        while i < 64 {
            if mask >> i & 1 == 0 {
                i += 1;
                continue;
            }
            let start = i;
            while i < 64 && mask >> i & 1 != 0 {
                i += 1;
            }
            match i - start {
                1 => out.push(start.to_string()),
                2 => out.extend([start.to_string(), (start + 1).to_string()]),
                _ => out.push(format!("{start}-{}", i - 1)),
            }
        }
        out.join(", ")
    }

    /// The quality mode an upscaler's render scale (render side over output
    /// side) is named by, as the settings menu names its choices; a scale
    /// that is none of them as its percent.
    pub(crate) fn upscale_mode(scale: f32) -> String {
        const MODES: [(f32, &str); 5] =
            [(1.0, "AA"), (2.0 / 3.0, "Quality"), (0.58, "Balanced"), (0.5, "Performance"), (1.0 / 3.0, "Ultra Performance")];
        MODES
            .iter()
            .find(|(s, _)| (s - scale).abs() < 0.01)
            .map_or_else(|| format!("{:.0}%", scale * 100.0), |(_, name)| (*name).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::fmt::*;
    use super::*;

    const G: Rgb = [0, 0, 0];
    const W: Rgb = [255, 255, 255];
    const R: Rgb = [255, 0, 0];

    fn at(c: &Canvas, x: u32, y: u32) -> Rgb {
        c.pixels[(y * c.width + x) as usize]
    }

    #[test]
    fn a_rectangle_on_whole_pixels_fills_exactly_them() {
        let mut c = Canvas::new(10.0, 10.0, 2.0, G);
        c.rect(1.0, 1.0, 2.0, 3.0, W);
        assert_eq!((c.width, c.height), (20, 20));
        assert_eq!(at(&c, 2, 2), W);
        assert_eq!(at(&c, 5, 7), W);
        assert_eq!(at(&c, 6, 2), G);
        assert_eq!(at(&c, 1, 2), G);
        assert_eq!(at(&c, 2, 8), G);
    }

    #[test]
    fn a_rounded_rectangle_leaves_its_corners() {
        let mut c = Canvas::new(20.0, 20.0, 1.0, G);
        c.round_rect(0.0, 0.0, 20.0, 20.0, 6.0, W);
        assert_eq!(at(&c, 0, 0), G);
        assert_eq!(at(&c, 19, 19), G);
        assert_eq!(at(&c, 10, 0), W);
        assert_eq!(at(&c, 10, 10), W);
    }

    #[test]
    fn segments_lie_one_after_another() {
        let mut c = Canvas::new(100.0, 10.0, 1.0, G);
        c.segments(0.0, 0.0, 100.0, 10.0, &[(0.3, R), (0.3, W)], [0, 0, 255]);
        assert_eq!(at(&c, 20, 5), R);
        assert_eq!(at(&c, 45, 5), W);
        assert_eq!(at(&c, 80, 5), [0, 0, 255]);
        assert_eq!(at(&c, 0, 0), G);
    }

    #[test]
    fn numbers_are_formatted() {
        assert_eq!(ms(19.27), "19.3");
        assert_eq!(ms(137.3), "137");
        assert_eq!(ms(f32::NAN), "-");
        assert_eq!(thousands(1_234_567), "1,234,567");
        assert_eq!(size(708 << 20), "708 MB");
        assert_eq!(size(3 << 29), "1.5 GB");
        assert_eq!(clock(3 * 3600 + 61), "03:01:01");
        assert_eq!(processors(0b1111_0101), "0, 2, 4-7");
        assert_eq!(upscale_mode(0.6667), "Quality");
        assert_eq!(upscale_mode(0.75), "75%");
    }
}
