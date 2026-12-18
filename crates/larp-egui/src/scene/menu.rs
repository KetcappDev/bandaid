//! The F10 menu: the in-game demo's panel (`ingame-egui-demo` `app.rs`: `frame`, `main_surface`, `top_tabs`,
//! `page_view`, `row`, `popup_ui`), docked at the right of the frame over a shade, sliding and fading in.
//!
//! Along its top the pages as icons and the close button; then the page: its name, its line and Reset page, its
//! options in cards under their sections' headings, each a row with its name and the first sentence of what it does
//! at the left and its control at the right (a switch, segments, a slider, a select that opens a list of the values,
//! or a button); at the foot the description of the row under the mouse (else the keyboard's), when a change takes
//! effect, and the keys.
//!
//! Input stays with the caller: the menu draws, and tells where its parts are (`crate::hit`); the mouse's place and
//! wheel come in through `crate::set_pointer` and `crate::wheel`.

use std::collections::HashMap;

use egui::{Align, Color32, CornerRadius, Painter, Rect, Stroke, StrokeKind, pos2, vec2};

use super::Draw;
use crate::theme::{
    self, ACCENT, ACCENT_INK, ACTIVE, BORDER, FG, FG_MUTED, FG_SECONDARY, FG_TERTIARY, FOG, Glyph, HOVER, Icon, MENU, R_MD,
    R_ROW, R_XL, SECONDARY_BG, SIDEBAR, SUCCESS, SURFACE, T_BASE, T_HEADING, T_SM, T_XS, Tint, WARNING, col, white, ERROR,
};
use crate::{Hint, Hit, Keys, Kind, MenuRow, MenuView, PreparedMenu, Tone, VramView};

/// The panel: its width and its margin from the frame's edges.
const PANEL_W: f32 = 500.0;
const PANEL_M: f32 = 20.0;
/// The bar at the top: the pages' icons and the close button.
const TOOLBAR: f32 = 40.0;
const NAV_ICON: f32 = 16.0;
/// The page's column: its widest, and the space either side of it.
const CONTENT_W: f32 = 680.0;
const PAD_X: f32 = 20.0;
/// A row, and the space inside a card at its sides.
const ROW_H: f32 = 60.0;
const ROW_PAD: f32 = 16.0;
/// The page's head (its name, its line, Reset page), a section's heading and the space after a section.
const HEADER_H: f32 = 112.0;
const GROUP_TITLE: f32 = 30.0;
const GROUP_GAP: f32 = 28.0;
/// The video memory card under the page's head (where the page has one).
const VRAM_H: f32 = 104.0;
/// The widest the segments of a row may be; wider, the row is a select.
const SEG_MAX: f32 = 300.0;
/// The open list: an entry's height and the list's tallest.
const MENU_ITEM: f32 = 28.0;
const MENU_MAX_H: f32 = 350.0;
/// The foot: the description (two lines), when a change takes effect, and the keys.
const ABOUT_LINE: f32 = 18.0;
const FOOT_H: f32 = 118.0;
/// The shade over the game, at its strongest (of 255).
const SHADE: f32 = 150.0;
/// A page's fade and rise when the page changes, and the slide of a value that changed, seconds.
const PAGE_TIME: f64 = 0.26;
const VALUE_TIME: f64 = 0.2;
/// A notch of the wheel, points.
const WHEEL_STEP: f32 = 60.0;

/// The menu's state between frames: what it was given, and its motions.
#[derive(Default)]
pub(crate) struct MenuState {
    /// The menu given last (`None`: closed).
    given: Option<PreparedMenu>,
    /// The menu drawn: the one given, kept while it fades out after it closed.
    last: Option<PreparedMenu>,
    shown: f32,
    /// The menu was given at the frame before.
    was_open: bool,
    opened_at: Option<f64>,
    page: Option<usize>,
    page_changed_at: f64,
    /// The page's scroll (points) and where it goes.
    scroll: f32,
    scroll_target: f32,
    /// The open list's scroll.
    list_scroll: f32,
    /// The keyboard moved the cursor: its row is scrolled into view.
    reveal: bool,
    /// The rows' motions (hovers, switches' knobs, segments' pills), by a key of the part.
    anim: HashMap<u64, f32>,
    /// The row whose value changed, when, and the way (-1 back, +1 on).
    value_anim: Option<(usize, f64, f32)>,
}

impl MenuState {
    /// Takes the menu given for this frame; true if it differs from the one before.
    pub(crate) fn take_given(&mut self, menu: Option<&PreparedMenu>) -> bool {
        let same = match (&self.given, menu) {
            (None, None) => true,
            (Some(a), Some(b)) => (a.serial != 0 && a.serial == b.serial) || (a.menu == b.menu && a.keys == b.keys),
            _ => false,
        };
        if !same {
            self.given = menu.cloned();
        } else if let (Some(a), Some(b)) = (&mut self.given, menu) {
            a.serial = b.serial;
        }
        !same
    }

    /// The menu is open, or still fading out.
    pub(crate) fn showing(&self) -> bool {
        self.given.is_some() || self.shown > 0.0
    }

    /// Notes a change of page, of the cursor or of the cursor's value against the menu drawn before.
    fn note_changes(&mut self, new: &MenuView, now: f64) {
        let Some(old) = self.last.as_ref().map(|l| &l.menu) else {
            self.page = Some(new.tab_shown);
            self.reveal = true;
            return;
        };
        if self.page != Some(new.tab_shown) {
            self.page = Some(new.tab_shown);
            self.page_changed_at = now;
            self.value_anim = None;
            self.scroll = 0.0;
            self.scroll_target = 0.0;
            self.list_scroll = 0.0;
            self.reveal = true;
            return;
        }
        if (old.cursor != new.cursor || old.editing != new.editing) && new.keys_used {
            self.reveal = true;
        }
        if old.editing != new.editing {
            self.list_scroll = 0.0;
        }
        if old.cursor == new.cursor
            && let (Some(a), Some(b)) = (old.rows.get(old.cursor), new.rows.get(new.cursor))
            && a.label == b.label
            && (a.value != b.value || a.index != b.index)
        {
            let dir = if b.index > a.index { 1.0 } else { -1.0 };
            self.value_anim = Some((new.cursor, now, dir));
        }
    }

    /// A 0..1 value for `on` (a hover, a state) under `key`, about 150 ms to settle.
    fn unit(&mut self, d: &mut Draw, key: u64, on: bool) -> f32 {
        let v = self.anim.entry(key).or_insert(if on { 1.0 } else { 0.0 });
        let mut x = *v;
        d.follow(&mut x, if on { 1.0 } else { 0.0 }, 22.0, 0.004);
        *self.anim.get_mut(&key).unwrap_or(&mut 0.0) = x;
        x
    }

