//! The F8 window as the old ImGui drawing (0.0.1's `menu.cpp`, the oplite look) drew it, ported line for line: a strip
//! a row per logical processor coloured by its load in the half second each of the last frames fell in (the spikes of
//! the processor side carried down across it), the last spike and the processors at 90 % or more then, a bar per
//! logical processor (its load now, split by what ran on it), and what the colours are. Under them (new, not in the
//! old drawing) the biggest threads counted as the layer's other, by name, with their ms a frame and the processors
//! they keep busy. Under the F9 panel (or its compact strip), on its side, as wide as it; alone, in the F9 panel's
//! corner.

use super::Draw;
use super::perf::{self, BAD, C3, Canvas, Drawn, FIXED, LABEL_DIM, PAD, Plate, Role, SMALL, TEXT, TEXT_H, TRACK, VALUE, corner_panel, frame_size};
use crate::dwrite::Glyphs;
use crate::look::{Cores, CoresView, Place, STRIP_RATE};

const SLOW_CORE: C3 = [150, 132, 220];
/// The layer's other threads' colour where the owners do not name it (the cores window's).
const LAYER_OTHER: C3 = [235, 215, 80];

fn spiky(f: f32, median: f32) -> bool {
    f > 1.5 * median && f > 4.0
}

/// The window's parts at the canvas's column; its height. `frame_ms` the frame's time, for the layer's threads' ms.
fn lay_out(c: &mut Canvas<'_>, v: &CoresView, frame_ms: Option<f32>) -> f32 {
    let x = PAD;
    let w = c.column;
    let n = v.busy.len();
    let slow_at = |p: usize| v.slow.get(p).copied().unwrap_or(false);
    let busy_at = |p: usize| v.busy.get(p).copied().unwrap_or(0.0);
    // The heading and the processor side's graph are not drawn: the window starts at the strip; the graph's median
    // still marks the spikes.
    let values: Vec<f32> = v.graph.iter().map(|g| g.0).collect();
    let mut sorted = values.clone();
    sorted.sort_by(f32::total_cmp);
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    let (gx, gw) = (x, w);
    let mut y = PAD;
    // The strip: each processor's load in the half second each frame fell in (none yet for the frames of the half
    // second being measured).
    let rh = (56.0 / n.max(1) as f32).clamp(1.5, 4.0);
    let frames = values.len();
    let sample_of = |i: usize| v.graph[i].1.filter(|&s| s < v.samples.len());
    let load = |smp: usize, p: usize| v.samples[smp].get(p).copied().unwrap_or(0.0);
    // (Drawn only, not measured: the old drawing's strip was not in its ink, so the window's top is the spike line's.)
    if c.drawing() && frames > 0 {
        for p in 0..n {
            let kind = if slow_at(p) { SLOW_CORE } else { VALUE };
            let mut i = 0;
            while i < frames {
                let smp = sample_of(i);
                let mut j = i;
                while j < frames && sample_of(j) == smp {
                    j += 1;
                }
                if let Some(smp) = smp {
                    let busy = load(smp, p);
                    let full = busy >= 90.0;
                    let (fx, fw) = (gw * i as f32 / frames as f32, gw * (j - i) as f32 / frames as f32);
                    let a = if full { 1.0 } else { 0.12 + 0.88 * (busy / 100.0).clamp(0.0, 1.0) };
                    c.rect(gx + fx, y + p as f32 * rh, fw, (rh - 0.5).max(1.0), if full { FIXED } else { kind }, a);
                }
                i = j;
            }
        }
        // Each spike's frame carried down across the strip, so its row of processors reads under it.
        for (i, f) in values.iter().enumerate() {
            if spiky(*f, median) {
                c.rect(gx + gw * (i as f32 + 0.5) / frames as f32 - 0.5, y, 1.0, n as f32 * rh, BAD, 0.6);
            }
        }
    }
    y += n as f32 * rh + 6.0;
    // The spikes: how many, the longest, and the processors at 90 % or more in its half second.
    let mut last: Option<usize> = None;
    let mut count = 0;
    for (i, f) in values.iter().enumerate() {
        if spiky(*f, median) {
            count += 1;
            if last.is_none_or(|l| *f > values[l]) {
                last = Some(i);
            }
        }
    }
    let dot = perf::DOT;
    let spike = match last {
        None => format!("No spike in the last {frames} frames"),
        Some(l) => {
            let mut s = format!("{count} spike{}{dot}longest {} ms", if count == 1 { "" } else { "s" }, perf::ms(values[l]));
            match sample_of(l) {
                Some(smp) => {
                    let full: Vec<String> =
                        (0..n).filter(|&p| load(smp, p) >= 90.0).map(|p| format!("{p}{}", if slow_at(p) { "s" } else { "" })).collect();
                    s += dot;
                    s += &if full.is_empty() { "no processor at 90 %+".to_owned() } else { format!("at 90 %+: {}", full.join(", ")) };
                }
                None => {
                    s += dot;
                    s += "its half second not measured yet";
                }
            }
            s
        }
    };
    c.text(x, y + 2.0, SMALL, &spike, if last.is_none() { LABEL_DIM } else { TEXT });
    y += 22.0;
    // A bar a logical processor: its number (and its class, F or S, the slow ones in purple), its load split by what
    // ran on it, each owner in its colour, its percent; a processor at 90 % or more with its percent in amber and an
    // amber mark at its bar's end. (13 units a row.)
    const RC: f32 = 13.0;
    const RS: f32 = 0.66;
    let owners = {
        let g = v.owner_names.len().min(v.owner_colours.len());
        if g > 0 && v.owners.len() == n { g } else { 0 }
    };
    let nx = if v.classes { 34.0 } else { 26.0 };
    for p in 0..n {
        let ry = y + p as f32 * RC;
        let busy = busy_at(p).clamp(0.0, 100.0);
        let full = busy >= 90.0;
        let label = if v.classes { format!("{p} {}", if slow_at(p) { "S" } else { "F" }) } else { format!("{p}") };
        c.text(x, ry - 1.0, RS, &label, if slow_at(p) { SLOW_CORE } else { LABEL_DIM });
        let (bx, bw) = (x + nx, w - nx - 42.0);
        let parts: Vec<(f32, C3)> = if owners > 0 {
            (0..owners).map(|g| (v.owners[p].get(g).copied().unwrap_or(0.0), v.owner_colours[g])).collect()
        } else {
            vec![(busy / 100.0, if slow_at(p) { SLOW_CORE } else { VALUE })]
        };
        c.segments(bx, ry + 4.0, bw, 5.0, &parts, TRACK);
        if full {
            c.round_rect(bx + bw + 3.0, ry + 3.0, 3.0, 7.0, 1.5, FIXED, 0);
        }
        c.text_right(x + w, ry - 1.0, RS, &format!("{busy:.0}%"), if full { FIXED } else { TEXT });
    }
    y += n as f32 * RC + 4.0;
    // What the colours are: the owners, then the marks; as many to a line as fit.
    let mut lx = x;
    let mut key = |c: &mut Canvas<'_>, y: &mut f32, colour: C3, what: &str| {
        let kw = 11.0 + c.width(Role::Text, SMALL, what);
        if lx > x && lx + kw > x + w {
            lx = x;
            *y += 18.0;
        }
        c.round_rect(lx, *y + 4.5, 9.0, 9.0, 4.5, colour, 0);
        lx += 11.0 + c.text(lx + 11.0, *y + 2.0, SMALL, what, LABEL_DIM) + 12.0;
    };
    for g in 0..owners {
        key(c, &mut y, v.owner_colours[g], &v.owner_names[g]);
    }
    if owners == 0 {
        key(c, &mut y, VALUE, if v.classes { "fast" } else { "load" });
    }
    if v.classes {
        key(c, &mut y, SLOW_CORE, "slow core (S)");
    }
    key(c, &mut y, FIXED, "90 %+");
    key(c, &mut y, BAD, "spike");
    // The biggest threads counted as the layer's other (the game sends those at 10 ms a second or more; none, no
    // heading): a heading in its colour, then a line each, its name (with its hint and how many threads, past one,
    // in dim where they fit) at the left, its ms a frame and the processors it keeps busy at the right, as the
    // legend's lines.
    if !v.layer_top.is_empty() {
        let colour = v.owner_names.iter().position(|n| n == "layer other").and_then(|i| v.owner_colours.get(i).copied()).unwrap_or(LAYER_OTHER);
        y += 18.0 + 6.0;
        c.write(Role::Strong, x, y + 2.0, SMALL, "layer other, biggest", colour);
        for (name, ms_per_s, threads) in &v.layer_top {
            y += 18.0;
            let cores = ms_per_s / 1000.0;
            let figures = match frame_ms {
                Some(f) => format!("{:.1} ms  {cores:.2}", ms_per_s * f / 1000.0),
                None => format!("{cores:.2}"),
            };
            let left = c.text_right(x + w, y + 2.0, SMALL, &figures, TEXT);
            // The name whole; its hint (after two spaces) only where the name and the hint fit before the figures,
            // then the thread count where it fits; the name cut only where it alone does not fit.
            let (who, hint) = name.split_once("  ").map_or((name.as_str(), ""), |(n, h)| (n, h.trim()));
            let count = if *threads > 1 { format!("  \u{00D7}{threads}") } else { String::new() };
            let room = left - x - 12.0;
            let name_w = c.width(Role::Text, SMALL, who);
            let count_w = c.width(Role::Text, SMALL, &count);
            let hint = if hint.is_empty() { String::new() } else { format!("  {hint}") };
            let hint_w = c.width(Role::Text, SMALL, &hint);
            let (hint, count) = if name_w + hint_w + count_w <= room {
                (hint, count)
            } else if name_w + count_w <= room {
                (String::new(), count)
            } else {
                (String::new(), String::new())
            };
            let fitted = c.fit(Role::Text, SMALL, who, room);
            let mut at = x + c.text(x, y + 2.0, SMALL, &fitted, TEXT);
            for extra in [hint, count] {
                if !extra.is_empty() {
                    at += c.text(at, y + 2.0, SMALL, &extra, LABEL_DIM);
                }
            }
        }
    }
    y + 2.0 + TEXT_H * SMALL + PAD
}

