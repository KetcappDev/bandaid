//! The strips at the screen's top or bottom edge. F9's compact step (`look::STRIP_RATE`) is a pill, fully rounded,
//! a little in from the corner: the rate on the screen, the processor (bars, its share, its longer stage in ms, and a
//! chip under a power or heat limit) and the card's busy share ([`compact`]). The pipelines' progress is the old ImGui drawing's (0.0.1's `menu.cpp`), ported line for line:
//! the pipelines' progress (`look::STRIP_PIPELINES`: the words with a spinner after them, the count, the part done in
//! percent, and along its edge a thin line of the part done). A strip is glued to an edge, its outer corners square
//! and its inner ones rounded, on the panels' plate; inside, item after item, each its text and after it a small icon
//! on a faint glow, a short upright line between items. Its one icon is a shape: a spinner. Dragged by the caller's mouse while the menu is open, a strip slides to its new place like a window.

use egui::{Pos2, Rect, pos2};

use super::ink::{self, BOTTOM, Col, Ink, TOP, im_round};
use super::perf::{Plate, frame_size, mod_plate};
use super::{Draw, StripMotion};
use crate::dwrite::{Face, Glyphs};
use crate::look::{self, PerfView, Place, STRIP_PIPELINES, STRIP_RATE, Top};

const THEME: Col = [252, 138, 179, 255];
const VALUE_INK: Col = [255, 255, 255, 240];
const HELD_INK: Col = [255, 120, 110, 255];
const SEPARATOR: Col = [255, 255, 255, 46];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Icon {
    None,
    Spin,
}

struct Item {
    value: String,
    icon: Icon,
    ink: Col,
}

impl Item {
    fn new(value: String, icon: Icon, ink: Col) -> Item {
        Item { value, icon, ink }
    }
}

/// Sizes at scale k: the strip's height, its corners' rounding, the text's capitals, the icon's box, the item's
/// padding, the gap between a text and its icon, after the icon, between an item and a line.
struct Metrics {
    h: f32,
    r: f32,
    cap: f32,
    icon: f32,
    pad: f32,
    inner: f32,
    after: f32,
    space: f32,
}

impl Metrics {
    fn new(k: f32) -> Metrics {
        Metrics {
            h: im_round(26.0 * k),
            r: im_round(7.0 * k),
            cap: im_round(9.5 * k),
            icon: im_round(13.0 * k),
            pad: im_round(8.0 * k),
            inner: im_round(8.0 * k),
            after: im_round(4.0 * k),
            space: im_round(6.0 * k),
        }
    }
}

fn item_width(g: &mut Glyphs, it: &Item, m: &Metrics) -> f32 {
    let mut w = m.pad * 2.0;
    w += ink::measure(g, Face::Bold, m.cap, &it.value);
    if it.icon != Icon::None {
        w += m.inner + m.icon + m.after;
    }
    im_round(w)
}

fn width(g: &mut Glyphs, items: &[Item], m: &Metrics) -> f32 {
    let mut w = 0.0;
    for (i, it) in items.iter().enumerate() {
        w += item_width(g, it, m) + if i + 1 < items.len() { 2.0 * m.space + 1.0 } else { 0.0 };
    }
    w
}

/// An icon of `size` around `c`, at scale `k`; `now` the spinner's time.
fn icon(ink: &mut Ink, kind: Icon, c: Pos2, size: f32, k: f32, now: f64) {
    if kind == Icon::None {
        return;
    }
    // The glow behind its icons: faint, within the icon's own box.
    ink.circle_filled(c, size * 0.62, [255, 255, 255, 8], 24);
    ink.circle_filled(c, size * 0.45, [255, 255, 255, 8], 24);
    let t = (1.5 * k).max(1.0);
    let pi = std::f32::consts::PI;
    // Three quarters of a ring that turns, a turn every 1.2 s, on a faint whole ring.
    let rr = size * 0.5 - t * 0.5;
    let a0 = ((now / 1.2).rem_euclid(1.0) as f32) * 2.0 * pi;
    ink.circle(c, rr, [255, 255, 255, 34], 24, t);
    ink.arc_n(c, rr, a0, a0 + 1.5 * pi, 24);
    ink.stroke_path(THEME, t);
}

