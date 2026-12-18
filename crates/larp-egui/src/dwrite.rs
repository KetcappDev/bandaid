//! The panels' text as the old ImGui drawing (0.0.1) made it: glyphs rasterized by DirectWrite from Inter (the layer's
//! own copy, its variable font at weights 500 and 600) and Bahnschrift's condensed instances (600 at 78 % width, 700 at
//! 82 %), unhinted at the exact pixel size, in grayscale, their coverage laid a little thinner (a power of 1.2, as text
//! blended in linear light reads bolder; none where the card cannot blend in linear light); each glyph on a whole pixel
//! and its advance rounded to one, the digits as wide as the widest digit (their shapes in the middle). No kerning, as
//! ImGui had none.
//!
//! The glyphs go into one atlas, an egui texture of white premultiplied by the coverage ([`Glyphs::flush`] sends what
//! was added since the last frame), with the tables of the shapes drawn with the text at its top (ImGui's white
//! pixel, line textures and rounded corners, `scene::ink`); text is laid out here and drawn as meshes on it, 1:1 on
//! the frame's pixels.

use std::collections::HashMap;
use std::sync::Arc;

use egui::epaint::{ColorImage, ImageData, ImageDelta, TextureId};
use egui::{Color32, TextureOptions};

/// Inter's variable font (every weight), as 0.0.1 built in.
static INTER: &[u8] = include_bytes!("../../../third-party/inter-4.1/InterVariable.ttf");

/// The faces, by the part a text plays (the old drawing's `g_body`, `g_body_bold`, `g_tab` and `g_title`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Face {
    /// Inter 500.
    Body = 0,
    /// Inter 600.
    Bold = 1,
    /// Bahnschrift 600 at 78 % width (the panel's large rate), else Inter 600.
    Big = 2,
    /// Bahnschrift 700 at 82 % width, else Inter 700 (the old menu's title; the panels have none).
    #[allow(dead_code)]
    Title = 3,
}

const FACES: usize = 4;
/// The atlas's side, pixels.
const SIDE: usize = 1024;
/// The coverage's power (`bridge.cpp`: 1.2 for text blended in linear light, else none).
const CONTRAST_LINEAR: f32 = 1.2;
/// Where the glyphs' first shelf starts: under the shapes' tables (`scene::ink::bake`).
const FIRST_SHELF: (usize, usize, usize) = (1, crate::scene::ink::BAKED_ROWS + 1, 0);

/// A glyph rasterized: its box from the pen on the baseline (pixels) and its place in the atlas.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Glyph {
    pub left: i32,
    pub top: i32,
    pub w: i32,
    pub h: i32,
    pub at: [u16; 2],
}

/// A glyph's place in a line: its pen's advance (whole pixels) and its bitmap, if it has one.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Laid {
    pub advance: f32,
    pub glyph: Option<Glyph>,
}

#[cfg(windows)]
mod face {
    use windows::Win32::Graphics::DirectWrite::*;
    use windows::core::{Interface, PCWSTR};

    pub(super) struct Loaded {
        pub face: IDWriteFontFace5,
        pub plain: IDWriteFontFace,
        pub units_per_em: f32,
        pub ascent: f32,
        pub descent: f32,
        /// Capital height over ascent + descent.
        pub cap: f32,
        pub glyphs: u32,
        pub digits: [u16; 10],
    }

    pub(super) struct Factory {
        pub factory: IDWriteFactory6,
        memory: IDWriteInMemoryFontFileLoader,
    }

    impl Factory {
        pub fn new() -> Option<Factory> {
            // SAFETY: plain creations; the loader is registered once on this factory.
            unsafe {
                let factory: IDWriteFactory6 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED).ok()?;
                let memory = factory.CreateInMemoryFontFileLoader().ok()?;
                factory.RegisterFontFileLoader(&memory).ok()?;
                Some(Factory { factory, memory })
            }
        }

