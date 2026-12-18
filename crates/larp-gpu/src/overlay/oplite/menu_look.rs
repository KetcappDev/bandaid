// The oplite look of the F10 menu and of the panel at the top.
//! The settings menu (F10) and the top's panel (the pipelines' progress)
//! drawn in the oplite look: smooth text in a Windows font
//! ([`super::smooth`]; semibold for the title, the tabs and the page's
//! header), rounded inner shapes, an accent bar before the title and the
//! page's header, the tabs as pills, values in pills, the selected
//! setting's description on a card, all in the menu's colours
//! ([`super::set_theme`]).
//!
//! Port: the oplite menu builds its panel with bands of its own: a header,
//! a row of tabs, a page's section, card rows. The layer's menu
//! (`larp_hle`'s classic panel) builds a title row with the tabs in it, the
//! page's line, the settings, and the description's lines between the last
//! two rules; [`adapt`] reads that panel into the oplite bands, so the menu
//! keeps its rows and its input and only the drawing is the oplite.

use super::draw::{Canvas, Face, mix};
use super::{Painted, accent, picture_under, shade, tone};
use crate::overlay::{Band, Panel, Span, Tone};

/// What a row is, as the oplite bands have it (the ones the layer's [`Band`] has, and the oplite
/// own).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Kind {
    Plain,
    /// The panel's title row.
    Title,
    /// A row of tab names, a filled pill under the one `width` columns from `column`.
    Tabs { column: u16, width: u16 },
    Selected,
    Rule,
    /// A page's header: a short bar in the accent before it, its first span in the heavier face.
    Section,
    /// A row on a card: a run of them shares one rounded card behind.
    Card,
    Head,
    Bars,
    Meter { parts: Vec<(u16, [u8; 3])>, mark: Option<u16>, thick: u8 },
}

pub(super) struct Line {
    pub(super) kind: Kind,
    pub(super) spans: Vec<Span>,
}

/// A panel in the oplite bands: rows of spans on a grid `columns` characters
/// wide.
pub(super) struct Sheet {
    pub(super) columns: u16,
    pub(super) lines: Vec<Line>,
}

/// The panels' grid, in units (a unit is the drawing's scale in pixels):
/// a column's width, rows' heights and the margin around them.
const CELL_W: u32 = 12;
const ROW_H: u32 = 26;
const TITLE_H: u32 = 46;
const TABS_H: u32 = 38;
const RULE_H: u32 = 12;
const MARGIN: u32 = 20;

/// The units a text's box takes at size 1 (the pixel font's, so rows keep
/// their heights).
const TEXT_H: f32 = 18.0;

/// Between the top's panel and the output's top edge, units.
pub(super) const TOP_INSET: f32 = 16.0;

fn row_height(kind: &Kind) -> u32 {
    match kind {
        Kind::Title => TITLE_H,
        Kind::Rule => RULE_H,
        Kind::Tabs { .. } => TABS_H,
        Kind::Bars | Kind::Head => 2 * ROW_H,
        Kind::Meter { thick, .. } => u32::from(*thick) + 3,
        Kind::Plain | Kind::Selected | Kind::Section | Kind::Card => ROW_H,
    }
}

/// Where the first row starts before scaling: a title row against the
/// border, any other a margin below it.
fn top(sheet: &Sheet) -> u32 {
    if sheet.lines.first().is_some_and(|l| l.kind == Kind::Title) { 1 } else { MARGIN }
}

/// The panel's size in units.
fn size(sheet: &Sheet) -> (u32, u32) {
    let width = 2 * MARGIN + u32::from(sheet.columns) * CELL_W;
    let height = top(sheet) + MARGIN + sheet.lines.iter().map(|l| row_height(&l.kind)).sum::<u32>();
    (width, height)
}

/// The units of a grid column's left edge.
fn column(c: u16) -> f32 {
    (MARGIN + u32::from(c) * CELL_W) as f32
}

