//! Native HDR tone mapping and grading before the interface (GPL-3.0-or-later;
//! RenoDX's RenoDRT by clshortfuse, MIT). Runtime shader joins and custom
//! overrides read 32 dwords at `b13 space50` ([`LAYER_CONSTANTS_REGISTER`])
//! through a root CBV added by `crate::pipeline::host` and filled per draw
//! by `crate::draw`.
//!
//! The settings: `LARP_HDR_TONEMAP` (`renodrt` default, `aces`, `dice`,
//! `reinhard`, `vanilla`: the game's own curve with the grading, `off`: the
//! game's picture untouched), `LARP_HDR_PEAK_NITS` (0 or unset: the display's
//! peak as Windows reports it, `LARP_HDR_MAX_NITS` where set), and the grading
//! (`LARP_HDR_EXPOSURE`, `_HIGHLIGHTS`, `_SHADOWS`, `_CONTRAST`,
//! `_SATURATION`, `_HIGHLIGHT_SATURATION`, `_BLOWOUT`, `_FLARE`,
//! `_HUE_CORRECTION`, `_GRADE_STRENGTH`, `_VIGNETTE`; for `renodx`, RenoDX's own RenoDRT: `_WHITE_CLIP`,
//! `_GAMMA_CORRECTION` (none, 2.2, 2.4), `_HUE_PROCESSOR` (oklab, ictcp, dtucs), `_PER_CHANNEL`), and the scene's paper
//! white `LARP_HDR_GAME_NITS` (203; the HUD's is `LARP_HDR_PAPER_WHITE`). They change
//! at any time ([`set`], the F10 menu); the shaders read them at their next
//! draw. Only where the game draws in HDR do they do anything: the shaders
//! test its HDR flag. `LARP_VIGNETTE=0` starts the screen vignette at zero
//! in both output modes. The F10 vignette field can change it in HDR.

use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// The register and space of the layer's constants in a replacement.
pub(crate) const LAYER_CONSTANTS_REGISTER: u32 = 13;
pub(crate) const LAYER_CONSTANTS_SPACE: u32 = 50;
/// Their size in dwords.
pub(crate) const LAYER_CONSTANTS_DWORDS: u32 = 32;

/// The dwords, as the shaders' `RenoDXConfig` lays them out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum Field {
    /// 0 the game's own curve, 1 RenoDRT, 2 ACES, 3 DICE, 4 Reinhard.
    ToneMapper = 0,
    PeakNits = 1,
    GameNits = 2,
    /// The view heap's slot for a list word with bit 31 set (the layer's
    /// heap view, as the translation names it).
    HeapViewSlot = 3,
    Exposure = 4,
    Highlights = 5,
    Shadows = 6,
    Contrast = 7,
    Saturation = 8,
    HighlightSaturation = 9,
    Blowout = 10,
    Flare = 11,
    HueCorrection = 12,
    GradeStrength = 13,
    Vignette = 14,
    /// Above 0.5: on.
    Flags = 15,
    /// RenoDX's own (tone mapper 5): RenoDRT's white clip (100).
    WhiteClip = 16,
    /// 0 none, 1 sRGB to 2.2, 2 sRGB to 2.4.
    GammaCorrection = 17,
    /// 0 OKLab, 1 ICtCp, 2 darktable UCS.
    HueProcessor = 18,
    /// Above 0.5: per channel.
    PerChannel = 19,
    /// RenoDX's upgrade (tone mappers 5 and 6): its per-channel corrections of the game's graded
    /// colour toward the scene (`renodx::draw::ApplyPerChannelCorrection`), 0 to 1.
    BlowoutRestoration = 20,
    SaturationCorrection = 21,
    GradeHueCorrection = 22,
    /// Above 0.5: RenoDX's upgrade (`UpgradeToneMap` against a neutral RenoDRT to the LUT's own peak);
    /// else composite LUT2 decompression, for an A/B.
    RenoDxUpgrade = 23,
    /// The HDR10 output's dither where the game's own is off, in 10-bit steps (`LARP_HDR_DITHER`, 1; 0 none).
    Dither = 24,
    VignetteOverride = 25,
}