    /// `key`'s value following `target` (a pill's place, a knob's).
    fn toward(&mut self, d: &mut Draw, key: u64, target: f32, rate: f32, eps: f32) -> f32 {
        let v = self.anim.entry(key).or_insert(target);
        let mut x = *v;
        d.follow(&mut x, target, rate, eps);
        *self.anim.get_mut(&key).unwrap_or(&mut 0.0) = x;
        x
    }
}

/// A key for [`MenuState::unit`]: the part's kind, the row, and one more number.
fn key(kind: u8, row: usize, j: usize) -> u64 {
    (u64::from(kind) << 56) ^ ((row as u64 & 0xFFFF_FFFF) << 16) ^ (j as u64 & 0xFFFF)
}

/// The mouse is over `r` (the open list aside, `blocked`).
fn over(d: &Draw, r: Rect, blocked: Option<Rect>) -> bool {
    d.pointer.is_some_and(|q| r.contains(q) && !blocked.is_some_and(|b| b.contains(q)))
}

/// How a row's value is chosen.
enum Control {
    Switch(bool),
    Segments,
    Slider,
    Select,
    Button,
    /// A value that cannot be chosen here: its text only.
    Text,
}

fn control_of(p: &Painter, r: &MenuRow) -> Control {
    match r.kind {
        Kind::Switch(on) => Control::Switch(on),
        Kind::Action => Control::Button,
        Kind::Choice if r.choices.len() < 2 => Control::Text,
        Kind::Choice if r.slider => Control::Slider,
        Kind::Choice => {
            let total: usize = r.choices.iter().map(|c| c.chars().count()).sum();
            let short = r.choices.len() <= 4 && total <= 30 && r.choices.iter().all(|c| c.chars().count() <= 13);
            if short && segments_width(p, &r.choices) <= SEG_MAX { Control::Segments } else { Control::Select }
        }
    }
}

fn segments_width(p: &Painter, labels: &[String]) -> f32 {
    labels.iter().map(|l| theme::measure(p, l, T_SM, false) + 22.0).sum::<f32>() + 4.0
}

/// The first sentence of `s`.
fn first_sentence(s: &str) -> &str {
    let mut end = s.len();
    for (i, _) in s.match_indices(". ") {
        end = i + 1;
        break;
    }
    &s[..end]
}

/// The keys of the foot when the caller gives none.
fn game_keys() -> Keys {
    let hint = |k: &[&str], t: &str| Hint { keys: k.iter().map(|s| (*s).to_owned()).collect(), text: t.to_owned() };
    Keys {
        corner: None,
        hints: vec![hint(&["Enter"], "Change"), hint(&["Q", "E"], "Page"), hint(&["Esc"], "Close")],
        about_lines: 2,
        fill: false,
    }
}

pub(crate) fn draw(d: &mut Draw, st: &mut MenuState, menu: Option<&PreparedMenu>) {
    let open = menu.is_some();
    let was_open = std::mem::replace(&mut st.was_open, open);
    if let Some(m) = menu {
        if !was_open || st.opened_at.is_none() {
            st.opened_at = Some(d.now);
        }
        st.note_changes(&m.menu, d.now);
        st.last = Some(m.clone());
    }
    let mut shown = st.shown;
    d.follow(&mut shown, if open { 1.0 } else { 0.0 }, 16.0, 0.004);
    st.shown = shown;
    if shown <= 0.0 {
        st.last = None;
        st.opened_at = None;
        st.page = None;
        st.anim.clear();
        st.value_anim = None;
        return;
    }
    let Some(prepared) = st.last.clone() else { return };
    let v = &prepared.menu;
    let default_keys;
    let keys = match &prepared.keys {
        Some(k) => k,
        None => {
            default_keys = game_keys();
            &default_keys
        }
    };
    let screen = d.screen;
    d.p.rect_filled(screen, CornerRadius::ZERO, Color32::from_black_alpha((SHADE * shown) as u8));
    let full = if keys.fill {
        screen
    } else {
        let w = PANEL_W.min(screen.width() - 2.0 * PANEL_M).max(200.0);
        let x1 = screen.right() - PANEL_M + (1.0 - shown) * 32.0;
        Rect::from_min_max(pos2(x1 - w, screen.top() + PANEL_M), pos2(x1, screen.bottom() - PANEL_M))
    };
    let rad = if keys.fill { 0.0 } else { R_XL };
    if !keys.fill {
        theme::shadow(&d.p, full, R_XL, 12.0, 48.0, 0.55 * shown);
    }
    d.p.rect_filled(full, theme::radius(rad), col(SIDEBAR, shown));
    // The content fades in as it opens.
    let e = theme::ease_out(((d.now - st.opened_at.unwrap_or(d.now)) / 0.25) as f32);
    if e < 1.0 {
        d.moving = true;
    }
    let mut p = d.p.clone();
    p.multiply_opacity(e * shown);
    let hits_from = d.hits.len();
    // The panel takes the mouse wherever nothing else of it is.
    d.hits.push((full, Hit::Panel));

    // The surface, with a hairline ring.
    p.rect_filled(full, theme::radius(rad), col(SURFACE, 1.0));
    p.rect_stroke(full, theme::radius(rad), Stroke::new(1.0, white(0.075)), StrokeKind::Inside);

    // The bar: the pages, the close button.
    let bar = Rect::from_min_max(full.min, pos2(full.right(), full.top() + TOOLBAR));
    let r8 = rad.round() as u8;
    p.rect_filled(bar, CornerRadius { nw: r8, ne: r8, sw: 0, se: 0 }, col(SIDEBAR, 1.0));
    let tabs_right = tabs(d, st, &p, bar, v);
    close_button(d, st, &p, bar, tabs_right);

    // The foot.
    let foot = Rect::from_min_max(pos2(full.left(), full.bottom() - FOOT_H), full.max);
    let view = Rect::from_min_max(pos2(full.left(), bar.bottom()), pos2(full.right(), foot.top()));

    // The open list (drawn last, over the page), where it will stand: the rows under it take no hover.
    let page_rows = layout(&p, v, view);
    let popup = popup_rect(&p, v, &page_rows, st.scroll, view);
    page(d, st, &p, view, v, &page_rows, popup.map(|x| x.0));

    // The toolbar's separator, over the page's top.
    p.rect_filled(Rect::from_min_max(pos2(full.left() + 1.0, bar.bottom() - 1.0), pos2(full.right() - 1.0, bar.bottom())), CornerRadius::ZERO, white(0.07));
    footer(d, &p, foot, v, keys);
    if let Some((r, row, anchor)) = popup {
        list(d, st, &p, v, row, r, anchor);
    }

    if !open {
        d.hits.truncate(hits_from);
    }
}