        /// A face of `bytes` (kept alive by the caller for the process) or else of the system's `family`, at the
        /// variable instance `weight` (100..900) and `width` (percent).
        pub fn load(&self, bytes: Option<&'static [u8]>, family: &str, weight: f32, width: f32) -> Option<Loaded> {
            // SAFETY: DirectWrite calls on live objects; `bytes` outlive the factory.
            unsafe {
                let (file, index) = match bytes {
                    Some(b) => {
                        let f: &IDWriteFactory = &self.factory;
                        (self.memory.CreateInMemoryFontFileReference(f, b.as_ptr().cast(), b.len() as u32, None::<&windows::core::IUnknown>).ok()?, 0)
                    }
                    None => {
                        let mut fonts: Option<IDWriteFontCollection> = None;
                        let base: &IDWriteFactory = &self.factory;
                        base.GetSystemFontCollection(&mut fonts, false).ok()?;
                        let fonts = fonts?;
                        let name: Vec<u16> = family.encode_utf16().chain(std::iter::once(0)).collect();
                        let (mut at, mut found) = (0u32, windows::core::BOOL(0));
                        fonts.FindFamilyName(PCWSTR(name.as_ptr()), &mut at, &mut found).ok()?;
                        if !found.as_bool() {
                            return None;
                        }
                        let font = fonts
                            .GetFontFamily(at)
                            .ok()?
                            .GetFirstMatchingFont(DWRITE_FONT_WEIGHT(weight as i32), DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL)
                            .ok()?;
                        let face = font.CreateFontFace().ok()?;
                        let mut n = 1u32;
                        let mut file: Option<IDWriteFontFile> = None;
                        face.GetFiles(&mut n, Some(&mut file as *mut Option<IDWriteFontFile>)).ok()?;
                        (file?, face.GetIndex())
                    }
                };
                let resource = self.factory.CreateFontResource(&file, index).ok()?;
                let axes = [
                    DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_WEIGHT, value: weight },
                    DWRITE_FONT_AXIS_VALUE { axisTag: DWRITE_FONT_AXIS_TAG_WIDTH, value: width },
                ];
                let axes: &[DWRITE_FONT_AXIS_VALUE] = if resource.GetFontAxisCount() > 0 { &axes } else { &[] };
                let face = resource.CreateFontFace(DWRITE_FONT_SIMULATIONS_NONE, axes).ok()?;
                let mut m = DWRITE_FONT_METRICS1::default();
                face.GetMetrics(&mut m);
                let ascent = f32::from(m.Base.ascent);
                let descent = f32::from(m.Base.descent);
                if ascent + descent <= 0.0 {
                    return None;
                }
                let mut digits = [0u16; 10];
                for (i, d) in digits.iter_mut().enumerate() {
                    let cp = u32::from(b'0') + i as u32;
                    let _ = face.GetGlyphIndices(&cp, 1, d);
                }
                let plain: IDWriteFontFace = face.cast().ok()?;
                Some(Loaded {
                    units_per_em: f32::from(m.Base.designUnitsPerEm),
                    ascent,
                    descent,
                    cap: f32::from(m.Base.capHeight) / (ascent + descent),
                    glyphs: face.GetGlyphCount().into(),
                    digits,
                    plain,
                    face,
                })
            }
        }
    }

    impl Loaded {
        pub fn glyph_of(&self, c: char) -> u16 {
            let cp = c as u32;
            let mut g = 0u16;
            // SAFETY: one code point in, one index out.
            unsafe {
                let _ = self.face.GetGlyphIndices(&cp, 1, &mut g);
            }
            if u32::from(g) < self.glyphs { g } else { 0 }
        }

        /// The design advance at `s` (pixels a design unit).
        pub fn advance(&self, g: u16, s: f32) -> f32 {
            let mut gm = DWRITE_GLYPH_METRICS::default();
            // SAFETY: one glyph in, one metrics out.
            unsafe {
                let _ = self.face.GetDesignGlyphMetrics(&g, 1, &mut gm, false);
            }
            gm.advanceWidth as f32 * s
        }

        /// Glyph `g` at `em` pixels to the em: its coverage's bounds from the pen on the baseline and the coverage,
        /// unhinted (natural symmetric, no grid fitting), grayscale.
        pub fn raster(&self, factory: &IDWriteFactory6, g: u16, em: f32) -> Option<(i32, i32, i32, i32, Vec<u8>)> {
            let run = DWRITE_GLYPH_RUN {
                fontFace: std::mem::ManuallyDrop::new(Some(self.plain.clone())),
                fontEmSize: em,
                glyphCount: 1,
                glyphIndices: &g,
                ..Default::default()
            };
            let f3: &IDWriteFactory3 = factory;
            // SAFETY: the run points at live locals for the calls.
            let out = unsafe {
                let analysis = f3.CreateGlyphRunAnalysis(
                    &run,
                    None,
                    DWRITE_RENDERING_MODE1_NATURAL_SYMMETRIC,
                    DWRITE_MEASURING_MODE_NATURAL,
                    DWRITE_GRID_FIT_MODE_DISABLED,
                    DWRITE_TEXT_ANTIALIAS_MODE_GRAYSCALE,
                    0.0,
                    0.0,
                );
                analysis.ok().and_then(|a| {
                    let b = a.GetAlphaTextureBounds(DWRITE_TEXTURE_ALIASED_1x1).ok()?;
                    let (w, h) = (b.right - b.left, b.bottom - b.top);
                    if w <= 0 || h <= 0 {
                        return None;
                    }
                    let mut pixels = vec![0u8; (w * h) as usize];
                    a.CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &b, &mut pixels).ok()?;
                    Some((b.left, b.top, w, h, pixels))
                })
            };
            drop(std::mem::ManuallyDrop::into_inner(run.fontFace));
            out
        }
    }
}