/// The heap view's slot the translation names for a list word with bit 31
/// set (the joined HDR composite site, "Bounds").
const HEAP_VIEW_SLOT: u32 = 606_783;

static VALUES: [AtomicU32; LAYER_CONSTANTS_DWORDS as usize] = [const { AtomicU32::new(0) }; LAYER_CONSTANTS_DWORDS as usize];
/// The values the start gave (the variables'), for a setting put back to its default.
static DEFAULTS: [AtomicU32; LAYER_CONSTANTS_DWORDS as usize] = [const { AtomicU32::new(0) }; LAYER_CONSTANTS_DWORDS as usize];
static PEAK_GIVEN_AT_START: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The peak was given (not the display's).
static PEAK_GIVEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static STARTED: std::sync::Once = std::sync::Once::new();

fn env_f32(name: &str) -> Option<f32> {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite())
}

/// The tone mapper's number for a name (`renodrt`, `aces`, `dice`,
/// `reinhard`, `vanilla`); `off` and unknown names: `None` with `off` true.
pub fn tone_mapper_of(name: &str) -> Option<f32> {
    match name.trim().to_ascii_lowercase().as_str() {
        // Unset (RC8.2): the game's own curve and grade, so HDR starts with the game's look.
        "vanilla" | "native" | "game" | "default" | "" => Some(0.0),
        "renodrt" | "reference" => Some(1.0),
        "aces" => Some(2.0),
        "dice" | "neutral" => Some(3.0),
        "reinhard" => Some(4.0),
        // clshortfuse/renodx's own RenoDRT and grading (its shader library, `shaders/hdr/renodx`).
        "renodx" | "renodx-renodrt" => Some(5.0),
        // RenoDX's PsychoV-22 (the perceptual preset), with RenoDX's upgrade.
        "psychov" | "psychov-22" | "renodx-psychov" => Some(6.0),
        _ => None,
    }
}

fn put(field: Field, value: f32) {
    VALUES[field as usize].store(value.to_bits(), Relaxed);
}

fn get(field: Field) -> f32 {
    f32::from_bits(VALUES[field as usize].load(Relaxed))
}