/// The pages' icons; the page shown grows to hold its name beside its icon (its width eased as the page changes);
/// the name of another page under the mouse in a tip. Where the pages are wider than the bar, the strip slides to
/// keep the page shown in view and the pages cut at an edge fade into the bar there. The right of the strip's room.
fn tabs(d: &mut Draw, st: &mut MenuState, p: &Painter, bar: Rect, v: &MenuView) -> f32 {
    let n = v.tabs.len();
    let tw = 32.0;
    let th = 30.0;
    let gap = 2.0;
    let fade = 28.0;
    let x0 = bar.left() + 8.0;
    // The strip's room: up to the close button.
    let x1 = bar.right() - 8.0 - 32.0 - 8.0;
    let cy = bar.center().y;
    let names: Vec<String> = v.tabs.iter().map(|t| theme::title_case(t)).collect();
    let full: Vec<f32> = names.iter().map(|nm| theme::measure(p, nm, T_SM, true) + 12.0).collect();
    let sel: Vec<f32> = (0..n).map(|i| st.toward(d, key(2, i, 0), if i == v.tab_shown { 1.0 } else { 0.0 }, 16.0, 0.002)).collect();
    let widths: Vec<f32> = (0..n).map(|i| tw + full[i] * sel[i]).collect();
    let total: f32 = widths.iter().map(|w| w + gap).sum::<f32>() - gap;
    let span = x1 - x0;
    // The strip's shift: the page shown (at its full width) inside the room, clear of the fades.
    let max_shift = (total - span).max(0.0);
    let start_of = |k: usize| (0..k).map(|i| tw + if i == v.tab_shown { full[i] } else { 0.0 } + gap).sum::<f32>();
    let a = start_of(v.tab_shown);
    let b = a + tw + full.get(v.tab_shown).copied().unwrap_or(0.0);
    let target = {
        let cur = st.anim.get(&key(6, 0, 0)).copied().unwrap_or(0.0);
        let lo = (b - span + if b < total - 0.5 { fade } else { 0.0 }).max(0.0);
        let hi = (a - if a > 0.5 { fade } else { 0.0 }).max(0.0);
        cur.clamp(lo.min(hi), hi.max(lo)).clamp(0.0, max_shift)
    };
    let shift = st.toward(d, key(6, 0, 0), target, 16.0, 0.3);
    let room = Rect::from_min_max(pos2(x0 - 4.0, bar.top()), pos2(x1, bar.bottom()));
    let sp = p.with_clip_rect(room.intersect(p.clip_rect()));
    let mut x = x0 - shift;
    let mut tip = None;
    for i in 0..n {
        let r = Rect::from_min_size(pos2(x, cy - th * 0.5), vec2(widths[i], th));
        x += r.width() + gap;
        let vis = r.intersect(room);
        if vis.width() <= 0.0 {
            continue;
        }
        d.hits.push((vis, Hit::Tab(i)));
        let active = i == v.tab_shown;
        let is_over = over(d, vis, None);
        let hot = st.unit(d, key(1, i, 0), is_over && !active);
        if sel[i] > 0.0 {
            sp.rect_filled(r, theme::radius(R_ROW), white(HOVER * sel[i]));
        }
        if hot > 0.0 {
            sp.rect_filled(r, theme::radius(R_ROW), white(HOVER * hot));
        }
        let grey = FG_MUTED + (FG - FG_MUTED) * hot.max(sel[i]);
        let ink = theme::lerp_color(white(grey), col(ACCENT, 1.0), sel[i]);
        theme::icon(&sp, Icon::of_tab(&v.tabs[i], i, n), pos2(r.left() + tw * 0.5, r.center().y), NAV_ICON, ink, d.faces.icons);
        if sel[i] > 0.01 {
            // The name, coming into view as the tab grows.
            let tp = sp.with_clip_rect(r.shrink(2.0).intersect(sp.clip_rect()));
            theme::text(&tp, r.left() + tw - 4.0, r.center().y, Align::Min, &names[i], T_SM, true, col(ACCENT_INK, sel[i]));
        }
        if is_over && !active {
            tip = Some((vis, names[i].clone()));
        }
    }
    // The pages cut at an edge fade into the bar.
    let ground = col(SIDEBAR, 1.0);
    let clear = col(SIDEBAR, 0.0);
    if shift > 0.5 {
        let f = Rect::from_min_max(pos2(room.left(), bar.top() + 1.0), pos2(room.left() + fade, bar.bottom() - 1.0));
        theme::gradient(p, f, [ground, clear, ground, clear]);
    }
    if x0 - shift + total > x1 + 0.5 {
        let f = Rect::from_min_max(pos2(x1 - fade, bar.top() + 1.0), pos2(x1, bar.bottom() - 1.0));
        theme::gradient(p, f, [clear, ground, clear, ground]);
    }
    if let Some((r, name)) = tip {
        // The page's name under its icon.
        let w = theme::measure(p, &name, T_XS, false) + 16.0;
        let tr = Rect::from_min_size(pos2((r.center().x - w * 0.5).max(bar.left() + 4.0), r.bottom() + 6.0), vec2(w, 24.0));
        let tp = d.p.clone();
        theme::shadow(&tp, tr, R_MD, 2.0, 8.0, 0.35);
        tp.rect_filled(tr, theme::radius(R_MD), col(MENU, 1.0));
        tp.rect_stroke(tr, theme::radius(R_MD), Stroke::new(1.0, white(BORDER)), StrokeKind::Inside);
        theme::text(&tp, tr.center().x, tr.center().y, Align::Center, &name, T_XS, false, white(FG));
    }
    x1
}

/// The close button at the bar's right.
fn close_button(d: &mut Draw, st: &mut MenuState, p: &Painter, bar: Rect, left: f32) {
    let r = Rect::from_center_size(pos2(bar.right() - 8.0 - 16.0, bar.center().y), vec2(32.0, 30.0));
    if r.left() < left {
        return;
    }
    d.hits.push((r, Hit::Close));
    let hot = st.unit(d, key(3, 0, 0), over(d, r, None));
    if hot > 0.0 {
        p.rect_filled(r, theme::radius(R_ROW), white(HOVER * hot));
    }
    theme::glyph(p, Glyph::Close, r.center(), 10.0, white(FG_SECONDARY + (FG - FG_SECONDARY) * hot), d.faces.icons);
}

/// A row's place on the page: its index among the view's rows, its top (points from the page's top), and whether
/// it is a section's last.
struct Placed {
    row: usize,
    top: f32,
    last: bool,
}