/// A face at one pixel size: the old loader's `baked` size (ascent + descent = `size`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    face: Face,
    size: u16,
}

pub(crate) struct Glyphs {
    #[cfg(windows)]
    factory: Option<face::Factory>,
    #[cfg(windows)]
    faces: [Option<face::Loaded>; FACES],
    /// Which loaded face stands for each `Face` (a missing Bahnschrift falls back to Inter's).
    stand_in: [usize; FACES],
    caps: [f32; FACES],
    /// The power laid on the coverage.
    contrast: f32,
    advances: HashMap<(Key, char), (u16, f32)>,
    glyphs: HashMap<(Key, u16), Option<Glyph>>,
    /// The atlas: its coverage, the shelf being filled (x, y, height), the texture and the parts not sent yet.
    coverage: Vec<u8>,
    shelf: (usize, usize, usize),
    texture: Option<TextureId>,
    dirty: Option<[usize; 4]>,
    /// The atlas was full and begun anew: sent whole at the next flush.
    whole: bool,
}

// SAFETY: DirectWrite's objects here are only used on the thread that draws (the scene's), one at a time behind its
// owner's lock; the isolated factory is free-threaded.
unsafe impl Send for Glyphs {}

impl Glyphs {
    /// The glyphs, their coverage laid thinner when the text is blended in linear light (`linear`).
    pub(crate) fn new(linear: bool) -> Glyphs {
        let contrast = if linear { CONTRAST_LINEAR } else { 1.0 };
        #[cfg(windows)]
        {
            let factory = face::Factory::new();
            let load = |b: Option<&'static [u8]>, family: &str, w: f32, wd: f32| factory.as_ref().and_then(|f| f.load(b, family, w, wd));
            let faces = [
                load(Some(INTER), "", 500.0, 100.0),
                load(Some(INTER), "", 600.0, 100.0),
                load(None, "Bahnschrift", 600.0, 78.0),
                load(None, "Bahnschrift", 700.0, 82.0),
            ];
            // Without Bahnschrift (before Windows 10 1709): the large rate in Inter 600, the title in Inter 600 too.
            let stand_in = [0, 1, if faces[2].is_some() { 2 } else { 1 }, if faces[3].is_some() { 3 } else { 1 }];
            let caps = std::array::from_fn(|i| faces[stand_in[i]].as_ref().map_or(0.7, |f| f.cap));
            Glyphs::with(factory, faces, stand_in, caps, contrast)
        }
        #[cfg(not(windows))]
        {
            let _ = INTER;
            Glyphs::empty(contrast)
        }
    }

    #[cfg(windows)]
    fn with(factory: Option<face::Factory>, faces: [Option<face::Loaded>; FACES], stand_in: [usize; FACES], caps: [f32; FACES], contrast: f32) -> Glyphs {
        let mut g = Glyphs {
            factory,
            faces,
            stand_in,
            caps,
            contrast,
            advances: HashMap::new(),
            glyphs: HashMap::new(),
            coverage: Vec::new(),
            shelf: FIRST_SHELF,
            texture: None,
            dirty: None,
            whole: true,
        };
        g.begin_atlas();
        g
    }

    #[cfg(not(windows))]
    fn empty(contrast: f32) -> Glyphs {
        let mut g = Glyphs {
            stand_in: [0, 1, 1, 1],
            caps: [0.7; FACES],
            contrast,
            advances: HashMap::new(),
            glyphs: HashMap::new(),
            coverage: Vec::new(),
            shelf: FIRST_SHELF,
            texture: None,
            dirty: None,
            whole: true,
        };
        g.begin_atlas();
        g
    }

    /// The atlas empty but for the shapes' tables; sent whole at the next flush.
    fn begin_atlas(&mut self) {
        self.coverage = vec![0; SIDE * SIDE];
        crate::scene::ink::bake(&mut self.coverage, SIDE);
        self.shelf = FIRST_SHELF;
        self.whole = true;
        self.dirty = None;
    }