/// The band the progress line takes at the strip's top, pixels.
fn band_of(k: f32, progress: bool) -> f32 {
    if progress { im_round(3.0 * k).max(1.0) } else { 0.0 }
}

/// `v` moved toward `target` at `rate` a second (exponential), snapping when close (the old `follow`); marks the
/// frame moving while it is not there.
fn follow(d: &mut Draw, v: &mut f32, target: f32, rate: f32) {
    *v += (target - *v) * (1.0 - (-rate * d.dt).exp());
    if (target - *v).abs() < 0.05 {
        *v = target;
    }
    if *v != target {
        d.moving = true;
    }
}

/// Where strip `which` (w x h pixels) is drawn this frame, and whether at the bottom edge: its kept place (dragged)
/// or its default (`default_x`, the edge `default_bottom`), `gap` pixels from that edge; it slides there like a window
/// (its x at once while it is dragged). Its box is kept for the caller's mouse.
#[allow(clippy::too_many_arguments)]
fn placed(d: &mut Draw, motion: &mut StripMotion, which: usize, w: f32, h: f32, default_x: f32, default_bottom: bool, gap: f32) -> (Pos2, bool) {
    let (width, height) = frame_size(d);
    let (kept, dragging) = {
        let s = look::strips();
        (s.kept[which], s.dragging)
    };
    let (mut tx, bottom) = kept.map_or((default_x, default_bottom), |(x, b)| (x * width, b));
    tx = tx.clamp(0.0, (width - w).max(0.0));
    let ty = if bottom { (height - h - gap).max(0.0) } else { gap.min((height - h).max(0.0)) };
    let at = *motion.at[which].get_or_insert(pos2(tx, ty));
    let (mut x, mut y) = (at.x, at.y);
    if dragging == Some(which) {
        x = tx;
    } else {
        follow(d, &mut x, tx, 14.0);
    }
    follow(d, &mut y, ty, 14.0);
    motion.at[which] = Some(pos2(x, y));
    let at = pos2(im_round(x), im_round(y));
    let k = 1.0 / d.ppp;
    d.strips[which] = Some(Rect::from_min_size(pos2(at.x * k, at.y * k), egui::vec2(w * k, h * k)));
    (at, bottom)
}

/// The strip with its left at x0 on the top edge (or the bottom one); `part` >= 0 makes it taller by a band at its
/// top (the items keep their padding below it) holding a thin line of the part done. Its width.
#[allow(clippy::too_many_arguments)]
fn draw(ink: &mut Ink, g: &mut Glyphs, plate: Plate, x0: f32, y0: f32, bottom: bool, items: &[Item], k: f32, part: f32, now: f64) -> f32 {
    let m = Metrics::new(k);
    let w = width(g, items, &m);
    let band = band_of(k, part >= 0.0);
    let y1 = y0 + m.h + band;
    let corners = if bottom { TOP } else { BOTTOM };
    // The plate, with its shadow.
    mod_plate(ink, plate, pos2(x0, y0), pos2(x0 + w, y1), m.r, corners, k, 1.0);
    let mid = im_round(y0 + if bottom { 0.0 } else { band } + m.h * 0.5);
    let mut x = x0;
    for (i, it) in items.iter().enumerate() {
        let mut tx = x + m.pad;
        let ty = im_round(mid - m.cap * 0.5);
        ink::text(Some(&mut *ink), g, Face::Bold, m.cap, tx, ty, it.ink, &it.value);
        tx += ink::measure(g, Face::Bold, m.cap, &it.value);
        if it.icon != Icon::None {
            icon(ink, it.icon, pos2(im_round(tx + m.inner + m.icon * 0.5), mid), m.icon, k, now);
        }
        x += item_width(g, it, &m);
        if i + 1 < items.len() {
            // The separator: upright, about the text's height, in the middle.
            let lh = im_round(m.cap * 1.05);
            ink.rect_filled(pos2(x + m.space, mid - lh * 0.5), pos2(x + m.space + 1.0, mid + lh * 0.5), SEPARATOR, 0.0, 0);
            x += 2.0 * m.space + 1.0;
        }
    }
    if part >= 0.0 {
        // The band is the bar, on the screen's edge, the strip's whole width, inside the rim.
        let lh = band;
        let ly = if bottom { y1 - 1.0 - lh } else { y0 + 1.0 };
        let (lx0, lx1) = (x0 + 1.0, x0 + w - 1.0);
        ink.rect_filled(pos2(lx0, ly), pos2(lx1, ly + lh), [255, 255, 255, 26], 0.0, 0);
        let p = if part.is_finite() { part } else { 0.0 }.clamp(0.0, 1.0);
        if p > 0.0 {
            ink.rect_filled(pos2(lx0, ly), pos2(lx0 + (lx1 - lx0) * p, ly + lh), THEME, 0.0, 0);
        }
    }
    w
}