/// The page laid out: the sections (their heading's top and their rows) and the page's height.
struct Layout {
    sections: Vec<(String, f32, Vec<Placed>)>,
    height: f32,
    col_x0: f32,
    col_w: f32,
}

fn layout(_p: &Painter, v: &MenuView, view: Rect) -> Layout {
    let col_w = (view.width() - 2.0 * PAD_X - 24.0).min(CONTENT_W).max(120.0);
    let col_x0 = (view.center().x - col_w * 0.5 - 6.0).round();
    let mut sections: Vec<(String, f32, Vec<Placed>)> = Vec::new();
    let mut y = HEADER_H + if v.vram.is_some() { VRAM_H + GROUP_GAP } else { 0.0 };
    for (i, r) in v.rows.iter().enumerate() {
        let new = sections.last().is_none_or(|s| s.0 != r.section);
        if new {
            if !sections.is_empty() {
                y += GROUP_GAP;
            }
            sections.push((r.section.clone(), y, Vec::new()));
            y += GROUP_TITLE;
        }
        if let Some(s) = sections.last_mut() {
            s.2.push(Placed { row: i, top: y, last: false });
        }
        y += ROW_H;
    }
    for s in &mut sections {
        if let Some(l) = s.2.last_mut() {
            l.last = true;
        }
    }
    Layout { sections, height: y + 24.0, col_x0, col_w }
}

/// The top of row `i` on the page.
fn row_top(l: &Layout, i: usize) -> Option<f32> {
    l.sections.iter().flat_map(|s| s.2.iter()).find(|p| p.row == i).map(|p| p.top)
}

/// The control's box of a select row (its right edge at `right`), as [`row`] draws it.
fn select_rect(p: &Painter, r: &MenuRow, right: f32, mid: f32) -> Rect {
    let text_w = theme::measure(p, &r.value, T_SM, false);
    let w = (text_w + 12.0 + 10.0 + 14.0 + 10.0).clamp(120.0, 230.0);
    Rect::from_min_max(pos2(right - w, mid - 16.0), pos2(right, mid + 16.0))
}

/// Where the open list goes (the cursor's select row, while its value is being chosen), its row and its anchor.
fn popup_rect(p: &Painter, v: &MenuView, l: &Layout, scroll: f32, view: Rect) -> Option<(Rect, usize, Rect)> {
    if !v.editing {
        return None;
    }
    let row = v.cursor;
    let r = v.rows.get(row)?;
    if r.fixed || !matches!(control_of(p, r), Control::Select) {
        return None;
    }
    let top = view.top() - scroll + row_top(l, row)?;
    let mid = top + ROW_H * 0.5;
    let anchor = select_rect(p, r, l.col_x0 + l.col_w - ROW_PAD, mid);
    let n = r.choices.len();
    let pad = 4.0;
    let title_h = 26.0;
    let widest = r.choices.iter().map(|c| theme::measure(p, c, T_SM, false)).fold(0.0, f32::max);
    let w = (2.0 * pad + 8.0 + widest + 12.0 + 16.0 + 8.0).clamp(anchor.width().max(220.0), 380.0).min(view.width() - 16.0);
    let list_h = n as f32 * MENU_ITEM;
    let vis_h = list_h.min(MENU_MAX_H - title_h - 2.0 * pad);
    let h = 2.0 * pad + title_h + vis_h;
    let y = if anchor.bottom() + 4.0 + h <= view.bottom() - 8.0 {
        anchor.bottom() + 4.0
    } else {
        (anchor.top() - 4.0 - h).max(view.top() + 8.0)
    };
    let x = (anchor.right() - w).max(view.left() + 8.0);
    Some((Rect::from_min_size(pos2(x, y), vec2(w, h)), row, anchor))
}

/// The page: its head, its sections of rows, the scroll bar.
fn page(d: &mut Draw, st: &mut MenuState, base: &Painter, view: Rect, v: &MenuView, l: &Layout, blocked: Option<Rect>) {
    let max_scroll = (l.height - view.height()).max(0.0);
    // The wheel over the page (the open list takes it over itself).
    if d.wheel != 0.0 && over(d, view, blocked) {
        st.scroll_target = (st.scroll_target - d.wheel * WHEEL_STEP).clamp(0.0, max_scroll);
        d.moving = true;
    }
    // The keyboard moved: its row scrolled into view.
    if std::mem::take(&mut st.reveal) {
        if let Some(top) = row_top(l, v.cursor) {
            let (a, b) = (top - GROUP_TITLE * 0.5, top + ROW_H);
            // The first row shows the page's head with it.
            let a = if v.cursor == 0 { 0.0 } else { a };
            if a - 8.0 < st.scroll_target {
                st.scroll_target = (a - 8.0).max(0.0);
            } else if b + 16.0 > st.scroll_target + view.height() {
                st.scroll_target = b + 16.0 - view.height();
            }
        }
    }
    st.scroll_target = st.scroll_target.clamp(0.0, max_scroll);
    let mut sc = st.scroll;
    d.follow(&mut sc, st.scroll_target, 18.0, 0.3);
    st.scroll = sc.clamp(0.0, max_scroll.max(0.0));
    let scroll = st.scroll;

    // A page arrives fading in and rising 10 points.
    let pt = theme::ease_out(((d.now - st.page_changed_at) / PAGE_TIME) as f32);
    if pt < 1.0 {
        d.moving = true;
    }
    let rise = (1.0 - pt) * 10.0;
    let mut p = base.with_clip_rect(view.intersect(base.clip_rect()));
    p.multiply_opacity(pt);
    let cx0 = l.col_x0;
    let cx1 = cx0 + l.col_w;
    let y0 = view.top() - scroll + rise;

    // The head: the page's name, its line, and Reset page.
    {
        let ty = y0 + 40.0;
        let name = if v.section.is_empty() { v.tabs.get(v.tab_shown).cloned().unwrap_or_default() } else { v.section.clone() };
        let mut room = l.col_w;
        if v.can_reset {
            let label = if v.reset_asking { "Click again to reset" } else { "Reset page" };
            let w = theme::measure(&p, label, T_SM, false) + 16.0 + 24.0;
            let r = Rect::from_min_max(pos2(cx1 - w, ty - 14.0), pos2(cx1, ty + 14.0));
            room = r.left() - 12.0 - cx0;
            if r.intersects(view) {
                d.hits.push((r.intersect(view), Hit::ResetPage));
            }
            let hot = st.unit(d, key(4, 0, 0), over(d, r, blocked));
            let tint = if v.reset_asking { Tint::Danger } else { Tint::Ghost };
            let ink = theme::button_face(&p, r, r.height() * 0.5, tint, hot, false, true);
            theme::glyph(&p, Glyph::Undo, pos2(r.left() + 17.0, r.center().y), 13.0, ink, d.faces.icons);
            theme::text(&p, r.left() + 30.0, r.center().y, Align::Min, label, T_SM, false, ink);
        }
        let title = theme::fit(&p, &theme::title_case(&name), T_HEADING, true, room);
        theme::text(&p, cx0, ty, Align::Min, &title, T_HEADING, true, white(FG));
        theme::fade_text(&p, cx0, ty + 30.0, &v.subtitle, T_BASE, false, white(FG_SECONDARY), l.col_w);
    }

    // The video memory card, under the head.
    if let Some(m) = &v.vram {
        let card = Rect::from_min_max(pos2(cx0, y0 + HEADER_H), pos2(cx1, y0 + HEADER_H + VRAM_H));
        if card.bottom() > view.top() && card.top() < view.bottom() {
            vram_card(&p, card, m);
        }
    }

    for (title, top, rows) in &l.sections {
        let y = y0 + top;
        if !title.is_empty() {
            theme::caps(&p, cx0 + 4.0, y + 10.0, title, white(FG_TERTIARY));
        }
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else { continue };
        let card = Rect::from_min_max(pos2(cx0, y0 + first.top), pos2(cx1, y0 + last.top + ROW_H));
        if card.bottom() > view.top() && card.top() < view.bottom() {
            theme::panel(&p, card, R_XL, white(FOG), BORDER);
        }
        for pl in rows {
            let r = Rect::from_min_size(pos2(cx0, y0 + pl.top), vec2(l.col_w, ROW_H));
            if r.bottom() > view.top() && r.top() < view.bottom() {
                row(d, st, &p, r, view, v, pl.row, pl.last, blocked);
            }
        }
    }

    // The scroll bar: shows while the mouse is over the page, always while the keyboard moves it.
    if max_scroll > 0.0 {
        let track = Rect::from_min_max(pos2(view.right() - 12.0, view.top() + 4.0), pos2(view.right() - 2.0, view.bottom() - 4.0));
        let th = (track.height() * view.height() / l.height).max(36.0);
        let near = over(d, view, None);
        let a = st.toward(d, key(5, 0, 0), if near { 0.16 } else { 0.06 }, 14.0, 0.004);
        let ty = track.top() + (track.height() - th) * (scroll / max_scroll).clamp(0.0, 1.0);
        let tr = Rect::from_min_max(pos2(track.right() - 2.0 - 6.0, ty), pos2(track.right() - 2.0, ty + th));
        base.rect_filled(tr, theme::radius(3.0), white(a));
    }
}