/// Draws the window: under the F9 panel (`f9`, its box) or its strip, on its side, as wide as it; alone, in the F9
/// panel's corner. `frame_ms` the frame's time (the F9 panel's), for the layer's threads' ms a frame.
pub(crate) fn draw(d: &mut Draw, g: &mut Glyphs, cores: Option<&Cores>, place: &Place, f9: Option<Drawn>, frame_ms: Option<f32>) {
    let Some(cores) = cores else { return };
    if !g.ready() {
        return;
    }
    let v = &cores.view;
    // (The tests lay it under the panel last drawn, as the old previews did.)
    #[cfg(test)]
    let f9 = f9.or(*perf::LAST_F9.lock().unwrap_or_else(|e| e.into_inner()));
    let (width, height) = frame_size(d);
    let (right, bottom) = (place.right != 0, place.bottom != 0);
    let mut stack = 0.0;
    let mut column = 380.0;
    if let Some(b) = f9 {
        stack = if bottom { height - b.y + 6.0 } else { b.y + b.h + 6.0 - place.margin.min(height) };
        column = b.column;
    } else if let Some(r) = d.strips[STRIP_RATE] {
        // Under the strip (or over it, at the foot), 6 pixels from it.
        let (ry, rh) = (r.top() * d.ppp, r.height() * d.ppp);
        stack = if bottom { height - ry + 6.0 - place.margin.min(height) } else { ry + rh + 6.0 - place.margin.min(height) };
    }
    // The frame's time for the layer's threads: the panel's, else the processor side's usual frame.
    let frame_ms = frame_ms.filter(|f| f.is_finite() && *f > 0.0).or_else(|| {
        let mut sorted: Vec<f32> = v.graph.iter().map(|g| g.0).filter(|f| f.is_finite()).collect();
        sorted.sort_by(f32::total_cmp);
        sorted.get(sorted.len() / 2).copied().filter(|f| *f > 0.0)
    });
    corner_panel(
        d,
        g,
        Plate::of(place),
        &mut |c: &mut Canvas<'_>| {
            c.column = column;
            2.0 * PAD + column
        },
        place.panel_scale,
        place.margin,
        (right, bottom),
        (width, height),
        &mut |c: &mut Canvas<'_>| lay_out(c, v, frame_ms),
        stack.max(0.0),
    );
}