const AMBER: Col = [255, 186, 84, 255];
/// The processor's limit shows from this many percent, and stays until it is under the second.
const LIMIT_FROM: f32 = 3.0;
const LIMIT_UNTIL: f32 = 1.5;
/// The pill's numbers: the rate, the frames made, the processor's share, its stage's ms, the card's share.
pub(crate) const PILL_NUMBERS: usize = 5;
/// A number keeps the room of its most digits this long (seconds) after it needs fewer: a rate about 100 does not
/// make the pill wider and narrower by turns.
const ROOM_HOLD: f64 = 10.0;

fn alpha(c: Col, a: f32) -> Col {
    [c[0], c[1], c[2], (f32::from(c[3]) * a.clamp(0.0, 1.0)).round() as u8]
}

fn blend(a: Col, b: Col, t: f32) -> Col {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    [f(a[0], b[0]), f(a[1], b[1]), f(a[2], b[2]), f(a[3], b[3])]
}

fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// The pill's figures as written, and its eased parts.
struct Pill {
    /// The rate on the screen, large; the frames made after it where frame generation shows more (`made_open`: that
    /// part's opening, 0 shut to 1 open; its text stays while it shuts).
    rate: String,
    made: String,
    made_open: f32,
    share: String,
    stage: String,
    limit: String,
    card: String,
    /// The digits each number has room for ([`PILL_NUMBERS`], in that order).
    room: [usize; PILL_NUMBERS],
    /// The bars' percent, the chip's opening and the held stage's red, eased.
    bars: f32,
    chip: f32,
    heat: f32,
}

/// The pill's sizes at scale k: its height, and the capitals of the rate, of the labels and values, of the units and
/// of the chip's.
struct PillMetrics {
    h: f32,
    rate: f32,
    cap: f32,
    unit: f32,
    chip: f32,
}

impl PillMetrics {
    fn new(k: f32) -> PillMetrics {
        PillMetrics {
            h: im_round(30.0 * k),
            rate: im_round(10.2 * k),
            cap: im_round(7.7 * k).max(5.0),
            unit: im_round(6.8 * k).max(5.0),
            chip: im_round(7.0 * k).max(5.0),
        }
    }
}

/// The widest digit's width in `face` at capitals `cap` pixels high: a digit's cell.
fn digit_cell(g: &mut Glyphs, face: Face, cap: f32) -> f32 {
    ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"].iter().map(|d| ink::measure(g, face, cap, d)).fold(0.0, f32::max).ceil()
}

/// The number `t` with its middle at `mid`, each digit in a cell of one width ([`digit_cell`]) and the number at the
/// right of `room` cells (of its own digits, if they are more): its width does not change with its digits, as the
/// faces' own digits' would (a 1 is narrower than an 8). Drawn into `ink` when given; its width.
#[allow(clippy::too_many_arguments)]
fn figure(ink: &mut Option<&mut Ink>, g: &mut Glyphs, face: Face, cap: f32, x: f32, mid: f32, col: Col, t: &str, room: usize) -> f32 {
    let cell = digit_cell(g, face, cap);
    let digits = t.chars().count();
    let room = room.max(digits);
    let mut pen = im_round(x) + (room - digits) as f32 * cell;
    for ch in t.chars() {
        let mut bytes = [0u8; 4];
        let one = ch.encode_utf8(&mut bytes);
        let w = ink::measure(g, face, cap, one);
        ink::text(ink.as_deref_mut(), g, face, cap, pen + ((cell - w) * 0.5).floor(), mid - cap * 0.5, col, one);
        pen += cell;
    }
    room as f32 * cell
}