/// The video memory card: what the card holds now against the budget the system gives the game, a green bar (the
/// budget a mark on it), with the share of the choices waiting for the next start after it (lighter; amber when it
/// would pass the budget) or taken off it; under it, about how much each costed feature in effect takes, and what
/// is left or waiting. The bar's whole is the card's own memory (or more, if the use is more).
fn vram_card(p: &Painter, r: Rect, m: &VramView) {
    theme::panel(p, r, R_XL, white(FOG), BORDER);
    let (x0, x1) = (r.left() + ROW_PAD, r.right() - ROW_PAD);
    let gb = |mb: f32| mb / 1024.0;
    let measured = m.used_mb > 0.0 && m.budget_mb > 0.0;
    let after = (m.used_mb + m.later_mb).max(0.0);
    let past = |mb: f32| measured && mb > m.budget_mb;
    theme::text(p, x0, r.top() + 22.0, Align::Min, "Video memory", T_BASE, true, white(FG));
    let figures = if measured {
        format!("{:.1} of {:.1} GB in use", gb(m.used_mb), gb(m.budget_mb))
    } else {
        "not measured yet".to_owned()
    };
    theme::text(p, x1, r.top() + 22.0, Align::Max, &figures, T_SM, false, white(FG_SECONDARY));

    let bar = Rect::from_min_max(pos2(x0, r.top() + 40.0), pos2(x1, r.top() + 48.0));
    let whole = m.card_mb.max(m.budget_mb).max(m.used_mb).max(after).max(1.0);
    let at = |mb: f32| bar.left() + bar.width() * (mb / whole).clamp(0.0, 1.0);
    p.rect_filled(bar, theme::radius(4.0), white(SECONDARY_BG));
    if measured {
        let ink = if past(m.used_mb) { ERROR } else { SUCCESS };
        if m.later_mb > 0.0 {
            let more = Rect::from_min_max(pos2(bar.left(), bar.top()), pos2(at(after), bar.bottom()));
            p.rect_filled(more, theme::radius(4.0), col(if past(after) { WARNING } else { SUCCESS }, 0.4));
        }
        let now = Rect::from_min_max(pos2(bar.left(), bar.top()), pos2(at(m.used_mb).max(bar.left() + 8.0), bar.bottom()));
        p.rect_filled(now, theme::radius(4.0), col(ink, 1.0));
        if m.later_mb < 0.0 {
            // What the waiting choices give back: that much of the green, dimmed.
            let back = Rect::from_min_max(pos2(at(after), bar.top()), pos2(at(m.used_mb), bar.bottom()));
            p.rect_filled(back, theme::radius(0.0), col(SURFACE, 0.55));
        }
        let bx = at(m.budget_mb).round();
        p.rect_filled(Rect::from_min_max(pos2(bx - 1.0, bar.top() - 3.0), pos2(bx + 1.0, bar.bottom() + 3.0)), theme::radius(1.0), white(0.6));
    }

    let parts: Vec<String> = m.parts.iter().map(|(what, mb)| format!("{what} {:.2}", gb(*mb))).collect();
    let line = if parts.is_empty() { "No costed feature in effect".to_owned() } else { format!("\u{2248} {} GB", parts.join(" \u{00b7} ")) };
    let line = theme::fit(p, &line, T_XS, false, x1 - x0);
    theme::text(p, x0, r.top() + 66.0, Align::Min, &line, T_XS, false, white(FG_SECONDARY));

    let (status, ink) = if m.later_mb.abs() >= 1.0 {
        let sign = if m.later_mb > 0.0 { "+" } else { "\u{2212}" };
        let mut t = format!("About {sign}{:.2} GB at the next start: {}", gb(m.later_mb.abs()), m.later_what);
        if past(after) {
            t.push_str(&format!(" (past the budget by {:.1} GB)", gb(after - m.budget_mb)));
        }
        (t, if past(after) { WARNING } else { SUCCESS })
    } else if !measured {
        ("Measured once the game draws".to_owned(), [160, 160, 160])
    } else if past(m.used_mb) {
        (format!("Past the budget by {:.1} GB: the rest waits in the PC's memory", gb(m.used_mb - m.budget_mb)), ERROR)
    } else {
        (format!("{:.1} GB to spare", gb(m.budget_mb - m.used_mb)), SUCCESS)
    };
    let status = theme::fit(p, &status, T_SM, false, x1 - x0);
    theme::text(p, x0, r.top() + 86.0, Align::Min, &status, T_SM, false, col(ink, 1.0));
}