/// Port: `panel` (the layer's bands) in the oplite. For the menu (`menu`), its title row's tabs (the spans after the
/// title; the one in brackets is the page shown) become a row of tabs under the title, the page's line under them its
/// section (headed by the page's name), and the rows between the last two rules (the selected setting's description,
/// when a change takes effect, the note) a card headed by the selected setting's name. Any other panel keeps its rows.
pub(super) fn adapt(panel: &Panel, menu: bool) -> Sheet {
    let rules: Vec<usize> = panel.rows.iter().enumerate().filter(|(_, r)| r.band == Band::Rule).map(|(i, _)| i).collect();
    let card = (menu && rules.len() >= 3).then(|| (rules[rules.len() - 2], rules[rules.len() - 1]));
    let selected = panel
        .rows
        .iter()
        .find(|r| r.band == Band::Selected)
        .and_then(|r| r.spans.first())
        .map(|s| s.text.trim().to_owned())
        .filter(|t| !t.is_empty());
    let is_tab = |s: &Span| {
        let t = s.text.trim();
        t.starts_with('[') && t.ends_with(']')
    };
    let mut lines = Vec::with_capacity(panel.rows.len() + 3);
    let mut page: Option<String> = None;
    for (i, row) in panel.rows.iter().enumerate() {
        let kind = match &row.band {
            Band::Title => {
                let tabs = menu && row.spans.iter().skip(1).any(is_tab);
                if !tabs {
                    lines.push(Line { kind: Kind::Title, spans: row.spans.clone() });
                    continue;
                }
                lines.push(Line { kind: Kind::Title, spans: row.spans.iter().take(1).cloned().collect() });
                let (mut at, mut active) = (1u16, (0u16, 0u16));
                let mut spans = Vec::new();
                for s in row.spans.iter().skip(1) {
                    let name = s.text.trim().trim_start_matches('[').trim_end_matches(']').trim();
                    let text = format!(" {name} ");
                    let width = larp_core::i18n::display_width(&text) as u16;
                    let lit = is_tab(s);
                    if lit {
                        active = (at, width);
                        page = Some(name.to_owned());
                    }
                    spans.push(Span { column: at, text, tone: if lit { Tone::Rgb([255, 255, 255]) } else { Tone::Dim } });
                    at += width;
                }
                lines.push(Line { kind: Kind::Tabs { column: active.0, width: active.1 }, spans });
                continue;
            }
            // The page's line, between the title and the first rule: its section, headed by the page's name.
            Band::Plain if menu && i == 1 && rules.first() == Some(&2) => {
                let mut spans = Vec::with_capacity(row.spans.len() + 1);
                let mut next = 2u16;
                if let Some(name) = &page {
                    spans.push(Span { column: 2, text: name.clone(), tone: Tone::Heading });
                    next = 2 + larp_core::i18n::display_width(name) as u16 + 2;
                }
                for (n, s) in row.spans.iter().enumerate() {
                    // The page's words after its name; the count keeps its column.
                    let column = if n == 0 { next.max(s.column) } else { s.column };
                    spans.push(Span { column, text: s.text.clone(), tone: s.tone });
                }
                lines.push(Line { kind: Kind::Section, spans });
                continue;
            }
            Band::Plain if card.is_some_and(|(from, to)| i > from && i < to) => {
                if card.is_some_and(|(from, _)| i == from + 1)
                    && let Some(name) = &selected
                {
                    lines.push(Line { kind: Kind::Card, spans: vec![Span { column: 1, text: name.clone(), tone: Tone::Heading }] });
                }
                Kind::Card
            }
            Band::Plain => Kind::Plain,
            Band::Selected => Kind::Selected,
            Band::Rule => Kind::Rule,
            Band::Head => Kind::Head,
            Band::Bars(_) => Kind::Bars,
            Band::Meter { parts, mark, thick } => Kind::Meter { parts: parts.clone(), mark: *mark, thick: *thick },
        };
        lines.push(Line { kind, spans: row.spans.clone() });
    }
    Sheet { columns: panel.columns, lines }
}