/// The places in the pill that slide when what stands before them changes its width: where the frames made start,
/// the first line, the stage's ms, the limit's chip, the second line, and the pill's end.
pub(crate) const PILL_STOPS: usize = 6;

/// The pill laid out from `x0` (its plate's left) with its middle at `mid`: drawn into `ink` when given. Its stops
/// (from `x0`) as the layout gives them; with `eased` each part is drawn from its eased stop instead, so a number
/// that gets room for a digit more, or a part that opens, moves what follows it over a few frames and not at once.
#[allow(clippy::too_many_arguments)]
fn pill_lay(
    mut ink: Option<&mut Ink>,
    g: &mut Glyphs,
    p: &Pill,
    m: &PillMetrics,
    x0: f32,
    mid: f32,
    k: f32,
    fade: f32,
    eased: Option<&[f32; PILL_STOPS]>,
) -> [f32; PILL_STOPS] {
    let mut stops = [0.0f32; PILL_STOPS];
    let mut stop = |i: usize, x: &mut f32| {
        stops[i] = *x - x0;
        if let Some(e) = eased {
            *x = x0 + im_round(e[i]);
        }
    };
    let label_ink = alpha([255, 255, 255, 158], fade);
    let unit_ink = alpha([255, 255, 255, 128], fade);
    let value_ink = alpha(VALUE_INK, fade);
    // The processor's ink: the theme's, amber under a limit, red while its stage is held.
    let cpu_ink = blend(blend(THEME, AMBER, p.chip), HELD_INK, p.heat);
    let mut x = x0 + im_round(13.0 * k);
    let text = |ink: &mut Option<&mut Ink>, g: &mut Glyphs, face: Face, cap: f32, x: f32, col: Col, t: &str| -> f32 {
        ink::text(ink.as_deref_mut(), g, face, cap, x, mid - cap * 0.5, col, t)
    };
    let separator = |ink: &mut Option<&mut Ink>, x: &mut f32| {
        *x += im_round(10.0 * k);
        if let Some(ink) = ink.as_deref_mut() {
            let lh = im_round(6.0 * k);
            ink.rect_filled(pos2(*x, mid - lh), pos2(*x + 1.0, mid + lh), alpha(SEPARATOR, fade), 0.0, 0);
        }
        *x += 1.0 + im_round(10.0 * k);
    };
    // The rate on the screen, large; with frame generation the frames made, after two chevrons that point back at it.
    x += figure(&mut ink, g, Face::Bold, m.rate, x, mid, alpha([255, 255, 255, 247], fade), &p.rate, p.room[0]) + im_round(4.0 * k);
    x += text(&mut ink, g, Face::Body, m.cap, x, label_ink, "FPS");
    stop(0, &mut x);
    if p.made_open > 0.01 {
        // The part opens its room first and shows its content once most of the room is there.
        let open = ease_out(p.made_open);
        let show = ((open - 0.6) / 0.4).clamp(0.0, 1.0) * fade;
        let (lead, chevrons) = (im_round(7.0 * k), im_round(12.2 * k));
        let full = lead + chevrons + p.room[1].max(p.made.chars().count()) as f32 * digit_cell(g, Face::Bold, m.cap);
        if show > 0.0 && ink.is_some() {
            if let Some(ink) = ink.as_deref_mut() {
                let (s, w) = (3.0 * k, (1.5 * k).max(1.0));
                for i in 0..2 {
                    let cx = x + lead + s * 0.5 + i as f32 * 4.2 * k;
                    let points = [pos2(cx + s * 0.5, mid - s), pos2(cx - s * 0.5, mid), pos2(cx + s * 0.5, mid + s)];
                    ink.polyline(&points, alpha(THEME, 0.95 * show), w, false, false, ink::Side::Center, f32::MAX);
                }
            }
            figure(&mut ink, g, Face::Bold, m.cap, x + lead + chevrons, mid, alpha(VALUE_INK, show), &p.made, p.room[1]);
        }
        x += im_round(full * open);
    }
    stop(1, &mut x);
    separator(&mut ink, &mut x);
    // The processor: four rising bars lit by the game's share of all the processors, that share, and the longer of
    // the update and the render in ms; under a power or heat limit, what the limit takes in an amber chip.
    {
        let (bw, gap) = (im_round(2.8 * k).max(2.0), im_round(1.8 * k).max(1.0));
        if let Some(ink) = ink.as_deref_mut() {
            let lit = (p.bars / 25.0).clamp(0.0, 4.0);
            let foot = im_round(mid + 6.5 * k);
            for i in 0..4 {
                let bh = im_round((4.5 + 3.0 * i as f32) * k);
                let bx = x + i as f32 * (bw + gap);
                let (a, b) = (pos2(bx, foot - bh), pos2(bx + bw, foot));
                ink.rect_filled(a, b, [255, 255, 255, (41.0 * fade) as u8], 1.2 * k, 0);
                let on = (lit - i as f32).clamp(0.0, 1.0);
                if on > 0.0 {
                    ink.rect_filled(a, b, alpha(cpu_ink, on * fade), 1.2 * k, 0);
                }
            }
        }
        x += 4.0 * bw + 3.0 * gap + im_round(7.0 * k);
    }
    x += text(&mut ink, g, Face::Body, m.cap, x, label_ink, "CPU") + im_round(6.0 * k);
    x += figure(&mut ink, g, Face::Bold, m.cap, x, mid, value_ink, &p.share, p.room[2]) + im_round(1.0 * k).max(1.0);
    x += text(&mut ink, g, Face::Body, m.unit, x, unit_ink, "%") + im_round(7.0 * k);
    stop(2, &mut x);
    x += figure(&mut ink, g, Face::Bold, m.cap, x, mid, blend(value_ink, alpha(HELD_INK, fade), p.heat), &p.stage, p.room[3]) + im_round(2.5 * k).max(1.0);
    x += text(&mut ink, g, Face::Body, m.unit, x, unit_ink, "ms");
    stop(3, &mut x);
    if p.chip > 0.01 {
        let open = ease_out(p.chip);
        let (arrow, inner) = (im_round(7.0 * k), im_round(5.0 * k));
        // Two digits' room and the sign.
        let digits = 2.0 * digit_cell(g, Face::Bold, m.chip);
        let full = inner + arrow + im_round(3.0 * k) + digits + ink::measure(g, Face::Bold, m.chip, "%") + inner + 1.0;
        let w = im_round(full * open);
        x += im_round(7.0 * k * open);
        if ink.is_some() {
            let ch = im_round(8.0 * k);
            let (a, b) = (pos2(x, mid - ch), pos2(x + w, mid + ch));
            if let Some(ink) = ink.as_deref_mut().filter(|_| w >= 2.0) {
                ink.rect_filled(a, b, alpha(AMBER, 0.16 * fade * open), ch, 0);
                ink.rect_stroke(a, b, alpha(AMBER, 0.35 * fade * open), ch, 1.0, 0);
            }
            // Its content once there is room for it: an arrow pointing down (the clock lowered) and the percent.
            if open > 0.85 {
                let show = alpha(AMBER, fade * (open - 0.85) / 0.15);
                let (ax, s) = (x + inner + arrow * 0.5, 3.2 * k);
                if let Some(ink) = ink.as_deref_mut() {
                    ink.convex(&[pos2(ax - s, mid - s * 0.55), pos2(ax + s, mid - s * 0.55), pos2(ax, mid + s * 0.75)], show, false);
                }
                let tx = x + inner + arrow + im_round(3.0 * k);
                let tw = figure(&mut ink, g, Face::Bold, m.chip, tx, mid, show, &p.limit, 2);
                ink::text(ink.as_deref_mut(), g, Face::Bold, m.chip, tx + tw, mid - m.chip * 0.5, show, "%");
            }
        }
        x += w;
    }
    stop(4, &mut x);
    separator(&mut ink, &mut x);
    // The card: how busy it is.
    x += text(&mut ink, g, Face::Body, m.cap, x, label_ink, "GPU") + im_round(6.0 * k);
    x += figure(&mut ink, g, Face::Bold, m.cap, x, mid, value_ink, &p.card, p.room[4]) + im_round(1.0 * k).max(1.0);
    x += text(&mut ink, g, Face::Body, m.unit, x, unit_ink, "%");
    x += im_round(13.0 * k);
    stop(5, &mut x);
    stops
}