/// A row: its name and line at the left, its control at the right, a hairline under it.
#[allow(clippy::too_many_arguments)]
fn row(d: &mut Draw, st: &mut MenuState, p: &Painter, r: Rect, view: Rect, v: &MenuView, i: usize, last: bool, blocked: Option<Rect>) {
    let Some(s) = v.rows.get(i) else { return };
    let mid = r.center().y;
    let cursor = i == v.cursor;
    let kb = cursor && v.keys_used;
    let row_over = over(d, r.intersect(view), blocked);
    let clip = |x: Rect| x.intersect(view);
    d.hits.push((clip(r), Hit::Row(i)));
    let hot = st.unit(d, key(10, i, 0), row_over || (cursor && v.editing));
    let lit = hot.max(if kb { 1.0 } else { 0.0 });
    if lit > 0.0 {
        p.rect_filled(r.shrink(4.0), theme::radius(R_MD), white(0.035 * lit));
    }
    if kb {
        // The keyboard's row: a thin accent bar at its left.
        p.rect_filled(Rect::from_min_max(pos2(r.left() + 1.0, mid - 12.0), pos2(r.left() + 3.0, mid + 12.0)), theme::radius(1.0), col(ACCENT, 0.9));
    }
    if !last {
        p.rect_filled(Rect::from_min_max(pos2(r.left() + ROW_PAD, r.bottom() - 1.0), pos2(r.right() - ROW_PAD, r.bottom())), CornerRadius::ZERO, white(0.06));
    }
    let warn = s.fixed;
    let warn_ink = col(WARNING, 1.0);
    // The value slides in from the side it changed to.
    let (vt, vdir) = match st.value_anim {
        Some((row, t, dir)) if row == i => {
            let vt = theme::ease_out(((d.now - t) / VALUE_TIME) as f32);
            if vt < 1.0 {
                d.moving = true;
            }
            (vt, dir)
        }
        _ => (1.0, 0.0),
    };
    let vshift = (1.0 - vt) * 10.0 * vdir;
    let at = (s.index as usize).saturating_sub(1);

    let right = r.right() - ROW_PAD;
    let mut left;
    match control_of(p, s) {
        Control::Switch(on) => {
            let sr = Rect::from_min_max(pos2(right - 34.0, mid - 10.0), pos2(right, mid + 10.0));
            let knob = st.toward(d, key(11, i, 0), if on { 1.0 } else { 0.0 }, 18.0, 0.004);
            if !warn {
                d.hits.push((clip(sr.expand(4.0)), Hit::Toggle(i)));
            }
            theme::switch(p, sr, knob, hot, warn);
            if kb {
                theme::focus_ring(p, sr, sr.height() * 0.5, 1.0);
            }
            left = sr.left();
        }
        Control::Segments => {
            let ws: Vec<f32> = s.choices.iter().map(|l| theme::measure(p, l, T_SM, false) + 22.0).collect();
            let total: f32 = ws.iter().sum::<f32>() + 4.0;
            let box_r = Rect::from_min_max(pos2(right - total, mid - 15.0), pos2(right, mid + 15.0));
            p.rect_filled(box_r, theme::radius(R_ROW), white(SECONDARY_BG));
            let mut xs = Vec::with_capacity(ws.len());
            let mut x = box_r.left() + 2.0;
            for w in &ws {
                xs.push(x);
                x += w;
            }
            let at = at.min(ws.len().saturating_sub(1));
            let sx = st.toward(d, key(12, i, 0), xs[at], 22.0, 0.3);
            let sw = st.toward(d, key(13, i, 0), ws[at], 22.0, 0.3);
            let pill = Rect::from_min_max(pos2(sx, box_r.top() + 2.0), pos2(sx + sw, box_r.bottom() - 2.0));
            theme::shadow(p, pill, R_MD, 1.0, 3.0, 0.25);
            p.rect_filled(pill, theme::radius(R_MD), white(ACTIVE + 0.02));
            if warn {
                p.rect_stroke(pill, theme::radius(R_MD), Stroke::new(1.0, col(WARNING, 0.6)), StrokeKind::Inside);
            }
            for (j, label) in s.choices.iter().enumerate() {
                let sr = Rect::from_min_size(pos2(xs[j], box_r.top() + 2.0), vec2(ws[j], box_r.height() - 4.0));
                if !warn && j != at {
                    d.hits.push((clip(sr), Hit::Choose(i, j)));
                }
                let seg_hot = st.unit(d, key(14, i, j), !warn && j != at && over(d, sr, blocked));
                let a = if j == at { FG } else { 0.6 + 0.35 * seg_hot };
                let ink = if j == at && warn { warn_ink } else { white(a) };
                theme::text(p, sr.center().x, sr.center().y, Align::Center, label, T_SM, false, ink);
            }
            if kb {
                theme::focus_ring(p, box_r, R_ROW, 1.0);
            }
            left = box_r.left();
        }
        Control::Slider => {
            let n = s.choices.len().max(2);
            let tw = 150.0;
            let track = Rect::from_min_max(pos2(right - tw - 7.0, mid - 2.0), pos2(right - 7.0, mid + 2.0));
            let stop_x = |j: f32| track.left() + track.width() * j / (n - 1) as f32;
            let kx = st.toward(d, key(15, i, 0), at as f32, 20.0, 0.002);
            let area = Rect::from_min_max(pos2(track.left() - 9.0, mid - 14.0), pos2(track.right() + 9.0, mid + 14.0));
            if !warn {
                // The track's place under the mouse, in thousandths, as it is pressed (the caller picks the stop).
                let steps = 40usize;
                for k in 0..steps {
                    let a = track.left() + track.width() * k as f32 / steps as f32;
                    let b = track.left() + track.width() * (k + 1) as f32 / steps as f32;
                    let x0 = if k == 0 { area.left() } else { a };
                    let x1 = if k + 1 == steps { area.right() } else { b };
                    let f = ((a + b) * 0.5 - track.left()) / track.width();
                    d.hits.push((clip(Rect::from_min_max(pos2(x0, area.top()), pos2(x1, area.bottom()))), Hit::Slide(i, (f.clamp(0.0, 1.0) * 1000.0) as u32)));
                }
            }
            let s_hot = st.unit(d, key(16, i, 0), !warn && over(d, area, blocked));
            let accent = if warn { WARNING } else { ACCENT };
            p.rect_filled(track, theme::radius(2.0), white(0.14));
            let kxp = stop_x(kx);
            p.rect_filled(Rect::from_min_max(track.min, pos2(kxp, track.bottom())), theme::radius(2.0), col(accent, 1.0));
            if n <= 24 {
                for j in 0..n {
                    let x = stop_x(j as f32);
                    p.circle_filled(pos2(x, mid), 1.6, if x <= kxp + 0.5 { white(0.55) } else { white(0.30) });
                }
            }
            let kr = 7.0 + s_hot;
            p.circle_filled(pos2(kxp, mid + 0.8), kr + 0.6, Color32::from_black_alpha(60));
            if s_hot > 0.0 {
                p.circle_filled(pos2(kxp, mid), kr + 5.0 * s_hot, col(accent, 0.16 * s_hot));
            }
            p.circle_filled(pos2(kxp, mid), kr, white(1.0));
            if kb {
                theme::focus_ring(p, area.shrink2(vec2(2.0, 4.0)), 10.0, 1.0);
            }
            // The value beside the track, short: a long default text ("Default (the launcher's value ...)") is
            // "Default", anything else too long is cut; the row's name keeps the rest of the row.
            let full = s.choices.get(at).map_or(s.value.as_str(), String::as_str);
            let room = 96.0;
            let value = if theme::measure(p, full, T_SM, false) <= room {
                full.to_owned()
            } else if full.starts_with("Default") {
                "Default".to_owned()
            } else {
                theme::fit(p, full, T_SM, false, room)
            };
            let value = value.as_str();
            let vw = theme::measure(p, value, T_SM, false);
            let vx = track.left() - 18.0;
            let ink = if warn { warn_ink } else { white(FG_SECONDARY * (0.4 + 0.6 * vt)) };
            theme::text(p, vx + vshift, mid, Align::Max, value, T_SM, false, ink);
            left = vx - vw;
        }
        Control::Select => {
            let tr = select_rect(p, s, right, mid);
            let open = cursor && v.editing;
            if !warn {
                d.hits.push((clip(tr), Hit::Open(i)));
            }
            let t_hot = st.unit(d, key(17, i, 0), !warn && (over(d, tr, blocked) || open));
            p.rect_filled(tr, theme::radius(R_ROW), white(HOVER * t_hot));
            let ring = if open { col(ACCENT_INK, 0.76) } else if warn { col(WARNING, 0.5) } else { white(BORDER) };
            p.rect_stroke(tr, theme::radius(R_ROW), Stroke::new(1.0, ring), StrokeKind::Inside);
            let shown_value = if open { s.choices.get(at).cloned().unwrap_or_else(|| s.value.clone()) } else { s.value.clone() };
            let text = theme::fit(p, &shown_value, T_SM, false, tr.width() - 12.0 - 34.0);
            let ink = if warn { warn_ink } else { white(FG * (0.4 + 0.6 * vt)) };
            let tp = p.with_clip_rect(tr.shrink(1.0).intersect(p.clip_rect()));
            theme::text(&tp, tr.left() + 12.0 + vshift, mid, Align::Min, &text, T_SM, false, ink);
            theme::glyph(p, Glyph::ChevronDown, pos2(tr.right() - 17.0, mid + 0.5), 12.0, white(FG_TERTIARY + 0.2 * hot), d.faces.icons);
            if kb && !open {
                theme::focus_ring(p, tr, R_ROW, 1.0);
            }
            left = tr.left();
        }
        Control::Button => {
            let label = if s.value.is_empty() { "Change".to_owned() } else { s.value.clone() };
            let label = theme::fit(p, &label, T_SM, false, 220.0);
            let w = theme::measure(p, &label, T_SM, false) + 28.0;
            let br = Rect::from_min_max(pos2(right - w, mid - 16.0), pos2(right, mid + 16.0));
            if !warn {
                d.hits.push((clip(br), Hit::Toggle(i)));
            }
            let b_hot = st.unit(d, key(18, i, 0), !warn && over(d, br, blocked));
            let ink = theme::button_face(p, br, R_ROW, Tint::Secondary, b_hot, false, !warn);
            theme::text(p, br.center().x, br.center().y, Align::Center, &label, T_SM, false, ink);
            if kb {
                theme::focus_ring(p, br, R_ROW, 1.0);
            }
            left = br.left();
        }
        Control::Text => {
            let text = theme::fit(p, &s.value, T_SM, false, 200.0);
            let ink = if warn { warn_ink } else { white(FG_SECONDARY) };
            let vr = theme::text(p, right, mid, Align::Max, &text, T_SM, false, ink);
            left = vr.left();
        }
    }

    // Undo: a ghost button on a changed row under the mouse.
    let can_default = !s.default && !warn && !s.choices.is_empty() && !matches!(s.kind, Kind::Action);
    if can_default {
        let ur = Rect::from_min_max(pos2(left - 10.0 - 28.0, mid - 14.0), pos2(left - 10.0, mid + 14.0));
        let show = st.unit(d, key(19, i, 0), row_over);
        if show > 0.01 {
            d.hits.push((clip(ur), Hit::ResetRow(i)));
            let u_hot = st.unit(d, key(20, i, 0), over(d, ur, blocked));
            let mut up = p.clone();
            up.multiply_opacity(show);
            let ink = theme::button_face(&up, ur, R_MD, Tint::Ghost, u_hot, false, true);
            theme::glyph(&up, Glyph::Undo, ur.center(), 14.0, ink, d.faces.icons);
        }
        left = left.min(ur.left());
    }

    // The name and its line.
    let lx = r.left() + ROW_PAD;
    let room = left - 20.0 - lx;
    theme::fade_text(p, lx, mid - 9.0, &s.label, T_BASE, false, white(0.94), room);
    let (sub, sub_ink) = if warn {
        (first_sentence(&s.about), col(WARNING, 0.95))
    } else {
        (first_sentence(&s.about), white(FG_TERTIARY))
    };
    theme::fade_text(p, lx, mid + 11.0, sub, T_SM, false, sub_ink, room);
}