    /// Whether the text can be drawn (Inter loaded).
    pub(crate) fn ready(&self) -> bool {
        #[cfg(windows)]
        {
            self.faces[0].is_some() && self.faces[1].is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// `face`'s capitals' height as a part of its pixel size.
    pub(crate) fn cap(&self, face: Face) -> f32 {
        self.caps[face as usize]
    }

    /// The pixel size whose capitals are about `cap` pixels high, whole (the old `size_for`).
    pub(crate) fn size_for(&self, face: Face, cap: f32) -> f32 {
        (cap / self.cap(face)).round().max(1.0)
    }

    /// The text's line laid out from a pen at 0: each glyph's advance and bitmap.
    pub(crate) fn lay(&mut self, face: Face, size: f32, text: &str) -> Vec<Laid> {
        let key = Key { face, size: size.clamp(1.0, 1000.0) as u16 };
        text.chars().map(|c| self.laid(key, c)).collect()
    }

    /// The text's width at `size`: its advances.
    pub(crate) fn measure(&mut self, face: Face, size: f32, text: &str) -> f32 {
        let key = Key { face, size: size.clamp(1.0, 1000.0) as u16 };
        text.chars().map(|c| self.advance(key, c).1).sum()
    }

    /// The text's ink above (negative) and below its baseline, pixels: its glyphs' boxes; (0, 0) with none.
    pub(crate) fn ink(&mut self, face: Face, size: f32, text: &str) -> (f32, f32) {
        let (mut top, mut bottom) = (f32::MAX, f32::MIN);
        for l in self.lay(face, size, text) {
            if let Some(g) = l.glyph {
                top = top.min(g.top as f32);
                bottom = bottom.max((g.top + g.h) as f32);
            }
        }
        if top <= bottom { (top, bottom) } else { (0.0, 0.0) }
    }

    /// The atlas's texture, made the first time (its first image sent whole at the next [`Glyphs::flush`]).
    pub(crate) fn texture(&mut self, ctx: &egui::Context) -> TextureId {
        *self.texture.get_or_insert_with(|| {
            ctx.tex_manager().write().alloc("dwrite glyphs".into(), ImageData::Color(Arc::new(ColorImage::filled([SIDE, SIDE], Color32::TRANSPARENT))), TextureOptions::LINEAR)
        })
    }

    /// The atlas's side, pixels.
    pub(crate) fn side(&self) -> f32 {
        SIDE as f32
    }

    /// Sends the glyphs added since the last call to the texture (the whole atlas after it was begun anew).
    pub(crate) fn flush(&mut self, ctx: &egui::Context) {
        let id = self.texture(ctx);
        let image = |x0: usize, y0: usize, w: usize, h: usize, cov: &[u8]| {
            let mut pixels = Vec::with_capacity(w * h);
            for y in y0..y0 + h {
                for x in x0..x0 + w {
                    let a = cov[y * SIDE + x];
                    pixels.push(Color32::from_rgba_premultiplied(a, a, a, a));
                }
            }
            ColorImage::new([w, h], pixels)
        };
        if std::mem::take(&mut self.whole) {
            let img = image(0, 0, SIDE, SIDE, &self.coverage);
            ctx.tex_manager().write().set(id, ImageDelta::full(ImageData::Color(Arc::new(img)), TextureOptions::LINEAR));
            self.dirty = None;
            return;
        }
        if let Some([x0, y0, x1, y1]) = self.dirty.take() {
            let img = image(x0, y0, x1 - x0, y1 - y0, &self.coverage);
            ctx.tex_manager().write().set(id, ImageDelta::partial([x0, y0], ImageData::Color(Arc::new(img)), TextureOptions::LINEAR));
        }
    }

    fn laid(&mut self, key: Key, c: char) -> Laid {
        let (g, advance) = self.advance(key, c);
        let glyph = if c == ' ' || g == 0 && c.is_whitespace() { None } else { self.glyph(key, g) };
        Laid { advance, glyph }
    }

    /// The glyph of `c` and its advance at `key`'s size, whole pixels; a digit as wide as the widest digit.
    fn advance(&mut self, key: Key, c: char) -> (u16, f32) {
        if let Some(a) = self.advances.get(&(key, c)) {
            return *a;
        }
        let a = self.find_advance(key, c);
        self.advances.insert((key, c), a);
        a
    }

    #[cfg(windows)]
    fn find_advance(&self, key: Key, c: char) -> (u16, f32) {
        let Some(f) = self.faces[self.stand_in[key.face as usize]].as_ref() else { return (0, 0.0) };
        let s = f32::from(key.size) / (f.ascent + f.descent);
        let g = f.glyph_of(c);
        let mut advance = f.advance(g, s);
        if g != 0 && f.digits.contains(&g) {
            let widest = f.digits.iter().filter(|d| **d != 0).map(|d| f.advance(*d, s)).fold(0.0f32, f32::max);
            advance = advance.max(widest);
        }
        (g, advance.round())
    }

    #[cfg(not(windows))]
    fn find_advance(&self, _key: Key, _c: char) -> (u16, f32) {
        (0, 0.0)
    }

    fn glyph(&mut self, key: Key, g: u16) -> Option<Glyph> {
        if let Some(found) = self.glyphs.get(&(key, g)) {
            return *found;
        }
        let made = self.make(key, g);
        if made.is_none() && self.shelf.0 == usize::MAX {
            // The atlas was full: begun anew, every glyph made again as asked.
            self.glyphs.clear();
            self.begin_atlas();
            let again = self.make(key, g);
            self.glyphs.insert((key, g), again);
            return again;
        }
        self.glyphs.insert((key, g), made);
        made
    }

    #[cfg(windows)]
    fn make(&mut self, key: Key, g: u16) -> Option<Glyph> {
        let f = self.faces[self.stand_in[key.face as usize]].as_ref()?;
        let factory = &self.factory.as_ref()?.factory;
        let s = f32::from(key.size) / (f.ascent + f.descent);
        let em = s * f.units_per_em;
        let (left, top, w, h, mut pixels) = f.raster(factory, g, em)?;
        // A digit drawn in the middle of the widest digit's width (on a whole pixel).
        let mut shift = 0;
        if g != 0 && f.digits.contains(&g) {
            let own = f.advance(g, s);
            let widest = f.digits.iter().filter(|d| **d != 0).map(|d| f.advance(*d, s)).fold(0.0f32, f32::max);
            if widest > own {
                shift = ((widest - own) * 0.5).round() as i32;
            }
        }
        if self.contrast != 1.0 {
            let c = self.contrast;
            let curve: [u8; 256] = std::array::from_fn(|i| (255.0 * (i as f32 / 255.0).powf(c) + 0.5) as u8);
            pixels.iter_mut().for_each(|p| *p = curve[*p as usize]);
        }
        let at = self.pack(w as usize, h as usize)?;
        for row in 0..h as usize {
            let from = row * w as usize;
            let to = (at[1] as usize + row) * SIDE + at[0] as usize;
            self.coverage[to..to + w as usize].copy_from_slice(&pixels[from..from + w as usize]);
        }
        let (x0, y0) = (at[0] as usize, at[1] as usize);
        let d = self.dirty.get_or_insert([x0, y0, x0 + w as usize, y0 + h as usize]);
        *d = [d[0].min(x0), d[1].min(y0), d[2].max(x0 + w as usize), d[3].max(y0 + h as usize)];
        Some(Glyph { left: left + shift, top, w, h, at })
    }

    #[cfg(not(windows))]
    fn make(&mut self, _key: Key, _g: u16) -> Option<Glyph> {
        None
    }

    /// A place for a `w` x `h` bitmap, a pixel apart from the others; `None` (and the shelf marked full) when there is
    /// no room.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn pack(&mut self, w: usize, h: usize) -> Option<[u16; 2]> {
        let (mut x, mut y, mut sh) = self.shelf;
        if x == usize::MAX || w + 2 > SIDE {
            return None;
        }
        if x + w + 1 > SIDE {
            x = 1;
            y += sh + 1;
            sh = 0;
        }
        if y + h + 1 > SIDE {
            self.shelf = (usize::MAX, 0, 0);
            return None;
        }
        let at = [x as u16, y as u16];
        self.shelf = (x + w + 1, y, sh.max(h));
        Some(at)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn inter_and_digits_lay_out_on_whole_pixels() {
        let mut g = Glyphs::new(true);
        assert!(g.ready(), "Inter loads from its bytes");
        let size = g.size_for(Face::Body, 10.0);
        // Every digit as wide as the others; advances whole.
        let w: Vec<f32> = "0123456789".chars().map(|c| g.measure(Face::Bold, size, &c.to_string())).collect();
        assert!(w.iter().all(|a| *a == w[0] && a.fract() == 0.0), "{w:?}");
        let (top, bottom) = g.ink(Face::Body, size, "FPS");
        assert!(top < 0.0 && bottom >= -1.0, "{top} {bottom}");
        assert!(g.measure(Face::Body, size, "Avg ms") > 20.0);
    }
}