/// F9's compact step, a pill: the rate on the screen (with frame generation the frames shown, and after it the frames
/// made), the processor (bars lit by the game's share of all processors, that share, the longer of the update and
/// the render in ms, red where its threads stood held a quarter of it or more, and an amber chip with what a power
/// or heat limit takes) and the card's busy share; 16 pixels in from the left (or the right) and
/// 14 from the edge at the screen's scale, unless dragged elsewhere. It fades and slides in, its bars and chip ease
/// to their figures. Its size holds still while the figures change: every digit has a cell of one width, and a
/// number keeps the room of its most digits for [`ROOM_HOLD`] seconds. When its size does change (frame generation
/// starts, the limit's chip opens, a number gets a digit more), its width and the places of its parts ease there.
pub(crate) fn compact(d: &mut Draw, g: &mut Glyphs, v: &PerfView, place: &Place, motion: &mut StripMotion) {
    let k = place.menu_scale.max(0.5);
    let m = PillMetrics::new(k);
    let whole = |x: f32| if x.is_finite() { format!("{x:.0}") } else { "-".to_owned() };
    let fps = v.fps.unwrap_or(f32::NAN);
    // Frame generation: the presents' rate where it is clearly past the frames made.
    let shown = v.shown_fps.filter(|s| fps.is_finite() && s.is_finite() && *s > fps * 1.2);
    let (game, render) = (v.game.unwrap_or((f32::NAN, f32::NAN)), v.render.unwrap_or((f32::NAN, f32::NAN)));
    // The longer of the two stages (one may be unknown).
    let stage = match (game.0.is_finite(), render.0.is_finite()) {
        (true, true) => if game.0 >= render.0 { game } else { render },
        (true, false) => game,
        _ => render,
    };
    let held = stage.0.is_finite() && stage.1.is_finite() && stage.0 > 0.0 && stage.1 >= 0.25 * stage.0;
    let share = v.cpu_share.filter(|s| s.is_finite()).map(|s| s.clamp(0.0, 100.0));
    // The limit's chip stays, once shown, until the limit is well gone: one about its threshold does not blink.
    let from = if motion.pill.limited { LIMIT_UNTIL } else { LIMIT_FROM };
    let limit = v.cpu_limit.filter(|l| l.is_finite() && *l >= from);
    let busy = v.gpu.load.as_ref().map(|l| l.0).filter(|b| b.is_finite()).map(|b| b.clamp(0.0, 100.0));
    // The eased parts; a pill that was not there the frame before arrives.
    if motion.at[STRIP_RATE].is_none() {
        motion.pill = super::PillMotion { since: Some(d.now), stops: [f32::NAN; PILL_STOPS], ..Default::default() };
    }
    let since = *motion.pill.since.get_or_insert(d.now);
    let arrive = ease_out(((d.now - since) / 0.4) as f32);
    if arrive < 1.0 {
        d.moving = true;
    }
    motion.pill.limited = limit.is_some();
    if shown.is_some() {
        motion.pill.made = whole(fps);
    }
    let rate = whole(shown.unwrap_or(fps));
    let texts = [rate, motion.pill.made.clone(), share.map_or_else(|| "-".to_owned(), whole), whole(stage.0), busy.map_or_else(|| "-".to_owned(), whole)];
    // Each number's room: its digits now, or the most it had in the last while.
    let mut room = [0usize; PILL_NUMBERS];
    for (i, t) in texts.iter().enumerate() {
        let need = t.chars().count().min(255) as u8;
        let (have, since) = (&mut motion.pill.room[i], &mut motion.pill.room_low[i]);
        if need >= *have {
            (*have, *since) = (need, None);
        } else if d.now - *since.get_or_insert(d.now) >= ROOM_HOLD {
            (*have, *since) = (need, None);
        }
        room[i] = usize::from(*have);
    }
    let [rate, made, share_text, stage_text, card] = texts;
    let pill = Pill {
        rate,
        made,
        made_open: d.follow(&mut motion.pill.made_open, if shown.is_some() { 1.0 } else { 0.0 }, 7.0, 0.01),
        share: share_text,
        stage: stage_text,
        limit: format!("{:.0}", limit.unwrap_or(0.0).min(99.0)),
        card,
        room,
        bars: d.follow(&mut motion.pill.cpu, share.unwrap_or(0.0), 9.0, 0.3),
        chip: d.follow(&mut motion.pill.chip, if limit.is_some() { 1.0 } else { 0.0 }, 7.0, 0.01),
        heat: d.follow(&mut motion.pill.heat, if held { 1.0 } else { 0.0 }, if held { 20.0 } else { 3.0 }, 0.02),
    };
    let (width, height) = frame_size(d);
    // The stops ease to where the layout puts them (at once when the pill arrives: they are not numbers yet).
    let to = pill_lay(None, g, &pill, &m, 0.0, 0.0, k, 1.0, None);
    for (at, to) in motion.pill.stops.iter_mut().zip(to) {
        d.follow(at, to, 14.0, 0.5);
    }
    let stops = motion.pill.stops;
    let w = im_round(stops[PILL_STOPS - 1]);
    let (inset, gap) = (im_round(16.0 * k), im_round(14.0 * k));
    if w + inset > width || m.h + gap > height {
        motion.at[STRIP_RATE] = None;
        return;
    }
    let default_x = if place.right != 0 { width - inset - w } else { inset };
    let (at, _) = placed(d, motion, STRIP_RATE, w, m.h, default_x, place.bottom != 0, gap);
    // It slides in from the side it stands at.
    let slide = im_round(14.0 * k * (1.0 - arrive)) * if place.right != 0 { 1.0 } else { -1.0 };
    let x0 = at.x + slide;
    let mut ink = Ink::new(g.texture(d.p.ctx()), g);
    mod_plate(&mut ink, Plate::of(place), pos2(x0, at.y), pos2(x0 + w, at.y + m.h), m.h * 0.5, 0, k, arrive);
    pill_lay(Some(&mut ink), g, &pill, &m, x0, im_round(at.y + m.h * 0.5), k, arrive, Some(&stops));
    ink.emit(&d.p, d.ppp, None);
}