/// The open list of a select's values: its row's name, the values, a check at the one chosen; the entry the keyboard
/// is on lit.
fn list(d: &mut Draw, st: &mut MenuState, base: &Painter, v: &MenuView, i: usize, rect: Rect, _anchor: Rect) {
    let Some(s) = v.rows.get(i) else { return };
    let at = (s.index as usize).saturating_sub(1);
    let pad = 4.0;
    let title_h = 26.0;
    let n = s.choices.len();
    let list_h = n as f32 * MENU_ITEM;
    let inner = Rect::from_min_max(pos2(rect.left() + pad, rect.top() + pad + title_h), pos2(rect.right() - pad, rect.bottom() - pad));
    let max_scroll = (list_h - inner.height()).max(0.0);
    if d.wheel != 0.0 && over(d, rect, None) {
        st.list_scroll = (st.list_scroll - d.wheel * MENU_ITEM * 3.0).clamp(0.0, max_scroll);
    } else if v.keys_used {
        // The keyboard's entry in view.
        let ey = at as f32 * MENU_ITEM;
        if ey < st.list_scroll {
            st.list_scroll = ey;
        } else if ey + MENU_ITEM > st.list_scroll + inner.height() {
            st.list_scroll = ey + MENU_ITEM - inner.height();
        }
    }
    st.list_scroll = st.list_scroll.clamp(0.0, max_scroll);
    let scroll = st.toward(d, key(30, i, 0), st.list_scroll, 18.0, 0.3);
    let p = base.clone();
    d.hits.push((rect, Hit::Panel));
    theme::shadow(&p, rect, R_XL, 8.0, 24.0, 0.45);
    theme::panel(&p, rect, R_XL, col(MENU, 1.0), BORDER);
    theme::text(&p, rect.left() + pad + 8.0, rect.top() + pad + title_h * 0.5, Align::Min, &theme::fit(&p, &s.label, T_SM, false, rect.width() - 24.0), T_SM, false, white(FG_TERTIARY));
    let lp = p.with_clip_rect(inner);
    let right = inner.right() - if max_scroll > 0.0 { 6.0 } else { 0.0 };
    for (j, label) in s.choices.iter().enumerate() {
        let ey = inner.top() + j as f32 * MENU_ITEM - scroll;
        let er = Rect::from_min_max(pos2(inner.left(), ey), pos2(right, ey + MENU_ITEM));
        let vis = er.intersect(inner);
        if vis.height() < 2.0 {
            continue;
        }
        d.hits.push((vis, Hit::Choose(i, j)));
        let e_hot = st.unit(d, key(31, i, j), over(d, vis, None));
        let e_hot = if j == at && v.keys_used { e_hot.max(1.0) } else { e_hot };
        if e_hot > 0.0 {
            lp.rect_filled(er, theme::radius(R_MD), white(HOVER * e_hot));
        }
        if j == at && v.keys_used {
            theme::focus_ring(&lp, er.shrink(2.5), R_MD - 2.0, 1.0);
        }
        let mid = er.center().y;
        let text = theme::fit(&lp, label, T_SM, false, er.width() - 16.0 - 30.0);
        theme::text(&lp, er.left() + 8.0, mid, Align::Min, &text, T_SM, false, white(FG));
        if j == at {
            theme::glyph(&lp, Glyph::Check, pos2(er.right() - 15.0, mid), 13.0, white(FG), d.faces.icons);
        }
    }
    if max_scroll > 0.0 {
        let th = (inner.height() * inner.height() / list_h).max(24.0);
        let ty = inner.top() + (inner.height() - th) * (scroll / max_scroll);
        p.rect_filled(Rect::from_min_max(pos2(rect.right() - 7.0, ty), pos2(rect.right() - 3.0, ty + th)), theme::radius(2.0), white(0.18));
    }
}