/// Read the initial settings from the environment.
fn start() {
    STARTED.call_once(|| {
        let mapper = std::env::var("LARP_HDR_TONEMAP").unwrap_or_default();
        put(Field::ToneMapper, tone_mapper_of(&mapper).unwrap_or(0.0));
        let peak = env_f32("LARP_HDR_PEAK_NITS").filter(|&n| n > 0.0);
        PEAK_GIVEN.store(peak.is_some(), Relaxed);
        put(Field::PeakNits, peak.unwrap_or(1000.0).clamp(100.0, 10000.0));
        put(Field::GameNits, env_f32("LARP_HDR_GAME_NITS").unwrap_or(203.0).clamp(40.0, 1000.0));
        VALUES[Field::HeapViewSlot as usize].store(HEAP_VIEW_SLOT, Relaxed);
        for (field, name, default, lo, hi) in [
            (Field::Exposure, "LARP_HDR_EXPOSURE", 1.0, 0.05, 8.0),
            (Field::Highlights, "LARP_HDR_HIGHLIGHTS", 1.0, 0.0, 4.0),
            (Field::Shadows, "LARP_HDR_SHADOWS", 1.0, 0.0, 4.0),
            (Field::Contrast, "LARP_HDR_CONTRAST", 1.0, 0.0, 4.0),
            (Field::Saturation, "LARP_HDR_SATURATION", 1.0, 0.0, 4.0),
            (Field::HighlightSaturation, "LARP_HDR_HIGHLIGHT_SATURATION", 1.0, 0.0, 4.0),
            (Field::Blowout, "LARP_HDR_BLOWOUT", 0.0, 0.0, 1.0),
            (Field::Flare, "LARP_HDR_FLARE", 0.0, 0.0, 1.0),
            (Field::HueCorrection, "LARP_HDR_HUE_CORRECTION", 1.0, 0.0, 1.0),
            (Field::GradeStrength, "LARP_HDR_GRADE_STRENGTH", 1.0, 0.0, 2.0),
        ] {
            put(field, env_f32(name).unwrap_or(default).clamp(lo, hi));
        }
        let vignette_off = vignette_off();
        put(Field::VignetteOverride, f32::from(vignette_off));
        put(Field::Vignette, initial_vignette(vignette_off, env_f32("LARP_HDR_VIGNETTE")));
        put(Field::WhiteClip, env_f32("LARP_HDR_WHITE_CLIP").unwrap_or(100.0).clamp(1.0, 500.0));
        let gamma = std::env::var("LARP_HDR_GAMMA_CORRECTION").unwrap_or_default();
        put(Field::GammaCorrection, match gamma.trim() { "2.2" | "1" => 1.0, "2.4" | "2" => 2.0, _ => 0.0 });
        let hue = std::env::var("LARP_HDR_HUE_PROCESSOR").unwrap_or_default();
        put(Field::HueProcessor, match hue.trim().to_ascii_lowercase().as_str() { "ictcp" | "1" => 1.0, "dtucs" | "darktable" | "2" => 2.0, _ => 0.0 });
        put(Field::PerChannel, if std::env::var("LARP_HDR_PER_CHANNEL").is_ok_and(|v| v.trim() == "1") { 1.0 } else { 0.0 });
        // RenoDX's upgrade, neutral by default (nothing moved from the game's grade): no blowout
        // restoration, the graded saturation kept, and no hue pull.
        for (field, name, default) in [
            (Field::BlowoutRestoration, "LARP_HDR_BLOWOUT_RESTORATION", 0.0),
            (Field::SaturationCorrection, "LARP_HDR_SATURATION_CORRECTION", 1.0),
            (Field::GradeHueCorrection, "LARP_HDR_GRADE_HUE_CORRECTION", 0.0),
        ] {
            put(field, env_f32(name).unwrap_or(default).clamp(0.0, 1.0));
        }
        put(Field::Dither, env_f32("LARP_HDR_DITHER").unwrap_or(1.0).clamp(0.0, 4.0));
        put(Field::RenoDxUpgrade, if std::env::var("LARP_HDR_RENODX_UPGRADE").is_ok_and(|v| matches!(v.trim(), "0" | "off")) { 0.0 } else { 1.0 });
        put(Field::Flags, if wanted() { 1.0 } else { 0.0 });
        for (d, v) in DEFAULTS.iter().zip(&VALUES) {
            d.store(v.load(Relaxed), Relaxed);
        }
        PEAK_GIVEN_AT_START.store(peak.is_some(), Relaxed);
        tracing::info!(
            on = wanted(),
            tone_mapper = get(Field::ToneMapper),
            peak_nits = if peak.is_some() { format!("{}", get(Field::PeakNits)) } else { "the display's".to_owned() },
            "HDR tone mapping before the interface (RenoDX): settings"
        );
    });
}

pub(crate) fn wanted() -> bool {
    crate::hdr::tonemap_enabled()
}

fn initial_vignette(off: bool, hdr_strength: Option<f32>) -> f32 {
    if off { 0.0 } else { hdr_strength.unwrap_or(1.0).clamp(0.0, 2.0) }
}

/// Whether screen vignette starts disabled.
pub fn vignette_off() -> bool {
    crate::hdr::vignette_off()
}