/// `sheet` drawn at `scale` pixels a unit.
pub(super) fn paint(sheet: &Sheet, scale: f32) -> Painted {
    let (w, h) = size(sheet);
    let (w, h) = (w as f32, h as f32);
    let ground = shade(0);
    let mut c = Canvas::new(w, h, scale, ground);
    // Our own plate as the ground, no square rim (the corners are rounded, `super::with_alpha`).
    super::plate_under(&mut c.pixels, c.width, c.height);
    picture_under(&mut c.pixels, c.width, c.height);
    // (A pixel in units: the rows' own thin lines below still use it.)
    let edge = 1.0 / scale;
    let accent = accent();
    let pill = mix(accent, ground, 0.78);
    let inner = MARGIN as f32 / 2.0;
    let mut y = top(sheet) as f32;
    for (i, row) in sheet.lines.iter().enumerate() {
        let rh = row_height(&row.kind) as f32;
        // A card behind a run of card rows, drawn at its first.
        if row.kind == Kind::Card && (i == 0 || sheet.lines[i - 1].kind != Kind::Card) {
            let run: f32 = sheet.lines[i..]
                .iter()
                .take_while(|r| r.kind == Kind::Card)
                .map(|r| row_height(&r.kind) as f32)
                .sum();
            c.round_rect(inner, y + 2.0, w - 2.0 * inner, run - 4.0, 8.0, shade(9));
        }
        match &row.kind {
            Kind::Title => {
                c.rect(edge, y, w - 2.0 * edge, rh, shade(7));
                c.rect(edge, y + rh - edge, w - 2.0 * edge, edge, shade(18));
                c.round_rect(MARGIN as f32, y + 14.0, 4.0, rh - 28.0, 2.0, accent);
            }
            Kind::Tabs { column: at, width } => {
                let (x, bw) = (column(*at), f32::from(*width) * CELL_W as f32);
                c.round_rect(x, y + 6.0, bw, rh - 12.0, (rh - 12.0) / 2.0, accent);
            }
            Kind::Selected => {
                c.round_rect(inner, y + 1.0, w - 2.0 * inner, rh - 2.0, 7.0, shade(20));
                c.round_rect(inner + 4.0, y + 6.0, 3.0, rh - 12.0, 1.5, accent);
            }
            Kind::Rule => c.rect(MARGIN as f32, y + rh / 2.0, w - 2.0 * MARGIN as f32, 1.0, shade(18)),
            Kind::Section => c.round_rect(MARGIN as f32, y + 5.0, 3.0, rh - 10.0, 1.5, accent),
            Kind::Meter { parts, mark, thick } => {
                // A rounded bar across the row: its parts from the left, a
                // light mark at `mark`.
                let (x, bw, bh) = (MARGIN as f32, w - 2.0 * MARGIN as f32, f32::from(*thick).max(4.0));
                let parts: Vec<(f32, [u8; 3])> = parts.iter().map(|&(len, c)| (f32::from(len) / f32::from(u16::MAX), c)).collect();
                c.segments(x, y + (rh - bh) / 2.0, bw, bh, &parts, shade(24));
                if let Some(mark) = mark {
                    c.rect(x + bw * f32::from(*mark) / f32::from(u16::MAX) - 1.0, y, 2.0, rh, tone(Tone::Heading));
                }
            }
            Kind::Plain | Kind::Card | Kind::Head | Kind::Bars => {}
        }
        if matches!(row.kind, Kind::Rule | Kind::Bars | Kind::Meter { .. }) {
            y += rh;
            continue;
        }
        for (n, span) in row.spans.iter().enumerate() {
            let (face, size) = match (&row.kind, n) {
                (Kind::Title, 0) => (Face::Strong, 1.1),
                (Kind::Title | Kind::Tabs { .. }, _) => (Face::Strong, 1.0),
                (Kind::Section, 0) => (Face::Strong, 1.05),
                _ if span.tone == Tone::Dim => (Face::Text, 0.92),
                _ => (Face::Text, 1.0),
            };
            let text = span.text.trim();
            if text.is_empty() {
                continue;
            }
            let colour = tone(span.tone);
            let ty = y + (rh - TEXT_H * size) / 2.0;
            // Tabs: the text in the middle of its grid columns.
            if matches!(row.kind, Kind::Tabs { .. }) {
                let room = span.text.chars().count() as f32 * CELL_W as f32;
                let tw = c.width(face, size, text);
                c.write(face, column(span.column) + (room - tw) / 2.0, ty, size, text, colour);
                continue;
            }
            // Cut before the next span of the row, or the panel's edge.
            let x = column(span.column);
            let next = row.spans.iter().map(|s| s.column).filter(|&s| s > span.column).min().map_or(w - MARGIN as f32, |s| column(s) - 10.0);
            let text = c.fit(face, size, text, next - x);
            let tw = c.width(face, size, &text);
            if span.tone == Tone::Value && matches!(row.kind, Kind::Plain | Kind::Selected) {
                c.round_rect(x - 7.0, y + 3.0, tw + 14.0, rh - 6.0, (rh - 6.0) / 2.0, pill);
            }
            c.write(face, x, ty, size, &text, colour);
        }
        y += rh;
    }
    c.picture()
}

