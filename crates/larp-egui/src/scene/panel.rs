//! The caller's corner panel ([`PanelView`], the look off), drawn as it is laid out: the plate (the old panel's
//! colours, a corner each), the rectangles over it, then the texts on their baselines, their capitals as high as given.

use egui::{Align, Color32, CornerRadius, Rect, pos2};

use super::Draw;
use crate::theme::{self, SEGOE_CAP};
use crate::{Font, PanelView};

const PLATE_TL: [u8; 3] = [17, 19, 25];
const PLATE_TR: [u8; 3] = [26, 29, 38];
const PLATE_BL: [u8; 3] = [11, 12, 17];
const PLATE_BR: [u8; 3] = [15, 17, 22];
const PLATE_ALPHA: f32 = 0.93;

/// `rgba`, red in the low byte, as egui's colour.
fn colour(rgba: u32) -> Color32 {
    let [r, g, b, a] = rgba.to_le_bytes();
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

pub(crate) fn draw(d: &mut Draw, panel: Option<&PanelView>) {
    let Some(v) = panel else { return };
    let k = 1.0 / d.ppp;
    let p = &d.p;
    let plate = Rect::from_min_max(pos2(v.x0 * k, v.y0 * k), pos2(v.x1 * k, v.y1 * k));
    if plate.is_positive() {
        theme::gradient(
            p,
            plate,
            [PLATE_TL, PLATE_TR, PLATE_BL, PLATE_BR].map(|c| theme::col(c, PLATE_ALPHA)),
        );
    }
    for r in &v.rects {
        let rect = Rect::from_min_max(pos2(r.x0 * k, r.y0 * k), pos2(r.x1 * k, r.y1 * k));
        if rect.is_positive() {
            p.rect_filled(rect, CornerRadius::ZERO, colour(r.rgba));
        }
    }
    let mut end = 0.0f32;
    for t in &v.texts {
        if t.text.is_empty() || t.cap.partial_cmp(&0.0) != Some(std::cmp::Ordering::Greater) {
            continue;
        }
        let size = t.cap / SEGOE_CAP * k;
        let f = match t.font {
            Font::Body => theme::font(size, false),
            Font::Bold | Font::Head => theme::font(size, true),
            Font::Mono => theme::mono(size),
        };
        let base = t.baseline * k;
        let c = colour(t.rgba);
        end = match t.align {
            crate::Align::Left => t.x * k + theme::text_on_baseline(p, t.x * k, base, Align::Min, &t.text, f, c),
            crate::Align::Right => {
                theme::text_on_baseline(p, t.x * k, base, Align::Max, &t.text, f, c);
                t.x * k
            }
            crate::Align::After => {
                let x = end + t.x * k;
                x + theme::text_on_baseline(p, x, base, Align::Min, &t.text, f, c)
            }
        };
    }
}