/// The foot: what the row under the mouse (else the keyboard's) does, when a change takes effect or the note, and
/// the keys.
fn footer(d: &mut Draw, p: &Painter, foot: Rect, v: &MenuView, keys: &Keys) {
    p.rect_filled(Rect::from_min_max(pos2(foot.left() + 1.0, foot.top()), pos2(foot.right() - 1.0, foot.top() + 1.0)), CornerRadius::ZERO, white(0.07));
    let x0 = foot.left() + PAD_X;
    let x1 = foot.right() - PAD_X;
    let w = x1 - x0;
    // The row under the mouse, else the cursor's.
    let hovered = d
        .pointer
        .and_then(|q| d.hits.iter().rev().find(|(r, _)| r.contains(q)).map(|h| h.1))
        .and_then(|h| match h {
            Hit::Row(i) | Hit::Choose(i, _) | Hit::Open(i) | Hit::Toggle(i) | Hit::ResetRow(i) | Hit::Slide(i, _) => Some(i),
            _ => None,
        });
    let i = hovered.unwrap_or(v.cursor);
    let about = if hovered.is_some() && hovered != Some(v.cursor) {
        v.rows.get(i).map_or("", |r| r.about.as_str()).to_owned()
    } else if v.about.is_empty() {
        v.rows.get(i).map_or("", |r| r.about.as_str()).to_owned()
    } else {
        v.about.clone()
    };
    let lines = keys.about_lines.clamp(1, 3) as usize;
    let g = theme::wrapped(p, &about, T_SM, white(FG_SECONDARY), w, ABOUT_LINE, lines);
    p.galley(pos2(x0, foot.top() + 14.0), g, white(FG_SECONDARY));
    // When a change takes effect (the cursor's row), or the note.
    let (line, tone) = if !v.note.is_empty() {
        (v.note.as_str(), Tone::Now)
    } else if hovered.is_none() || hovered == Some(v.cursor) {
        (v.effect.as_str(), v.effect_tone)
    } else {
        ("", Tone::Dim)
    };
    if !line.is_empty() {
        let ink = match tone {
            Tone::Now => col(SUCCESS, 0.95),
            Tone::Later => col(ACCENT_INK, 0.95),
            Tone::Fixed => col(WARNING, 0.95),
            Tone::Dim => white(FG_TERTIARY),
        };
        let ly = foot.top() + 14.0 + lines as f32 * ABOUT_LINE + 10.0;
        theme::fade_text(p, x0, ly, line, T_SM, false, ink, w);
    }
    // The keys, along the bottom.
    let mid = foot.bottom() - 20.0;
    let mut x = x0;
    for h in &keys.hints {
        let mut need = 0.0;
        for k in &h.keys {
            need += theme::key_cap(p, 0.0, mid, k, white(FG), true) + 4.0;
        }
        need += theme::measure(p, &h.text, T_XS, false) + 16.0;
        if x + need > x1 {
            break;
        }
        for k in &h.keys {
            x += theme::key_cap(p, x, mid, k, white(FG_SECONDARY), false) + 4.0;
        }
        let r = theme::text(p, x + 2.0, mid, Align::Min, &h.text, T_XS, false, white(FG_TERTIARY));
        x = r.right() + 16.0;
    }
}
