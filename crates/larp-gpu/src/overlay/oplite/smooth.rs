// Smooth text in a Windows font for the oplite panels. (Port: the characters each font is made with run on past
// ASCII through Latin-1 and Latin Extended-A, for the menu's translated labels.)
//! Smooth text for the oplite panels: a Windows font (Segoe UI Variable,
//! else Segoe UI, else Arial; semibold for figures and titles) drawn by GDI
//! with grayscale anti-aliasing into coverage bitmaps, once per face and
//! pixel size, on the thread that asks (the panels' own painters).
//!
//! A font holds every character of [`charset`], each glyph's advance, and
//! the font's kerning pairs. Glyphs are laid on a baseline; a character the
//! font does not have is drawn as `?` and noted ([`Font::missing`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use windows::Win32::Foundation::{COLORREF, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::core::PCWSTR;

/// Which of the two faces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Face {
    /// Labels and text.
    Text,
    /// Figures and titles: semibold.
    Strong,
}

/// The faces tried, in order, for each: the first the system has is used.
fn candidates(face: Face) -> (&'static [&'static str], i32) {
    match face {
        Face::Text => (&["Segoe UI Variable Text", "Segoe UI", "Arial"], 400),
        Face::Strong => (&["Segoe UI Variable Display", "Segoe UI", "Arial"], 600),
    }
}

/// The characters every font is made with: printable ASCII, then Latin-1 and Latin Extended-A (the middle dot and
/// the degree sign the performance panel uses are among them).
fn charset() -> impl Iterator<Item = char> {
    (0x20u8..0x7F).map(char::from).chain('\u{A0}'..='\u{17F}')
}

/// A glyph's coverage (0 to 255) in a box `left` pixels from the pen and
/// `top` pixels from the baseline (negative: above), and the pen's advance.
struct Glyph {
    advance: i32,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    cover: Vec<u8>,
}

pub(crate) struct Font {
    glyphs: HashMap<char, Glyph>,
    kerning: HashMap<(u16, u16), i32>,
    /// The face GDI gave, and the characters of [`charset`] it lacks.
    #[allow(dead_code)]
    pub(crate) face: String,
    #[allow(dead_code)]
    pub(crate) missing: Vec<char>,
}

thread_local! {
    static FONTS: RefCell<HashMap<(Face, u32), Rc<Font>>> = RefCell::new(HashMap::new());
}

/// Fonts kept per thread before the cache starts over (sizes follow the
/// panel's scale, which changes only with the output or its DPI).
const KEPT: usize = 48;

/// `face` at `px` pixels to the em, made the first time it is asked for on
/// this thread.
pub(crate) fn font(face: Face, px: u32) -> Rc<Font> {
    let px = px.clamp(4, 400);
    FONTS.with(|fonts| {
        let mut fonts = fonts.borrow_mut();
        if let Some(f) = fonts.get(&(face, px)) {
            return f.clone();
        }
        if fonts.len() >= KEPT {
            fonts.clear();
        }
        let f = Rc::new(make(face, px));
        fonts.insert((face, px), f.clone());
        f
    })
}

impl Font {
    fn glyph(&self, c: char) -> Option<&Glyph> {
        self.glyphs.get(&c).or_else(|| self.glyphs.get(&'?'))
    }

    fn kern(&self, a: char, b: char) -> i32 {
        match (u16::try_from(a as u32), u16::try_from(b as u32)) {
            (Ok(a), Ok(b)) => self.kerning.get(&(a, b)).copied().unwrap_or(0),
            _ => 0,
        }
    }

    /// The pen's moves through `text`, in pixels: the offset of each
    /// character and the width of all of it.
    pub(crate) fn layout(&self, text: &str) -> (Vec<(char, i32)>, i32) {
        let mut pen = 0i32;
        let mut before: Option<char> = None;
        let mut out = Vec::with_capacity(text.len());
        for c in text.chars() {
            if let Some(b) = before {
                pen += self.kern(b, c);
            }
            out.push((c, pen));
            pen += self.glyph(c).map_or(0, |g| g.advance);
            before = Some(c);
        }
        (out, pen)
    }

    /// `text`'s width in pixels.
    pub(crate) fn width(&self, text: &str) -> i32 {
        self.layout(text).1
    }