/// The menu's panel for an output `width` x `height`: 1.25 units a pixel at
/// 1440 rows and in step with them (at least 1), in eighths; smaller until
/// it fits. `None` if it does not fit at a half.
pub(super) fn scale(sheet: &Sheet, width: u32, height: u32) -> Option<f32> {
    let (w, h) = size(sheet);
    // By the screen's scale, `super::screen_scale`.
    let mut s = super::screen_scale(width, height, 1.25);
    while s >= 0.5 && (w as f32 * s > width as f32 || h as f32 * s > height as f32) {
        s -= 0.125;
    }
    (s >= 0.5).then_some(s)
}

/// The top's panel for an output `width` x `height`: a unit a pixel at
/// 1440 rows and in step with them, in eighths; smaller until it and its
/// inset fit.
pub(super) fn top_scale(sheet: &Sheet, width: u32, height: u32) -> Option<f32> {
    let (w, h) = size(sheet);
    // By the screen's scale, `super::screen_scale`.
    let mut s = super::screen_scale(width, height, 1.0);
    while s >= 0.5 && ((w + 32) as f32 * s > width as f32 || (h + 32) as f32 * s > height as f32) {
        s -= 0.125;
    }
    (s >= 0.5).then_some(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::Row;

    fn span(column: u16, text: &str, tone: Tone) -> Span {
        Span { column, text: text.into(), tone }
    }

    /// The classic menu's shape: title with tabs, the page's line, a rule, settings, a rule, the description, a
    /// rule, the hints.
    fn classic() -> Panel {
        let row = |band, spans| Row { band, spans };
        Panel {
            columns: 76,
            rows: vec![
                row(Band::Title, vec![span(1, "Settings", Tone::Heading), span(50, "[Picture]", Tone::Value), span(61, " Controls ", Tone::Dim)]),
                row(Band::Plain, vec![span(1, "Read in the title's code.", Tone::Dim), span(66, "1/9", Tone::Dim)]),
                row(Band::Rule, Vec::new()),
                row(Band::Selected, vec![span(2, "Upscaler", Tone::Heading), span(34, "dlss", Tone::Value)]),
                row(Band::Plain, vec![span(2, "Quality", Tone::Text), span(34, "default", Tone::Value)]),
                row(Band::Rule, Vec::new()),
                row(Band::Plain, vec![span(1, "Which upscaler makes the picture.", Tone::Text)]),
                row(Band::Plain, vec![span(1, "At once.", Tone::Now)]),
                row(Band::Rule, Vec::new()),
                row(Band::Plain, vec![span(1, "Up/Down move", Tone::Dim)]),
            ],
        }
    }

    #[test]
    fn the_classic_menu_reads_into_op_lites_bands() {
        let sheet = adapt(&classic(), true);
        let kinds: Vec<&Kind> = sheet.lines.iter().map(|l| &l.kind).collect();
        assert_eq!(kinds[0], &Kind::Title);
        assert!(matches!(kinds[1], Kind::Tabs { column: 1, .. }));
        assert_eq!(kinds[2], &Kind::Section);
        assert_eq!(sheet.lines[2].spans[0].text, "Picture");
        // The card: the selected setting's name, then the two lines.
        let cards: Vec<&Line> = sheet.lines.iter().filter(|l| l.kind == Kind::Card).collect();
        assert_eq!(cards.len(), 3);
        assert_eq!(cards[0].spans[0].text, "Upscaler");
        assert_eq!(sheet.lines.last().map(|l| &l.kind), Some(&Kind::Plain));
    }

    #[test]
    fn the_scale_follows_the_output_and_fits() {
        let sheet = adapt(&classic(), true);
        assert_eq!(scale(&sheet, 1920, 1080), Some(1.0));
        assert_eq!(scale(&sheet, 2560, 1440), Some(1.25));
        assert_eq!(scale(&sheet, 100, 100), None);
    }
}