/// Composite variants with both vignette masks. The HDR output helpers are separate.
pub(crate) const COMPOSITE_VARIANTS: &[&str] = &[
    "04162eaed327d750",
    "0d516ef9c316e80e",
    "21da915f3071c7a5",
    "31d25b75128c30a0",
    "5970ee6dbc47ec61",
    "6318f669e4f17d65",
    "7a5b7c591df68abf",
    "7c649c422f6208e4",
    "7e423c68e6346a24",
    "be9c4e3519c1360a",
    "bfd618d6a92d6fbd",
    "edc1d860ca8cdb6f",
];

/// The constants for a draw of a shader that binds them.
pub(crate) fn constants() -> [u32; LAYER_CONSTANTS_DWORDS as usize] {
    start();
    static FIRST: std::sync::Once = std::sync::Once::new();
    FIRST.call_once(|| tracing::info!("HDR tone mapping: a shader draws with the layer's constants (b13 space50)"));
    let mut values = VALUES.each_ref().map(|v| v.load(Relaxed));
    values[Field::HeapViewSlot as usize] = larp_shader::emit::heap_view_slot();
    // The display's peak as Windows reports it (with `LARP_HDR_MAX_NITS`),
    // unless one was given.
    if !PEAK_GIVEN.load(Relaxed)
        && let Some([_, max, _]) = crate::hdr::display_info()
    {
        values[Field::PeakNits as usize] = max.clamp(100.0, 10000.0).to_bits();
    }
    // An HDR screenshot (`crate::hdrshot`): the scene drawn instead of the picture, for its frames.
    if let Some(t) = crate::hdrshot::tone_mapper() {
        values[Field::ToneMapper as usize] = t.to_bits();
        values[Field::Flags as usize] = 1.0f32.to_bits();
    }
    if !crate::hdr::hdr_enabled() {
        values[Field::Flags as usize] = 0;
        values[Field::Vignette as usize] = 0;
    }
    values
}

/// Changes one setting (the F10 menu); taken at the next draw.
pub fn set(field: Field, value: f32) {
    start();
    match field {
        Field::HeapViewSlot => {}
        Field::PeakNits => {
            PEAK_GIVEN.store(value > 0.0, Relaxed);
            if value > 0.0 {
                put(field, value.clamp(100.0, 10000.0));
            }
        }
        _ => put(field, value),
    }
}

/// The F10 menu's setting `field` ([`Field`]'s number): `value`, or the
/// start's where `None`. The tone mapper's -1 is off (the game's picture).
pub fn ask(field: u8, value: Option<f64>) {
    start();
    let i = usize::from(field);
    if i > Field::Dither as usize || i == Field::HeapViewSlot as usize {
        return;
    }
    let Some(v) = value.map(|v| v as f32).filter(|v| v.is_finite()) else {
        VALUES[i].store(DEFAULTS[i].load(Relaxed), Relaxed);
        if i == Field::ToneMapper as usize {
            VALUES[Field::Flags as usize].store(DEFAULTS[Field::Flags as usize].load(Relaxed), Relaxed);
        }
        if i == Field::PeakNits as usize {
            PEAK_GIVEN.store(PEAK_GIVEN_AT_START.load(Relaxed), Relaxed);
        }
        return;
    };
    if i == Field::ToneMapper as usize {
        put(Field::Flags, if v < 0.0 { 0.0 } else { 1.0 });
        put(Field::ToneMapper, v.clamp(0.0, 6.0));
        return;
    }
    if i == Field::PeakNits as usize {
        PEAK_GIVEN.store(v > 0.0, Relaxed);
        if v > 0.0 {
            put(Field::PeakNits, v.clamp(100.0, 10000.0));
        }
        return;
    }
    VALUES[i].store(v.to_bits(), Relaxed);
}