/// The pipelines' progress, at the middle of the top edge unless dragged elsewhere, at the screen's scale: the words
/// with the spinner after them, the count, the part done in percent, and along its edge a thin line of the part done.
pub(crate) fn draw_top(d: &mut Draw, g: &mut Glyphs, top: Option<&Top>, place: &Place, motion: &mut StripMotion) {
    let Some(top) = top else {
        motion.at[STRIP_PIPELINES] = None;
        return;
    };
    if !g.ready() {
        return;
    }
    let k = place.menu_scale.max(0.5);
    let part = if top.part.is_finite() { top.part } else { 0.0 }.clamp(0.0, 1.0);
    let mut items = vec![Item::new(top.title.clone(), Icon::Spin, [255, 255, 255, 235])];
    if !top.count.is_empty() {
        items.push(Item::new(top.count.clone(), Icon::None, [255, 255, 255, 200]));
    }
    items.push(Item::new(format!("{:.0}%", part * 100.0), Icon::None, THEME));
    let m = Metrics::new(k);
    let (width, height) = frame_size(d);
    let w = self::width(g, &items, &m);
    let h = m.h + band_of(k, true);
    if w > width || h > height {
        motion.at[STRIP_PIPELINES] = None;
        return;
    }
    let (at, bottom) = placed(d, motion, STRIP_PIPELINES, w, h, im_round((width - w) * 0.5), false, 0.0);
    let mut ink = Ink::new(g.texture(d.p.ctx()), g);
    draw(&mut ink, g, Plate::of(place), at.x, at.y, bottom, &items, k, part, d.now);
    ink.emit(&d.p, d.ppp, None);
    // The spinner turns.
    d.ticking = true;
}