    /// Calls `put(x, y, cover)` for each pixel `text` covers, the pen
    /// starting at `(x, baseline)`.
    pub(crate) fn draw(&self, text: &str, x: i32, baseline: i32, mut put: impl FnMut(i32, i32, u8)) {
        for (c, at) in self.layout(text).0 {
            let Some(g) = self.glyph(c) else { continue };
            for gy in 0..g.height {
                for gx in 0..g.width {
                    let cover = g.cover[(gy * g.width + gx) as usize];
                    if cover > 0 {
                        put(x + at + g.left + gx as i32, baseline + g.top + gy as i32, cover);
                    }
                }
            }
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Draws the font's glyphs with GDI into a bitmap of its own, white on
/// black with grayscale anti-aliasing, and keeps each one's covered box.
fn make(face: Face, px: u32) -> Font {
    let (names, weight) = candidates(face);
    let mut font = Font { glyphs: HashMap::new(), kerning: HashMap::new(), face: String::new(), missing: Vec::new() };
    // SAFETY: GDI objects of this function's own, selected into a memory DC
    // of its own and deleted before it returns; the bitmap's bits are read
    // only within its size, after `GdiFlush`.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return font;
        }
        let mut chosen = HFONT::default();
        for (i, name) in names.iter().enumerate() {
            let n = wide(name);
            let f = CreateFontW(
                -(px as i32),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_TT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                u32::from(DEFAULT_PITCH.0 | FF_DONTCARE.0),
                PCWSTR(n.as_ptr()),
            );
            if f.is_invalid() {
                continue;
            }
            SelectObject(dc, HGDIOBJ(f.0));
            let mut got = [0u16; 64];
            let len = GetTextFaceW(dc, Some(&mut got)).max(1) as usize - 1;
            let got = String::from_utf16_lossy(&got[..len.min(63)]);
            if got.eq_ignore_ascii_case(name) || i + 1 == names.len() {
                font.face = got;
                chosen = f;
                break;
            }
            SelectObject(dc, GetStockObject(SYSTEM_FONT));
            let _ = DeleteObject(HGDIOBJ(f.0));
        }
        let mut tm = TEXTMETRICW::default();
        let _ = GetTextMetricsW(dc, &mut tm);
        let pad = (px as i32 / 4).max(2);
        let (cw, ch) = (2 * px as i32 + 2 * pad, tm.tmHeight + 2 * pad);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: cw,
                biHeight: -ch,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteObject(HGDIOBJ(chosen.0));
            let _ = DeleteDC(dc);
            return font;
        };
        let was = SelectObject(dc, HGDIOBJ(bitmap.0));
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        SetBkMode(dc, TRANSPARENT);
        SetTextAlign(dc, TA_BASELINE);
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (cw * ch) as usize);
        let baseline = pad + tm.tmAscent;
        for c in charset() {
            let mut unit = [0u16; 2];
            let unit = c.encode_utf16(&mut unit);
            let mut index = [0u16; 2];
            GetGlyphIndicesW(dc, PCWSTR(wide(&c.to_string()).as_ptr()), unit.len() as i32, index.as_mut_ptr(), GGI_MARK_NONEXISTING_GLYPHS);
            if index[0] == 0xFFFF {
                font.missing.push(c);
                continue;
            }
            let mut size = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, unit, &mut size);
            pixels.fill(0);
            let _ = TextOutW(dc, pad, baseline, unit);
            let _ = GdiFlush();
            // The covered box (the blue channel: white text, grayscale).
            let (mut x0, mut y0, mut x1, mut y1) = (cw, ch, 0, 0);
            for y in 0..ch {
                for x in 0..cw {
                    if pixels[(y * cw + x) as usize] & 0xFF != 0 {
                        (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x + 1), y1.max(y + 1));
                    }
                }
            }
            let (width, height) = ((x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32);
            let mut cover = Vec::with_capacity((width * height) as usize);
            for y in y0..y1 {
                for x in x0..x1 {
                    cover.push((pixels[(y * cw + x) as usize] & 0xFF) as u8);
                }
            }
            font.glyphs.insert(c, Glyph { advance: size.cx, left: x0 - pad, top: y0 - baseline, width, height, cover });
        }
        let n = GetKerningPairsW(dc, None);
        if n > 0 {
            let mut pairs = vec![KERNINGPAIR::default(); n as usize];
            let got = GetKerningPairsW(dc, Some(&mut pairs)) as usize;
            for p in &pairs[..got.min(pairs.len())] {
                font.kerning.insert((p.wFirst, p.wSecond), p.iKernAmount);
            }
        }
        SelectObject(dc, was);
        SelectObject(dc, GetStockObject(SYSTEM_FONT));
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteObject(HGDIOBJ(chosen.0));
        let _ = DeleteDC(dc);
    }
    font
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_font_has_the_panels_characters_and_smooth_edges() {
        let f = font(Face::Text, 20);
        assert!(!f.face.is_empty());
        assert!(f.width("WWW") > f.width("iii"));
        assert!(f.width(" ") > 0);
        let mut partial = 0;
        f.draw("0", 0, 20, |_, _, c| partial += usize::from(c > 0 && c < 255));
        assert!(partial > 0);
        assert!(font(Face::Strong, 20).width("Memory") >= f.width("Memory"));
    }
}