/// For the F10 menu: whether the tone mapping runs in this run, and with what.
pub fn status() -> String {
    if !wanted() {
        return "Not in this run: it needs HDR on (and the tone mapper not off) at the start.".to_owned();
    }
    let draws = DRAWS.load(Relaxed);
    let values = constants();
    let peak = f32::from_bits(values[Field::PeakNits as usize]);
    let mapper = ["the game's curve", "RenoDRT", "ACES", "DICE", "Reinhard", "RenoDX (RenoDRT)", "RenoDX (PsychoV-22)"]
        .get(get(Field::ToneMapper).round() as usize)
        .copied()
        .unwrap_or("?");
    if get(Field::Flags) < 0.5 {
        return "Off: the game's own picture.".to_owned();
    }
    if draws == 0 {
        return format!("{mapper} to {peak:.0} nits, waiting for the game's HDR picture.");
    }
    format!("{mapper} to {peak:.0} nits, paper white {:.0}.", f32::from_bits(values[Field::GameNits as usize]))
}

/// The peak the tone mapper takes highlights to now, in nits (the display's where none is set).
pub fn peak_in_use() -> f32 {
    start();
    f32::from_bits(constants()[Field::PeakNits as usize])
}

/// One setting as it stands (the F10 menu); the peak 0 while it is the display's.
pub fn value(field: Field) -> f32 {
    start();
    if field == Field::PeakNits && !PEAK_GIVEN.load(Relaxed) {
        return 0.0;
    }
    get(field)
}

/// FNV-1a, 64 bits, for shader-container diagnostics.
fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

/// A container's part `fourcc`, with its 8 header bytes.
fn part_with_header<'a>(bytes: &'a [u8], fourcc: &[u8; 4]) -> Option<&'a [u8]> {
    let word = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
    if bytes.get(..4)? != b"DXBC" {
        return None;
    }
    let count = word(28)?;
    (0..count.min(64)).find_map(|i| {
        let at = word(32 + i * 4)?;
        let len = word(at + 4)?;
        (bytes.get(at..at + 4)? == fourcc).then(|| bytes.get(at..at + 8 + len)).flatten()
    })
}

/// Log a translated pixel program whose signatures match the composite or output pass.
pub(crate) fn note_translation(hash: &str, dxil: &[u8]) {
    const COMPOSITE: (u64, u64) = (0x4D23_6D99_DDA0_1890, 0xF6A2_D634_682B_DFF1);
    const PQ_OUTPUT: (u64, u64) = (0x1C44_8B4A_D7ED_C44B, 0xF6A2_D634_682B_DFF1);
    let (Some(i), Some(o)) = (part_with_header(dxil, b"ISG1"), part_with_header(dxil, b"OSG1")) else {
        return;
    };
    let sig = (fnv1a64(i), fnv1a64(o));
    let what = if sig == COMPOSITE {
        "the final composite"
    } else if sig == PQ_OUTPUT {
        "the PQ output"
    } else {
        return;
    };
    tracing::info!(
        hash,
        size = dxil.len(),
        fnv1a64 = format_args!("{:016x}", fnv1a64(dxil)),
        "HDR tone mapping: pixel program {hash} is {what}"
    );
}

/// Draws of replacements given the constants, since the start (the log).
pub(crate) static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dwords_in_the_shaders_order() {
        assert_eq!(Field::Flags as usize, 15);
        assert!(Field::PerChannel as usize + 1 <= LAYER_CONSTANTS_DWORDS as usize);
        assert_eq!(tone_mapper_of("renodx"), Some(5.0));
        assert_eq!(Field::HeapViewSlot as usize, 3);
        assert_eq!(tone_mapper_of("RenoDRT"), Some(1.0));
        assert_eq!(tone_mapper_of("off"), None);
    }
}

#[cfg(test)]
mod vignette_tests {
    use super::initial_vignette;

    #[test]
    fn screen_vignette_sets_startup_strength() {
        assert_eq!(initial_vignette(false, None), 1.0);
        assert_eq!(initial_vignette(false, Some(0.25)), 0.25);
        assert_eq!(initial_vignette(true, None), 0.0);
        assert_eq!(initial_vignette(true, Some(0.25)), 0.0);
    }
}
