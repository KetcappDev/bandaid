//! NVIDIA DLSS or AMD FSR in place of the title's FidelityFX upscaler
//! (on by default; `LARP_UPSCALER=off` leaves the title as it is).
//!
//! The title calls FidelityFX through four imports of
//! `amd_fidelityfx_loader_xbox.dll`; `apps/larp` puts [`create_context`],
//! [`destroy_context`], [`query`] and [`dispatch`] in their slots, so the
//! console's FidelityFX code never runs. The descriptions are FidelityFX's
//! public API (`ffx_api.h`, `ffx_upscale.h`): a context is an object of
//! ours, made for DLSS or for FSR ([`crate::fsr`]) as the upscaler taken
//! when the title makes it. On a DLSS context the jitter queries are
//! answered as FSR answers them, and a dispatch is a DLSS evaluation
//! recorded into the title's host list where the dispatch stands; on an
//! FSR context both are AMD's runtime's. The title picks the FidelityFX path
//! only on a Series S; `apps/larp` detours its pick, after [`prepare`]
//! or [`crate::fsr::prepare`] said one of the two is ready.
//!
//! DittoSR ([`DITTO`]) is a third answer, on the FSR path with its own
//! FidelityFX runtime ([`crate::ffx::Library::Ditto`]).
//!
//! Which upscaler answers (the title's own, DLSS or FSR), and at what part
//! of the output size the title renders for DLSS or FSR, is asked for at any
//! time ([`ask_upscaler`], [`ask_scale`]: the layer's settings) and taken up
//! where the title takes up its own
//! settings: at its start and at its frame reset, which makes the
//! render-size targets, the upscaler and its context again from sizes it
//! asks for anew: every reset
//! destroys the title's FidelityFX context and makes it again (its callback
//! 18, "FidelityFX upscaler (FSR)"), so a change between DLSS and FSR is
//! a context of the other kind. The reset's
//! callback that sets those sizes is detoured ([`resetting`]) and what is
//! asked is taken there, so every size the reset reads is the new one and
//! none read before it is; outside a reset the title is answered as it was
//! at the last. A change asks the title for the reset by the request its
//! own settings raise, on the title's render thread as it begins a frame
//! ([`render_frame_begins`]). The thread matters: the render thread tests
//! the request twice at a frame's end, before and after it lets the update
//! thread go on. A reset found at the first test runs while the update
//! thread waits; one found only at the second runs while the update thread
//! builds the next frame, which is then recorded with pointers the reset
//! freed (the cascade shadows' shader instance, for one). Raised on the
//! render thread at its frame's begin, the request is there at the first test.
//!
//! NGX is called by function pointer from the driver's core library
//! (`_nvngx.dll`), not linked: nothing of NVIDIA's is part of this program.
//! Its parameter maps are a C++ interface, called through its table of
//! virtual functions, whose layout is checked at start ([`Layout`]).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

use crate::object::This;

/// The title's upscaler is answered by DLSS or FSR where the host has one
/// (checked when the title loads; with neither, the title keeps its own).
/// `LARP_UPSCALER=off` (or `0`, its number) leaves the title's own, unhooked.
pub fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| wanted_for(std::env::var("LARP_UPSCALER").ok().as_deref()))
}

/// [`wanted`] for the variable's value: every value but `off` or `0`, the
/// settings' off by its text or its number (`larp_hle::settings`).
fn wanted_for(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        let v = v.trim();
        !(v.eq_ignore_ascii_case("off") || v == "0")
    })
}

#[cfg(test)]
mod wanted_tests {
    use super::wanted_for;

    #[test]
    fn upscaler_off_by_text_or_number_is_unhooked() {
        assert!(wanted_for(None));
        for off in ["off", " OFF ", "0", " 0 "] {
            assert!(!wanted_for(Some(off)), "{off:?}");
        }
        for on in ["dlss", "fsr", "dittosr", "1", "2", "3", ""] {
            assert!(wanted_for(Some(on)), "{on:?}");
        }
    }
}

/// The upscalers: the title's own (TAA2), DLSS, FSR, DittoSR, Intel XeSS, DLSS Ray Reconstruction.
pub const OWN: u32 = 0;
pub const DLSS: u32 = 1;
pub const FSR: u32 = 2;
pub const DITTO: u32 = 3;
pub const XESS: u32 = 4;
pub const DLSS_RR: u32 = 5;
/// Asked for: the default ([`ask_upscaler`]).
const DEFAULT: u32 = u32::MAX;
const RR_PRESET_LAUNCH: u32 = u32::MAX;

/// What is asked for: the upscaler, render scale (`f32` bits), independent RR render scale
/// (`0` = follow `ASKED_SCALE`), and RR preset (`RR_PRESET_LAUNCH` = launch env / default F).
static ASKED_UPSCALER: AtomicU32 = AtomicU32::new(DEFAULT);
static ASKED_SCALE: AtomicU32 = AtomicU32::new(0x3F00_0000);
static ASKED_RR_SCALE: AtomicU32 = AtomicU32::new(0);
static ASKED_RR_PRESET: AtomicU32 = AtomicU32::new(RR_PRESET_LAUNCH);

/// What the title is answered with: the scale's bits, the upscaler above
/// them ([`UPSCALER_SHIFT`]); nothing until the title first asks.
static TAKEN: AtomicU64 = AtomicU64::new(NOT_TAKEN);
const NOT_TAKEN: u64 = u64::MAX;
const UPSCALER_SHIFT: u32 = 32;

/// Effective render scale for sampler bias while the lighting cap is active.
const SCALE_NOT_TAKEN: u32 = u32::MAX;
static EFFECTIVE_SCALE: AtomicU32 = AtomicU32::new(SCALE_NOT_TAKEN);

/// Why DLSS, FSR, DittoSR, XeSS, and DLSS-RR, by their number less one, cannot answer in this run.
static MISSING: [OnceLock<String>; 5] = [const { OnceLock::new() }; 5];

/// The title's request for its frame reset (`g_frame_reset_request`, a
/// byte), as an address; 0 where the reset is not hooked, and what is asked
/// later than the start is then for the next start.
static RESET_REQUEST: AtomicUsize = AtomicUsize::new(0);

/// The title's render thread tells its frames' begins
/// ([`render_frame_begins`]); without them the request is not raised.
static RENDER_THREAD: AtomicBool = AtomicBool::new(false);

/// Why neither DLSS nor FSR answers in this run, where neither can.
static NOT_USED: OnceLock<String> = OnceLock::new();

/// Both sides of the title's render size are multiples of this: it makes
/// targets of a half, a quarter and a sixteenth of the size rounding down
/// and counts the 16-pixel tiles they hold rounding up.
const GRID: i32 = 16;

/// The most tiles of [`GRID`] pixels a side of the render size has. The
/// title's tiled lighting lists a tile as `y << 8 | x`, with nothing of `x`
/// masked (`shaders/replace/b8f3f7979d6bbc50.compute.hlsl`, its stores at
/// 0x1060): tile 256 of a row is listed as tile 0 of another, so past pixel
/// 4096 no tile is lit.
const MAX_TILES: i32 = 256;

/// Whether `upscaler` can answer in this run.
fn ready(upscaler: u32) -> bool {
    match upscaler {
        DLSS => NGX.get().is_some(),
        DLSS_RR => NGX.get().is_some_and(|n| n.rr),
        FSR => crate::fsr::ready(crate::ffx::Library::Amd),
        DITTO => crate::fsr::ready(crate::ffx::Library::Ditto),
        XESS => crate::xess::ready(),
        _ => true,
    }
}

fn name(upscaler: u32) -> &'static str {
    match upscaler {
        DLSS => "DLSS",
        DLSS_RR => "DLSS Ray Reconstruction",
        FSR => "FSR",
        DITTO => "DittoSR",
        XESS => "XeSS",
        _ => "the title's own",
    }
}

/// The upscaler of what is asked or taken.
fn upscaler_of(taken: u64) -> u32 {
    (taken >> UPSCALER_SHIFT) as u32
}

fn asked_upscaler() -> u32 {
    match ASKED_UPSCALER.load(Relaxed) {
        DEFAULT => [DLSS, FSR].into_iter().find(|&u| ready(u)).unwrap_or(OWN),
        DLSS_RR if !ready(DLSS_RR) => [DLSS, FSR].into_iter().find(|&u| ready(u)).unwrap_or(OWN),
        u if ready(u) => u,
        _ => OWN,
    }
}

/// The upscaler this run uses for what is asked now, after falling back from one that cannot answer.
pub fn effective_upscaler() -> u32 {
    asked_upscaler()
}

fn asked_scale_bits(upscaler: u32) -> u32 {
    if upscaler == DLSS_RR {
        let rr = ASKED_RR_SCALE.load(Relaxed);
        if rr != 0 {
            return rr;
        }
    }
    ASKED_SCALE.load(Relaxed)
}

fn asked_for() -> u64 {
    let u = asked_upscaler();
    u64::from(asked_scale_bits(u)) | u64::from(u) << UPSCALER_SHIFT
}

/// Asks for an upscaler: [`OWN`], [`DLSS`] or [`FSR`]; `None` (or any other
/// number) for the default. From any thread, taken at the title's frame
/// reset (module comment).
pub fn ask_upscaler(which: Option<u32>) {
    let which = which.filter(|w| matches!(*w, OWN | DLSS | FSR | DITTO | XESS | DLSS_RR)).unwrap_or(DEFAULT);
    let prev = ASKED_UPSCALER.swap(which, Relaxed);
    if let Some(notice) = rr_toggle_notice(
        prev,
        which,
        asked_upscaler() == DLSS_RR,
        TAKEN.load(Relaxed) != NOT_TAKEN,
        larp_shader::emit::rr_shader_gate(),
        rr_rt_blend_configured(),
        rr_rt_blend_active(),
    ) {
        tracing::info!("{notice}");
    }
    crate::sampler::render_scale_changed();
}

/// Independent render scale when DLSS Ray Reconstruction is active (`None` follows `upscaler_mode`).
pub fn ask_rr_scale(scale: Option<f64>) {
    let bits = scale.map_or(0, |s| (s as f32).to_bits());
    if ASKED_RR_SCALE.swap(bits, Relaxed) != bits {
        crate::sampler::render_scale_changed();
    }
}

/// DLSS Ray Reconstruction preset (`None` = launch env / default F, `Some(0)` = auto, `4` = D, `5` = E, `6` = F).
pub fn ask_rr_preset(preset: Option<u32>) {
    ASKED_RR_PRESET.store(preset.unwrap_or(RR_PRESET_LAUNCH), Relaxed);
}

/// `upscaler` ([`DLSS`] or [`FSR`]) cannot answer in this run: why, for
/// [`status`].
pub fn missing(upscaler: u32, why: &str) {
    if let Some(slot) = upscaler.checked_sub(1).and_then(|i| MISSING.get(i as usize)) {
        let _ = slot.set(why.to_owned());
    }
}

/// Asks for a render size of `scale` of the output size (to the title's
/// grid: [`render_size`]); from any thread, taken at the title's frame
/// reset.
pub fn ask_scale(scale: f64) {
    let bits = (scale as f32).to_bits();
    if ASKED_SCALE.swap(bits, Relaxed) != bits {
        crate::sampler::render_scale_changed();
    }
}

/// The effective render scale, including the lighting cap (`crate::sampler` auto mip bias).
pub(crate) fn render_scale() -> f32 {
    f32::from_bits(match EFFECTIVE_SCALE.load(Relaxed) {
        SCALE_NOT_TAKEN => asked_scale_bits(asked_upscaler()),
        bits => bits,
    })
}

/// Whether DLSS Ray Reconstruction is actively denoising this run (G-buffer watched and not broken).
pub fn rr_active() -> bool {
    crate::gbuffer::watching() && !RR_BROKEN.load(Relaxed)
}

fn startup_rr_shader_gate_for(wanted: bool, not_used: bool, rr_ready: bool, asked: u32) -> bool {
    wanted && !not_used && rr_ready && asked == DLSS_RR
}

fn startup_rr_shader_gate() -> bool {
    startup_rr_shader_gate_for(
        wanted(),
        NOT_USED.get().is_some(),
        ready(DLSS_RR),
        asked_upscaler(),
    )
}

fn rr_rt_blend_configured() -> bool {
    static CONFIGURED: OnceLock<bool> = OnceLock::new();
    *CONFIGURED.get_or_init(|| {
        larp_shader::emit::parse_rr_rt_blend(std::env::var("LARP_RR_RT_BLEND").ok().as_deref()).is_some()
    })
}

fn rr_rt_blend_active() -> bool {
    !larp_shader::emit::rr_rt_blend_excluded_hashes().is_empty()
}

fn rr_toggle_notice(
    prev: u32,
    next: u32,
    now_rr: bool,
    live: bool,
    gate: bool,
    blend_configured: bool,
    blend_active: bool,
) -> Option<&'static str> {
    if !live || prev == next || !(prev == DLSS_RR || next == DLSS_RR) || now_rr == gate {
        return None;
    }
    if now_rr {
        blend_configured.then_some(
            "upscaler: switched to DLSS Ray Reconstruction; RT denoiser shader bypass takes effect on next start",
        )
    } else {
        blend_active.then_some(
            "upscaler: switched away from DLSS Ray Reconstruction; RT denoiser bypass remains active until restart",
        )
    }
}

/// Whether an external upscaler (DLSS, DLSS-RR, FSR, DittoSR, XeSS) is active instead of the title's own.
pub fn external_active() -> bool {
    wanted() && NOT_USED.get().is_none() && upscaler_of(asked_for()) != OWN
}

/// The title's frame reset is hooked ([`resetting`] is called from it) and
/// its request is the byte at `request`.
pub fn reset_hooked(request: usize) {
    RESET_REQUEST.store(request, Relaxed);
}

/// The begin of the render thread's frames is hooked
/// ([`render_frame_begins`] is called from it).
pub fn render_thread_hooked() {
    RENDER_THREAD.store(true, Relaxed);
}

/// Neither DLSS nor FSR can answer in this run: why, for [`status`].
pub fn not_used(why: &str) {
    let _ = NOT_USED.set(why.to_owned());
}

/// What is asked for is taken while the title runs.
pub fn live() -> bool {
    NOT_USED.get().is_none() && RESET_REQUEST.load(Relaxed) != 0 && RENDER_THREAD.load(Relaxed)
}

/// For the settings menu: how the upscaler stands against what was asked
/// for: which answers (and FSR's version), why one asked is not there, or
/// when what is asked is taken; empty with nothing to say.
pub fn status() -> String {
    if let Some(why) = NOT_USED.get() {
        return larp_core::i18n::format("status.not_there", &[why]);
    }
    let mut said = Vec::new();
    let asked = ASKED_UPSCALER.load(Relaxed);
    if matches!(asked, DLSS | FSR | DITTO | XESS | DLSS_RR) && !ready(asked) {
        let why = MISSING[asked as usize - 1]
            .get()
            .map(String::as_str)
            .unwrap_or_else(|| larp_core::i18n::text("status.not_readied"));
        said.push(larp_core::i18n::format("status.upscaler_missing", &[&name(asked), &why]));
    }
    match TAKEN.load(Relaxed) {
        taken if taken != NOT_TAKEN && taken != asked_for() => {
            let key = if live() { "status.waits_frame_reset" } else { "status.taken_next_start" };
            said.push(larp_core::i18n::text(key).to_owned());
        }
        taken => match upscaler_of(if taken == NOT_TAKEN { asked_for() } else { taken }) {
            DLSS => said.push(larp_core::i18n::text("status.dlss_answers").to_owned()),
            DLSS_RR => {
                if let Some(why) = *RR_FELL_BACK.lock().unwrap_or_else(|e| e.into_inner()) {
                    said.push(format!("DLSS Ray Reconstruction fell back to DLSS ({why})."));
                } else {
                    said.push("DLSS Ray Reconstruction answers.".to_owned());
                }
            }
            DITTO => said.push(match crate::fsr::version(crate::ffx::Library::Ditto) {
                Some(v) => larp_core::i18n::format("status.ditto_version_answers", &[&v]),
                None => larp_core::i18n::text("status.ditto_answers").to_owned(),
            }),
            FSR => said.push(match crate::fsr::version(crate::ffx::Library::Amd) {
                Some(v) => larp_core::i18n::format("status.fsr_version_answers", &[&v]),
                None => larp_core::i18n::text("status.fsr_answers").to_owned(),
            }),
            XESS => said.push(crate::xess::version().map_or("XeSS answers.".to_owned(), |v| format!("XeSS {v} answers."))),
            _ => {}
        },
    }
    said.join(" ")
}

/// What the title is answered with: at its first question what is asked,
/// from then on what its last frame reset took ([`resetting`]).
fn taken() -> u64 {
    let asked = asked_for();
    match TAKEN.compare_exchange(NOT_TAKEN, asked, Relaxed, Relaxed) {
        Ok(_) => asked,
        Err(taken) => taken,
    }
}

/// The title's render thread begins a frame: while what is asked is not
/// what the title was answered with, its request for the frame reset is
/// raised, here and on this thread so that the frame's end finds it at its
/// first test (module comment), and at every frame until the reset has
/// taken it.
pub fn render_frame_begins() {
    let request = RESET_REQUEST.load(Relaxed);
    let taken = TAKEN.load(Relaxed);
    if request != 0 && taken != NOT_TAKEN && taken != asked_for() {
        // SAFETY: the title's global in its mapped image, a byte its own
        // code sets to 1 (`frame_reset_request`) and reads on its update
        // and render threads.
        unsafe { (request as *mut u8).write_volatile(1) };
    }
}

/// The upscaler that answers as the title was last told, or as asked
/// before it was told anything (for the settings menu): [`OWN`], [`DLSS`]
/// or [`FSR`].
pub(crate) fn upscaler() -> u32 {
    upscaler_of(match TAKEN.load(Relaxed) {
        NOT_TAKEN => asked_for(),
        taken => taken,
    })
}

/// DLSS or FSR answers as the title was last told, or as asked before it
/// was told anything (for the settings menu).
pub(crate) fn on() -> bool {
    upscaler() != OWN
}

/// The title's frame reset is about to set its output and render size, the
/// first thing it makes again: what is asked is taken from here on.
pub fn resetting() {
    crate::slotfree::frame_reset();
    crate::gbuffer::clear();
    let asked = asked_for();
    let was = TAKEN.swap(asked, Relaxed);
    if was != asked {
        tracing::info!(
            upscaler = name(upscaler_of(asked)),
            scale = f32::from_bits(asked as u32),
            "upscaler: the settings' choice taken at the title's frame reset"
        );
    }
}

/// DLSS or FSR answers in place of the title's own upscaler (for the
/// detour of its pick): the layer answers the title's FidelityFX path.
pub fn answers() -> bool {
    wanted() && NOT_USED.get().is_none() && upscaler_of(taken()) != OWN
}

/// The render size on the path DLSS or FSR answers for an output of `width` x
/// `height`: the scale taken of it ([`scaled_size`]).
pub fn render_size(width: i32, height: i32) -> (i32, i32) {
    let asked = f64::from(f32::from_bits(taken() as u32));
    let scale = lit_scale(width, height, asked);
    let size = scaled_size(width, height, scale);
    let next_effective = if scale < asked { (scale as f32).to_bits() } else { SCALE_NOT_TAKEN };
    if EFFECTIVE_SCALE.swap(next_effective, Relaxed) != next_effective {
        crate::sampler::render_scale_changed();
    }
    if scale < asked {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::info!(
                asked,
                scale,
                output = format_args!("{width}x{height}"),
                render = format_args!("{}x{}", size.0, size.1),
                "upscaler: the render size is held to 4096 pixels a side, the most the title's tiled lighting reaches \
                 (said once)"
            );
        }
    }
    size
}

/// `scale`, or the largest one that keeps both sides of the render size
/// within [`MAX_TILES`]: one scale for the two, so the picture keeps its
/// shape.
fn lit_scale(width: i32, height: i32, scale: f64) -> f64 {
    let longest = f64::from(width.max(height).max(1));
    scale.min(f64::from(MAX_TILES * GRID) / longest)
}

/// Each side `scale` of the output's, to the nearest line of the title's
/// grid ([`GRID`]) that is not past the output's.
fn scaled_size(width: i32, height: i32, scale: f64) -> (i32, i32) {
    let side = |output: i32| {
        let lines = (f64::from(output) * scale / f64::from(GRID) + 0.5).floor() as i32;
        lines.min(output / GRID).max(1) * GRID
    };
    (side(width), side(height))
}

// FidelityFX API constants (`ffx_api.h`, `ffx_upscale.h`).
const FFX_OK: u32 = 0;
const FFX_ERROR: u32 = 1;
const FFX_UNKNOWN_DESCTYPE: u32 = 2;
const FFX_PARAMETER: u32 = 6;
const CREATE_UPSCALE: u64 = 0x0001_0000;
const DISPATCH_UPSCALE: u64 = 0x0001_0001;
const QUERY_PHASE_COUNT: u64 = 0x0001_0004;
const QUERY_JITTER_OFFSET: u64 = 0x0001_0005;
const QUERY_GPU_MEMORY: u64 = 0x0001_0008;
/// `FFX_UPSCALE_ENABLE_*` create flags.
const FFX_HDR: u32 = 1 << 0;
const FFX_DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
const FFX_MV_JITTERED: u32 = 1 << 2;
const FFX_DEPTH_INVERTED: u32 = 1 << 3;
const FFX_AUTO_EXPOSURE: u32 = 1 << 5;

// NGX constants (`nvsdk_ngx_defs.h`).
const NGX_VERSION_API: u32 = 0x15;
const NGX_ENGINE_CUSTOM: i32 = 0;
const NGX_FEATURE_SUPER_SAMPLING: i32 = 1;
const NGX_FEATURE_RAY_RECONSTRUCTION: i32 = 13;
const DLSS_IS_HDR: i32 = 1 << 0;
const DLSS_MV_LOW_RES: i32 = 1 << 1;
const DLSS_MV_JITTERED: i32 = 1 << 2;
const DLSS_DEPTH_INVERTED: i32 = 1 << 3;
const DLSS_AUTO_EXPOSURE: i32 = 1 << 6;
/// `NVSDK_NGX_DLSS_Hint_Render_Preset_M`: the preset requested by default.
const PRESET_M: u32 = 13;

/// `NVSDK_NGX_SUCCEED`.
pub(crate) fn succeeded(result: u32) -> bool {
    result & 0xFFF0_0000 != 0xBAD0_0000
}

/// What NGX's header says of a failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResultName {
    /// The header's name for it, without the `NVSDK_NGX_Result_` or
    /// `NVSDK_NGX_Result_FAIL_` before it.
    pub name: &'static str,
    /// The header's comment on it, in short.
    pub meaning: &'static str,
}

/// The name and meaning NGX's header gives a failure (`NVSDK_NGX_Result`).
/// None: a success, or a failure the header has no name for.
///
/// From `include/nvsdk_ngx_defs.h` of NVIDIA/DLSS (commit 9981c63), lines
/// 96 to 178; each arm names the line of its value.
pub(crate) fn result_name(result: u32) -> Option<ResultName> {
    let (name, meaning) = match result {
        // Line 102.
        0xBAD0_0000 => ("Fail", "a failure of no named kind"),
        // Line 106.
        0xBAD0_0001 => (
            "FeatureNotSupported",
            "not supported by this system, card or graphics API",
        ),
        // Line 113.
        0xBAD0_0002 => (
            "PlatformError",
            "an error in the graphics API, the operating system or a library NGX uses, such as NvAPI",
        ),
        // Line 118.
        0xBAD0_0003 => (
            "FeatureAlreadyExists",
            "a feature with the same parameters exists already",
        ),
        // Line 121.
        0xBAD0_0004 => ("FeatureNotFound", "no feature of this handle was found"),
        // Line 125.
        0xBAD0_0005 => (
            "InvalidParameter",
            "a parameter had the wrong value or type, or a required one was missing",
        ),
        // Line 130.
        0xBAD0_0006 => (
            "ScratchBufferTooSmall",
            "a scratch buffer was needed, and none or too small a one was given",
        ),
        // Line 134.
        0xBAD0_0007 => ("NotInitialized", "NGX was not initialised"),
        // Line 138.
        0xBAD0_0008 => (
            "UnsupportedInputFormat",
            "an input buffer has a format that is not supported",
        ),
        // Line 143.
        0xBAD0_0009 => (
            "RWFlagMissing",
            "an output buffer does not allow unordered access",
        ),
        // Line 146.
        0xBAD0_000A => ("MissingInput", "a required input was not given"),
        // Line 150.
        0xBAD0_000B => (
            "UnableToInitializeFeature",
            "the feature could not be initialised, likely because its library was not found",
        ),
        // Line 154.
        0xBAD0_000C => ("OutOfDate", "a newer driver or feature library is needed"),
        // Line 158.
        0xBAD0_000D => ("OutOfGPUMemory", "not enough GPU memory"),
        // Line 161.
        0xBAD0_000E => (
            "UnsupportedFormat",
            "a buffer has a format that is not supported",
        ),
        // Line 165.
        0xBAD0_000F => (
            "UnableToWriteToAppDataPath",
            "NGX has no permission to write to its data folder",
        ),
        // Line 169.
        0xBAD0_0010 => (
            "UnsupportedParameter",
            "a parameter or its value is not supported by this version",
        ),
        // Line 173.
        0xBAD0_0011 => (
            "Denied",
            "NVIDIA has restricted the feature for this application",
        ),
        // Line 177.
        0xBAD0_0012 => (
            "NotImplemented",
            "not implemented in this version of NGX, the driver or the feature library",
        ),
        _ => return None,
    };
    Some(ResultName { name, meaning })
}

/// A result code as a message shows it: the number, and where the header
/// names it ([`result_name`]) the name and meaning, as in
/// `0xbad00005 (InvalidParameter: a parameter had the wrong value ...)`.
pub(crate) fn result_text(result: u32) -> String {
    match result_name(result) {
        Some(ResultName { name, meaning }) => format!("{result:#x} ({name}: {meaning})"),
        None => format!("{result:#x}"),
    }
}

/// A feature's `FeatureInitResult` capability parameter as a message shows
/// it: a result code ([`result_text`]) NGX gives as a signed integer, or
/// that NGX gave none.
pub(crate) fn init_result_text(init_result: Option<i32>) -> String {
    init_result.map_or("not given".to_owned(), |result| result_text(result as u32))
}

#[cfg(test)]
mod result_tests {
    use super::{init_result_text, result_name, result_text, succeeded};

    /// Every failure of the header's `NVSDK_NGX_Result`, in its order.
    const NAMES: [(u32, &str); 19] = [
        (0xBAD0_0000, "Fail"),
        (0xBAD0_0001, "FeatureNotSupported"),
        (0xBAD0_0002, "PlatformError"),
        (0xBAD0_0003, "FeatureAlreadyExists"),
        (0xBAD0_0004, "FeatureNotFound"),
        (0xBAD0_0005, "InvalidParameter"),
        (0xBAD0_0006, "ScratchBufferTooSmall"),
        (0xBAD0_0007, "NotInitialized"),
        (0xBAD0_0008, "UnsupportedInputFormat"),
        (0xBAD0_0009, "RWFlagMissing"),
        (0xBAD0_000A, "MissingInput"),
        (0xBAD0_000B, "UnableToInitializeFeature"),
        (0xBAD0_000C, "OutOfDate"),
        (0xBAD0_000D, "OutOfGPUMemory"),
        (0xBAD0_000E, "UnsupportedFormat"),
        (0xBAD0_000F, "UnableToWriteToAppDataPath"),
        (0xBAD0_0010, "UnsupportedParameter"),
        (0xBAD0_0011, "Denied"),
        (0xBAD0_0012, "NotImplemented"),
    ];

    #[test]
    fn every_failure_of_the_header_has_its_name() {
        for (at, (result, name)) in NAMES.into_iter().enumerate() {
            assert_eq!(result, 0xBAD0_0000 + at as u32, "{name}");
            assert!(!succeeded(result), "{name}");
            assert_eq!(
                result_name(result).map(|named| named.name),
                Some(name),
                "{result:#x}"
            );
        }
    }

    #[test]
    fn every_name_has_a_meaning_of_its_own() {
        let meanings: std::collections::BTreeSet<&str> = NAMES
            .iter()
            .filter_map(|&(result, _)| result_name(result))
            .map(|named| named.meaning)
            .collect();
        assert_eq!(meanings.len(), NAMES.len(), "{meanings:?}");
        assert!(meanings.iter().all(|meaning| !meaning.is_empty()));
    }

    #[test]
    fn a_result_the_header_names_is_shown_with_its_name_and_meaning() {
        assert_eq!(
            result_text(0xBAD0_0005),
            "0xbad00005 (InvalidParameter: a parameter had the wrong value or type, or a required one was missing)"
        );
        assert_eq!(
            result_text(0xBAD0_0000),
            "0xbad00000 (Fail: a failure of no named kind)"
        );
        assert!(result_text(0xBAD0_0012).starts_with("0xbad00012 (NotImplemented: "));
    }

    #[test]
    fn a_result_the_header_does_not_name_is_shown_as_its_number() {
        // One past the header's last, a success and a number of another library's.
        for (result, shown) in [
            (0xBAD0_0013, "0xbad00013"),
            (1, "0x1"),
            (0x8007_000E, "0x8007000e"),
        ] {
            assert_eq!(result_name(result), None, "{shown}");
            assert_eq!(result_text(result), shown);
        }
    }

    #[test]
    fn a_feature_init_result_is_shown_as_the_result_code_it_is() {
        // 0xBAD0000B as NGX gives it, in a signed integer.
        let shown = init_result_text(Some(0xBAD0_000B_u32 as i32));
        assert!(
            shown.starts_with("0xbad0000b (UnableToInitializeFeature: "),
            "{shown}"
        );
        assert_eq!(init_result_text(Some(1)), "0x1");
        assert_eq!(init_result_text(None), "not given");
    }
}

// The core's exports (`nvsdk_ngx.h`; `__cdecl`, the Win64 convention).
type InitProjectId = unsafe extern "C" fn(
    project: *const u8,
    engine: i32,
    engine_version: *const u8,
    data_path: *const u16,
    device: *mut c_void,
    version: u32,
    info: *const CommonInfo,
) -> u32;
pub(crate) type GetParams = unsafe extern "C" fn(out: *mut *mut Params) -> u32;
pub(crate) type DestroyParams = unsafe extern "C" fn(params: *mut Params) -> u32;
pub(crate) type CreateFeature =
    unsafe extern "C" fn(list: *mut c_void, feature: i32, params: *mut Params, handle: *mut *mut c_void) -> u32;
pub(crate) type EvaluateFeature =
    unsafe extern "C" fn(list: *mut c_void, handle: *const c_void, params: *const Params, progress: *const c_void) -> u32;
pub(crate) type ReleaseFeature = unsafe extern "C" fn(handle: *mut c_void) -> u32;
type LogCallback = unsafe extern "C" fn(message: *const u8, level: u32, feature: i32);

/// `NVSDK_NGX_FeatureCommonInfo`.
#[repr(C)]
struct CommonInfo {
    paths: *const *const u16,
    path_count: u32,
    internal: *mut c_void,
    log: Option<LogCallback>,
    log_level: u32,
    other_sinks_off: bool,
}

/// `NVSDK_NGX_Parameter`: a C++ object, its virtual function table first.
#[repr(C)]
pub(crate) struct Params {
    vtable: *const usize,
}

/// Where each `Set` and `Get` overload of `NVSDK_NGX_Parameter` is in its
/// table. Declared: `Set` for u64, f32, f64, u32, i32, D3D11, D3D12,
/// pointer, the same eight `Get`, then `Reset`. MSVC places the overloads
/// of one name in reverse order of declaration; which layout the core has
/// is found at start ([`probe`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    set_u32: usize,
    set_i32: usize,
    set_f32: usize,
    set_d3d12: usize,
    set_pointer: usize,
    get_u32: usize,
    get_i32: usize,
    get_f32: usize,
    name: &'static str,
}

const LAYOUTS: [Layout; 2] = [
    Layout {
        set_u32: 4,
        set_i32: 3,
        set_f32: 6,
        set_d3d12: 1,
        set_pointer: 0,
        get_u32: 12,
        get_i32: 11,
        get_f32: 14,
        name: "overloads in reverse order",
    },
    Layout {
        set_u32: 3,
        set_i32: 4,
        set_f32: 1,
        set_d3d12: 6,
        set_pointer: 7,
        get_u32: 11,
        get_i32: 12,
        get_f32: 9,
        name: "overloads in declared order",
    },
];

/// A parameter map of NGX's and the layout of its table.
#[derive(Clone, Copy)]
pub(crate) struct Map {
    pub(crate) params: *mut Params,
    pub(crate) layout: Layout,
}

impl Map {
    fn slot(&self, index: usize) -> usize {
        // SAFETY: a live map from the core; its table has 17 entries and
        // every index here is below that.
        unsafe { (*self.params).vtable.add(index).read() }
    }

    pub(crate) fn set_u32(&self, name: &std::ffi::CStr, value: u32) {
        // SAFETY: the table's entry for this overload ([`Layout`]).
        let f: unsafe extern "C" fn(*mut Params, *const u8, u32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_u32)) };
        // SAFETY: a live map and a terminated name.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_i32(&self, name: &std::ffi::CStr, value: i32) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, i32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_i32)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_f32(&self, name: &std::ffi::CStr, value: f32) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, f32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_f32)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_resource(&self, name: &std::ffi::CStr, value: *mut c_void) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, *mut c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_d3d12)) };
        // SAFETY: as `set_u32`; NGX holds no reference to the resource.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    /// A pointer the feature reads at its evaluation (a matrix): it must stay
    /// valid until then.
    pub(crate) fn set_pointer(&self, name: &std::ffi::CStr, value: *const c_void) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, *const c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_pointer)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    /// A `Get` overload into eight bytes (wider than any of the kinds read).
    fn get(&self, index: usize, name: &std::ffi::CStr) -> Option<u64> {
        let mut out = 0u64;
        // SAFETY: the table's entry; every overload takes a pointer to at
        // most eight bytes.
        let f: unsafe extern "C" fn(*const Params, *const u8, *mut u64) -> u32 =
            unsafe { std::mem::transmute(self.slot(index)) };
        // SAFETY: a live map, a terminated name and eight writable bytes.
        let result = unsafe { f(self.params, name.as_ptr().cast(), &mut out) };
        succeeded(result).then_some(out)
    }

    pub(crate) fn get_i32(&self, name: &std::ffi::CStr) -> Option<i32> {
        self.get(self.layout.get_i32, name).map(|v| v as u32 as i32)
    }

    pub(crate) fn get_u32(&self, name: &std::ffi::CStr) -> Option<u32> {
        self.get(self.layout.get_u32, name).map(|v| v as u32)
    }
}

/// The core's functions and what init gave.
pub(crate) struct Ngx {
    pub(crate) capability: GetParams,
    pub(crate) allocate: GetParams,
    pub(crate) destroy: DestroyParams,
    pub(crate) create: CreateFeature,
    pub(crate) evaluate: EvaluateFeature,
    pub(crate) release: ReleaseFeature,
    pub(crate) layout: Layout,
    preset: u32,
    negate_jitter: bool,
    rr: bool,
    rr_preset: u32,
}

// SAFETY: function pointers into the core, and plain values.
unsafe impl Send for Ngx {}
// SAFETY: as above; calls into NGX go under [`LOCK`].
unsafe impl Sync for Ngx {}

static NGX: OnceLock<Ngx> = OnceLock::new();

/// NGX, once [`prepare`] made it ready.
pub(crate) fn ngx() -> Option<&'static Ngx> {
    NGX.get()
}

/// NGX's calls are not thread-safe: every one goes under this.
static LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A UTF-16 string, terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The folders the registry names for NGX's core, in the order NVIDIA's
/// own loader reads them (`nvsdk_ngx_loader.h`): the driver's keys (a
/// driver installed into the driver store), then the older location, which
/// is the one Wine and Proton set. The loader's first source, a query of
/// the adapter for the same path, is not made.
fn core_folders() -> Vec<String> {
    [
        (r"SYSTEM\CurrentControlSet\Services\nvlddmkm\Parameters\NGXCore", "NGXPath"),
        (r"SYSTEM\CurrentControlSet\Services\nvlddmkm\NGXCore", "NGXPath"),
        (r"SOFTWARE\NVIDIA Corporation\Global\NGXCore", "FullPath"),
    ]
    .into_iter()
    .filter_map(|(key, value)| registry_text(key, value))
    .collect()
}

/// A text value under `HKEY_LOCAL_MACHINE`.
fn registry_text(key: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key = wide(key);
    let value = wide(value);
    let mut buffer = vec![0u16; 1024];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: terminated strings and a buffer of `bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return None;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// Loads NGX's core: from the registry's folders, else by name.
fn load_core() -> Result<(usize, String), String> {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
    let mut tried = Vec::new();
    let named = core_folders().into_iter().map(|folder| format!(r"{}\_nvngx.dll", folder.trim_end_matches('\\')));
    for path in named.chain(["_nvngx.dll".to_owned(), "nvngx.dll".to_owned()]) {
        let w = wide(&path);
        // SAFETY: a terminated path.
        let module = unsafe { LoadLibraryW(w.as_ptr()) };
        if !module.is_null() {
            return Ok((module as usize, path));
        }
        tried.push(path);
    }
    Err(format!("no NGX core ({})", tried.join(", ")))
}

fn export(module: usize, name: &std::ffi::CStr) -> Result<usize, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    // SAFETY: a loaded module and a terminated name.
    match unsafe { GetProcAddress(module as _, name.as_ptr().cast()) } {
        Some(f) => Ok(f as usize),
        None => Err(format!("the NGX core has no {}", name.to_string_lossy())),
    }
}

/// The model folder (`LARP_DLSS_PATH`), or `dlss\` beside `larp.exe` if present:
/// NGX looks for its models there after the program's own folder.
pub(crate) fn model_folder() -> Option<String> {
    folder_of(std::env::var("LARP_DLSS_PATH").ok()).or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("dlss")))
            .filter(|d| d.is_dir())
            .map(|d| d.display().to_string())
    })
}

/// The folder a variable of the value `value` names: none where it is not
/// set, empty or blank.
fn folder_of(value: Option<String>) -> Option<String> {
    value.filter(|folder| !folder.trim().is_empty())
}

#[cfg(test)]
#[test]
fn a_variable_that_is_unset_empty_or_blank_names_no_folder() {
    for value in [None, Some(""), Some("  "), Some("\t")] {
        assert_eq!(folder_of(value.map(str::to_owned)), None, "{value:?}");
    }
    let named = Some(r"C:\Larp\bin\dlss".to_owned());
    assert_eq!(folder_of(named.clone()), named);
}

/// NGX's own log lines (`LARP_DLSS_LOG=1`).
unsafe extern "C" fn ngx_log(message: *const u8, _level: u32, _feature: i32) {
    if message.is_null() {
        return;
    }
    // SAFETY: NGX passes a terminated string, valid for the call.
    let text = unsafe { std::ffi::CStr::from_ptr(message.cast()) };
    // This callback is registered only when LARP_DLSS_LOG=1. Keep it at INFO
    // so an opt-in NGX capture is available in ordinary release builds too;
    // the release logging cap intentionally filters DEBUG events.
    tracing::info!(
        "NGX: the library says: {}",
        text.to_string_lossy().trim_end()
    );
}

/// Which layout the core's parameter maps have: an integer and a float set
/// and read back on a map of its own. None if neither layout reads them.
fn probe(allocate: GetParams, destroy: DestroyParams) -> Option<Layout> {
    for layout in LAYOUTS {
        let mut params = std::ptr::null_mut();
        // SAFETY: the core's export; it writes the map's pointer.
        if !succeeded(unsafe { allocate(&mut params) }) || params.is_null() {
            return None;
        }
        let map = Map { params, layout };
        map.set_u32(c"larp.probe.u32", 0x1234_5678);
        map.set_f32(c"larp.probe.f32", 2.5);
        let whole = map.get_u32(c"larp.probe.u32") == Some(0x1234_5678)
            && map.get(layout.get_f32, c"larp.probe.f32").map(|v| v as u32) == Some(2.5f32.to_bits());
        // SAFETY: a map from `allocate`.
        unsafe { destroy(params) };
        if whole {
            return Some(layout);
        }
    }
    None
}

/// The preset asked (`LARP_DLSS_PRESET`: a letter or the number), else M.
fn preset() -> u32 {
    match std::env::var("LARP_DLSS_PRESET") {
        Ok(v) => {
            let v = v.trim();
            match v.parse::<u32>() {
                Ok(n) => n,
                Err(_) => match v.to_ascii_uppercase().as_bytes() {
                    [c @ b'A'..=b'O'] => u32::from(c - b'A') + 1,
                    _ => PRESET_M,
                },
            }
        }
        Err(_) => PRESET_M,
    }
}

/// Parses `LARP_DLSS_RR_PRESET` (`default`|`auto`|`0` -> 0, `d`|`4` -> 4, `e`|`5` -> 5, `f`|`6` -> 6).
fn parse_rr_preset(name: &str) -> Option<u32> {
    Some(match name.trim().to_ascii_lowercase().as_str() {
        "" | "default" | "auto" | "0" => 0,
        "d" | "4" => 4,
        "e" | "5" => 5,
        "f" | "6" => 6,
        _ => return None,
    })
}

fn current_preset(ngx: &Ngx, rr: bool) -> u32 {
    if rr {
        match ASKED_RR_PRESET.load(Relaxed) {
            RR_PRESET_LAUNCH => ngx.rr_preset,
            asked => asked,
        }
    } else {
        ngx.preset
    }
}

const RR_PRESET_E: u32 = 5;
const RR_PRESET_F: u32 = 6;

fn rr_render_preset(preset: u32, performance_mode: bool) -> u32 {
    match (preset, performance_mode) {
        (0, false) => RR_PRESET_E,
        (0, true) => RR_PRESET_F,
        (preset, _) => preset,
    }
}

/// Maps `LARP_DLSS_RR_PRESET` (`0` = default, or explicit `4`=D / `5`=E / `6`=F) to the 6 NGX
/// Ray Reconstruction render preset hints. When `preset == 0`, explicitly selects Preset E (`5`)
/// for DLAA/UltraQuality/Quality/Balanced and Preset F (`6`) for Performance/UltraPerformance so
/// `nvngx_dlssd.dll` does not override higher quality modes to `Preset_F`.
fn rr_preset_hints(preset: u32) -> [(&'static std::ffi::CStr, u32); 6] {
    let hi = rr_render_preset(preset, false);
    let lo = rr_render_preset(preset, true);
    [
        (c"RayReconstruction.Hint.Render.Preset.DLAA", hi),
        (c"RayReconstruction.Hint.Render.Preset.UltraQuality", hi),
        (c"RayReconstruction.Hint.Render.Preset.Quality", hi),
        (c"RayReconstruction.Hint.Render.Preset.Balanced", hi),
        (c"RayReconstruction.Hint.Render.Preset.Performance", lo),
        (c"RayReconstruction.Hint.Render.Preset.UltraPerformance", lo),
    ]
}

fn preset_name(preset: u32) -> String {
    match preset {
        0 => "default".to_owned(),
        1..=15 => char::from(b'A' + (preset - 1) as u8).to_string(),
        n => n.to_string(),
    }
}

/// Makes NGX ready on the host device, before the title runs: loads the
/// core, initialises it with a project identifier, asks whether DLSS is
/// there and checks the parameter maps' layout. Ok: the line to print;
/// Err: why DLSS is not used.
pub fn prepare() -> Result<String, String> {
    let res = prepare_ngx();
    let gate = larp_shader::emit::latch_rr_shader_gate(res.is_ok() && startup_rr_shader_gate());
    tracing::debug!(rr_shader_gate = gate, "DLSS: latched RR shader gate");
    res
}

fn prepare_ngx() -> Result<String, String> {
    let _zone = larp_tracy::zone!("upscaler: prepare");
    let host = crate::host::host().ok_or("no host D3D12 device")?;
    let (module, core) = load_core()?;
    let init = export(module, c"NVSDK_NGX_D3D12_Init_ProjectID")?;
    let get_capability = export(module, c"NVSDK_NGX_D3D12_GetCapabilityParameters")?;
    let allocate = export(module, c"NVSDK_NGX_D3D12_AllocateParameters")?;
    let destroy = export(module, c"NVSDK_NGX_D3D12_DestroyParameters")?;
    let create = export(module, c"NVSDK_NGX_D3D12_CreateFeature")?;
    let evaluate = export(module, c"NVSDK_NGX_D3D12_EvaluateFeature")?;
    let release = export(module, c"NVSDK_NGX_D3D12_ReleaseFeature")?;
    // SAFETY: the core's exports, of these signatures (`nvsdk_ngx.h`).
    let (init, get_capability, allocate, destroy, create, evaluate, release): (
        InitProjectId,
        GetParams,
        GetParams,
        DestroyParams,
        CreateFeature,
        EvaluateFeature,
        ReleaseFeature,
    ) = unsafe {
        (
            std::mem::transmute::<usize, InitProjectId>(init),
            std::mem::transmute::<usize, GetParams>(get_capability),
            std::mem::transmute::<usize, GetParams>(allocate),
            std::mem::transmute::<usize, DestroyParams>(destroy),
            std::mem::transmute::<usize, CreateFeature>(create),
            std::mem::transmute::<usize, EvaluateFeature>(evaluate),
            std::mem::transmute::<usize, ReleaseFeature>(release),
        )
    };
    // The model's folder, searched after the program's own (or `dlss\` beside `larp.exe`).
    let model = model_folder();
    let latewarp = crate::framewarp::ngx_dir().map(|path| path.to_string_lossy().into_owned());
    // Kept for the run: NGX may look in these folders after init returns.
    let paths: &'static [*const u16] = Box::leak(
        model.iter().chain(&latewarp).map(|p| Box::leak(wide(p).into_boxed_slice()).as_ptr()).collect(),
    );
    let log = std::env::var_os("LARP_DLSS_LOG").is_some_and(|v| v == "1");
    let info: &'static CommonInfo = Box::leak(Box::new(CommonInfo {
        paths: if paths.is_empty() { std::ptr::null() } else { paths.as_ptr() },
        path_count: paths.len() as u32,
        internal: std::ptr::null_mut(),
        log: log.then_some(ngx_log as LogCallback),
        log_level: u32::from(log),
        other_sinks_off: false,
    }));
    // NGX writes its own files (logs) under this folder.
    let data = wide(&std::env::temp_dir().to_string_lossy());
    // A project identifier of ours (GUID form), engine "custom".
    const PROJECT: &std::ffi::CStr = c"6e0c1f52-5b0a-4c1e-9d63-2f1a7c9b4d10";
    // SAFETY: the export, with terminated strings, the live host device and
    // an information block that outlives the call.
    let result = unsafe {
        init(
            PROJECT.as_ptr().cast(),
            NGX_ENGINE_CUSTOM,
            c"1.0".as_ptr().cast(),
            data.as_ptr(),
            host.device.as_raw(),
            NGX_VERSION_API,
            info,
        )
    };
    if !succeeded(result) {
        return Err(format!(
            "NGX init refused ({}; core {core})",
            result_text(result)
        ));
    }
    let layout = probe(allocate, destroy).ok_or("NGX's parameter maps have neither known layout")?;
    let mut caps = std::ptr::null_mut();
    // SAFETY: the export; it writes the map's pointer.
    let result = unsafe { get_capability(&mut caps) };
    if !succeeded(result) || caps.is_null() {
        return Err(format!(
            "NGX gave no capability parameters ({})",
            result_text(result)
        ));
    }
    let map = Map { params: caps, layout };
    let available = map.get_i32(c"SuperSampling.Available");
    let old_driver = map.get_i32(c"SuperSampling.NeedsUpdatedDriver");
    let init_result = map.get_i32(c"SuperSampling.FeatureInitResult");
    let rr_available = map.get_i32(c"SuperSamplingDenoising.Available");
    let rr_old_driver = map.get_i32(c"SuperSamplingDenoising.NeedsUpdatedDriver");
    let rr_init_result = map.get_i32(c"SuperSamplingDenoising.FeatureInitResult");
    // SAFETY: a map from `get_capability`, which the caller destroys.
    unsafe { destroy(caps) };
    if old_driver.is_some_and(|v| v != 0) {
        return Err("DLSS needs a newer driver".to_owned());
    }
    if available != Some(1) {
        return Err(format!(
            "DLSS is not available (SuperSampling.Available {available:?}, FeatureInitResult {}; \
             model folder {})",
            init_result_text(init_result),
            model.as_deref().unwrap_or("none: LARP_DLSS_PATH unset")
        ));
    }
    let rr_why = if rr_old_driver.is_some_and(|v| v != 0) {
        Some("DLSS Ray Reconstruction needs a newer driver".to_owned())
    } else if rr_available != Some(1) {
        Some(format!(
            "DLSS Ray Reconstruction unavailable (SuperSamplingDenoising.Available {rr_available:?},              FeatureInitResult {}; nvngx_dlssd.dll in model folder?)",
            init_result_text(rr_init_result)
        ))
    } else {
        None
    };
    if let Some(why) = &rr_why {
        missing(DLSS_RR, why);
    }
    let rr_preset = match std::env::var("LARP_DLSS_RR_PRESET") {
        Ok(name) => parse_rr_preset(&name).unwrap_or_else(|| {
            tracing::warn!("LARP_DLSS_RR_PRESET={name}: expected default, d, e, or f; using the NGX default");
            0
        }),
        Err(_) => 0,
    };
    let preset = preset();
    let negate_jitter = parse_negate_jitter(std::env::var("LARP_DLSS_JITTER").ok().as_deref());
    let _ = NGX.set(Ngx {
        capability: get_capability,
        allocate,
        destroy,
        create,
        evaluate,
        release,
        layout,
        preset,
        negate_jitter,
        rr: rr_why.is_none(),
        rr_preset,
    });
    Ok(format!(
        "NGX core {core}, model folder {}, preset {}, parameter maps with {}{}; {}",
        model.as_deref().unwrap_or("none (the program's own)"),
        preset_name(preset),
        layout.name,
        if negate_jitter { ", jitter negated (LARP_DLSS_JITTER=negate)" } else { "" },
        match &rr_why {
            None => format!("Ray Reconstruction available (dlss-rr; preset {})", preset_name(rr_preset)),
            Some(why) => why.clone(),
        }
    ))
}

fn parse_negate_jitter(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim() == "negate")
}

/// The title's mode pick went through the detour: `picked` is what the
/// title's function gave, `answered` what the title is told.
pub fn mode_picked(picked: u32, answered: u32) {
    const FIDELITYFX_MODE: u32 = 7;
    if answered != FIDELITYFX_MODE && EFFECTIVE_SCALE.swap(SCALE_NOT_TAKEN, Relaxed) != SCALE_NOT_TAKEN {
        crate::sampler::render_scale_changed();
    }
    static SAID: AtomicBool = AtomicBool::new(false);
    if picked != answered && !SAID.swap(true, Relaxed) {
        tracing::debug!(picked, answered, "upscaler: the title's mode pick answered with FidelityFX in place of its own, run by DLSS or FSR");
    }
    FORCED.fetch_add(u64::from(picked != answered), Relaxed);
}

/// A DLSS feature and the parameter map it is evaluated with. Released
/// when the last share goes: the context's, and each host list's that
/// evaluated it ([`crate::host::HostList::hold`]), let go once it has run.
struct Feature {
    handle: usize,
    params: usize,
    history: History,
    /// Render and output size it was made for.
    render: [u32; 2],
    output: [u32; 2],
    /// Made to find the exposure itself (the context's flag, or a dispatch
    /// without an exposure texture).
    auto_exposure: bool,
    preset: u32,
    /// Persistent Ray Reconstruction camera matrices.
    camera: Mutex<[[[f32; 4]; 4]; 2]>,
}

/// Only the dispatch following a successful evaluation can reproject from
/// this feature's history. The title's motion vectors span one frame.
#[derive(Default)]
struct History {
    /// Context dispatches start at one. Zero means the feature has no history.
    next_dispatch: AtomicU64,
}

impl History {
    /// Called under the NGX lock, together with the evaluation.
    fn needs_reset(&self, dispatch: u64, title_reset: bool) -> bool {
        title_reset || self.next_dispatch.load(Relaxed) != dispatch
    }

    /// Whether the feature has a history that `dispatch` does not follow:
    /// one or more dispatches since its last evaluation never reached NGX.
    fn skipped(&self, dispatch: u64) -> bool {
        let next = self.next_dispatch.load(Relaxed);
        next != 0 && next != dispatch
    }

    fn evaluated(&self, dispatch: u64, result: u32) {
        self.next_dispatch.store(if succeeded(result) { dispatch.wrapping_add(1) } else { 0 }, Relaxed);
    }
}

impl Drop for Feature {
    fn drop(&mut self) {
        let Some(ngx) = NGX.get() else { return };
        let _held = lock();
        // SAFETY: a handle and a map from the core, used by nothing that is
        // still to run (every list that evaluated it held a share).
        unsafe {
            let result = (ngx.release)(self.handle as *mut c_void);
            if !succeeded(result) {
                tracing::warn!(result = %result_text(result), "DLSS: a feature could not be released");
            }
            (ngx.destroy)(self.params as *mut Params);
        }
        RELEASED.fetch_add(1, Relaxed);
    }
}

/// A mode's live feature and its last rejected creation request.
#[derive(Default)]
struct FeatureSlot {
    feature: Option<Arc<Feature>>,
    refused: Option<([u32; 2], [u32; 2], bool, u32)>,
}

/// A context the title made.
struct Context {
    flags: u32,
    max_render: [u32; 2],
    max_upscale: [u32; 2],
    feature: Mutex<FeatureSlot>,
    rr_feature: Mutex<FeatureSlot>,
    /// Includes dispatches for which the title's list or inputs were unavailable.
    dispatches: AtomicU64,
    /// Made for FSR: the runtime's side ([`crate::fsr`]); none, for DLSS.
    fsr: Option<crate::fsr::Context>,
    /// Made for XeSS: the runtime's side ([`crate::xess`]).
    xess: Option<crate::xess::Context>,
    /// True when context was created for DLSS Ray Reconstruction.
    rr: bool,
}

fn feature_slot<'a>(rr: bool, sr: &'a Mutex<FeatureSlot>, reconstruction: &'a Mutex<FeatureSlot>) -> &'a Mutex<FeatureSlot> {
    if rr { reconstruction } else { sr }
}

/// Since the start: features made and released, the detour's answers that
/// were not the title's.
static CREATED: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);
static FORCED: AtomicU64 = AtomicU64::new(0);
/// Since the last report: evaluations, failed evaluations or creations,
/// resets asked, dispatches with nothing recorded (no host list or
/// resource), dispatches without an exposure texture, queries by type
/// (phase count, jitter, memory, other), and descriptions not known.
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static RESETS: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);
static NO_EXPOSURE: AtomicU64 = AtomicU64::new(0);
static QUERIES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// The last dispatch's render and output size.
static SIZES: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
/// The jitter passed since the last report: x and y, least and most.
static JITTER: Mutex<Option<[f32; 4]>> = Mutex::new(None);
/// Diagnostics: the pre-exposure passed since the last report, least and
/// most, and how many were not finite.
#[cfg(feature = "diagnostics")]
static PRE_EXPOSURE: Mutex<Option<([f32; 2], u64)>> = Mutex::new(None);

/// Diagnostics: what a dispatch asks, as far as it stays the same from
/// frame to frame: the five resources (colour, depth, motion vectors,
/// exposure, output), the render and output sizes, a reset, and whether
/// the pre-exposure and the frame's time are finite and above 0.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Asked {
    resources: [usize; 5],
    sizes: [u32; 4],
    reset: bool,
    sound: [bool; 2],
}

/// Diagnostics: a line at each dispatch that asks something other than the
/// one before it ([`Asked`]), the first 200: the log then has the frame at
/// which the title changed a resource, asked a reset or passed a value no
/// evaluation can use (a picture that goes black and stays so after a
/// change of scene is one of these, or is not the upscaler's).
#[cfg(feature = "diagnostics")]
fn asked(now: Asked, pre_exposure: f32, frame_ms: f32) {
    static LAST: Mutex<Option<Asked>> = Mutex::new(None);
    static SAID: AtomicU64 = AtomicU64::new(0);
    {
        let mut p = PRE_EXPOSURE.lock().unwrap_or_else(|e| e.into_inner());
        let p = p.get_or_insert(([f32::MAX, f32::MIN], 0));
        if pre_exposure.is_finite() {
            p.0 = [p.0[0].min(pre_exposure), p.0[1].max(pre_exposure)];
        } else {
            p.1 += 1;
        }
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last == Some(now) {
        return;
    }
    let first = last.is_none();
    *last = Some(now);
    drop(last);
    if first || SAID.fetch_add(1, Relaxed) >= 200 {
        return;
    }
    let [colour, depth, vectors, exposure, output] = now.resources;
    tracing::debug!(
        frame = crate::frame::current(),
        colour = format_args!("{colour:#x}"),
        depth = format_args!("{depth:#x}"),
        motion_vectors = format_args!("{vectors:#x}"),
        exposure = format_args!("{exposure:#x}"),
        output = format_args!("{output:#x}"),
        render = format_args!("{}x{}", now.sizes[0], now.sizes[1]),
        upscale = format_args!("{}x{}", now.sizes[2], now.sizes[3]),
        reset = now.reset,
        pre_exposure,
        frame_ms,
        "upscaler: a dispatch asks other than the one before it"
    );
}

fn header_type(desc: *const u8) -> u64 {
    // SAFETY: the title passes a description, its type first.
    unsafe { desc.cast::<u64>().read_unaligned() }
}

fn read<T: Copy>(desc: *const u8, offset: usize) -> T {
    // SAFETY: a field of the description the title passed, by the layout
    // of `ffx_upscale.h`.
    unsafe { desc.add(offset).cast::<T>().read_unaligned() }
}

/// `ffxCreateContext(context, description, allocator)`: a context for the
/// upscaler taken ([`upscaler_of`]), fixed for its life; with the title's
/// own taken (the title took the FidelityFX path itself), for the default.
/// A context is written whatever the runtime answered: the title does not
/// test the result (`gctx_ffx_fsr_create_context_q`).
pub extern "system" fn create_context(context: *mut *mut c_void, desc: *const u8, _alloc: *const c_void) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: create context");
    if context.is_null() || desc.is_null() {
        return FFX_PARAMETER;
    }
    if header_type(desc) != CREATE_UPSCALE {
        once_unknown("create", header_type(desc));
        return FFX_UNKNOWN_DESCTYPE;
    }
    let upscaler = match upscaler_of(taken()) {
        OWN => [DLSS, FSR, DITTO, XESS].into_iter().find(|&u| ready(u)).unwrap_or(DLSS),
        u => u,
    };
    let (fsr, xess, code) = match upscaler {
        FSR | DITTO => {
            let library = if upscaler == DITTO { crate::ffx::Library::Ditto } else { crate::ffx::Library::Amd };
            let (fsr, code) = crate::fsr::create(library, desc);
            (Some(fsr), None, code)
        }
        XESS => {
            let (xess, code) = crate::xess::create(desc);
            (None, Some(xess), code)
        }
        _ => (None, None, FFX_OK),
    };
    let ctx = Context {
        flags: read(desc, 0x10),
        max_render: [read(desc, 0x14), read(desc, 0x18)],
        max_upscale: [read(desc, 0x1C), read(desc, 0x20)],
        feature: Mutex::default(),
        rr_feature: Mutex::default(),
        dispatches: AtomicU64::new(0),
        fsr,
        xess,
        rr: upscaler == DLSS_RR,
    };
    if ctx.rr {
        crate::rrdecode::prepare();
    }
    tracing::info!(
        upscaler = name(upscaler),
        flags = format_args!("{:#x}", ctx.flags),
        hdr = ctx.flags & FFX_HDR != 0,
        depth_inverted = ctx.flags & FFX_DEPTH_INVERTED != 0,
        auto_exposure = ctx.flags & FFX_AUTO_EXPOSURE != 0,
        max_render = format_args!("{}x{}", ctx.max_render[0], ctx.max_render[1]),
        max_upscale = format_args!("{}x{}", ctx.max_upscale[0], ctx.max_upscale[1]),
        "upscaler: the title made its FidelityFX context"
    );
    let max_render = ctx.max_render;
    let max_upscale = ctx.max_upscale;
    let raw = Box::into_raw(Box::new(ctx));
    register_live_context(raw as usize, max_render, max_upscale, upscaler == DLSS_RR);
    // SAFETY: the title's slot for the context.
    unsafe { context.write(raw.cast()) };
    code
}

static LIVE_CONTEXTS: Mutex<Vec<(usize, [u32; 2], [u32; 2])>> = Mutex::new(Vec::new());
static LIVE_MAX_RENDER_DIMS: AtomicU64 = AtomicU64::new(0);
static LIVE_MAX_OUTPUT_DIMS: AtomicU64 = AtomicU64::new(0);
static LAST_DISPATCH_RENDER_DIMS: AtomicU64 = AtomicU64::new(0);
static LAST_DISPATCH_OUTPUT_DIMS: AtomicU64 = AtomicU64::new(0);

fn pack_dims(dims: [u32; 2]) -> u64 {
    (u64::from(dims[0]) << 32) | u64::from(dims[1])
}

fn unpack_dims(packed: u64) -> [u32; 2] {
    [(packed >> 32) as u32, packed as u32]
}

fn sync_live_max_sizes(contexts: &[(usize, [u32; 2], [u32; 2])]) {
    let mut mr = [0u32; 2];
    let mut mo = [0u32; 2];
    for &(_, r, o) in contexts {
        mr[0] = mr[0].max(r[0]);
        mr[1] = mr[1].max(r[1]);
        mo[0] = mo[0].max(o[0]);
        mo[1] = mo[1].max(o[1]);
    }
    LIVE_MAX_RENDER_DIMS.store(pack_dims(mr), std::sync::atomic::Ordering::Release);
    LIVE_MAX_OUTPUT_DIMS.store(pack_dims(mo), std::sync::atomic::Ordering::Release);
    if contexts.is_empty() {
        LAST_DISPATCH_OUTPUT_DIMS.store(0, std::sync::atomic::Ordering::Release);
        LAST_DISPATCH_RENDER_DIMS.store(0, std::sync::atomic::Ordering::Release);
    }
}

fn record_dispatched_sizes(render: [u32; 2], upscale: [u32; 2]) {
    if render[0] == 0 || render[1] == 0 || upscale[0] == 0 || upscale[1] == 0 {
        return;
    }
    LAST_DISPATCH_OUTPUT_DIMS.store(pack_dims(upscale), std::sync::atomic::Ordering::Release);
    LAST_DISPATCH_RENDER_DIMS.store(pack_dims(render), std::sync::atomic::Ordering::Release);
}

fn register_live_context(ptr: usize, render: [u32; 2], output: [u32; 2], rr: bool) {
    let mut guard = LIVE_CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|&(p, _, _)| p != ptr);
    guard.push((ptr, render, output));
    if rr {
        crate::gbuffer::watch(true);
    }
    sync_live_max_sizes(&guard);
}

fn unregister_live_context(ptr: usize) {
    let mut guard = LIVE_CONTEXTS.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|&(p, _, _)| p != ptr);
    sync_live_max_sizes(&guard);
    if guard.is_empty() {
        crate::gbuffer::watch(false);
        crate::gbuffer::clear();
    }
}

/// Release NGX scratch memory only after the submissions already running
/// have finished. Lists still being recorded hold their own feature reference.
fn retire_feature(feature: Arc<Feature>) {
    crate::host::retire(feature);
}

/// Returns the actively dispatched `(render, upscale)` dimensions (clamped up
/// to live context maxima) only when a live upscaler context has dispatched.
pub(crate) fn live_sizes() -> Option<([u32; 2], [u32; 2])> {
    let lr = LIVE_MAX_RENDER_DIMS.load(std::sync::atomic::Ordering::Acquire);
    let lo = LIVE_MAX_OUTPUT_DIMS.load(std::sync::atomic::Ordering::Acquire);
    let dr = LAST_DISPATCH_RENDER_DIMS.load(std::sync::atomic::Ordering::Acquire);
    let do_ = LAST_DISPATCH_OUTPUT_DIMS.load(std::sync::atomic::Ordering::Acquire);
    if lr == 0 || lo == 0 || dr == 0 || do_ == 0 {
        return None;
    }
    let l_render = unpack_dims(lr);
    let d_render = unpack_dims(dr);
    let output = unpack_dims(do_);
    let render = [l_render[0].max(d_render[0]), l_render[1].max(d_render[1])];
    (render[0] > 0 && render[1] > 0 && output[0] > 0 && output[1] > 0).then_some((render, output))
}

/// `ffxDestroyContext(context, allocator)`.
pub extern "system" fn destroy_context(context: *mut *mut c_void, _alloc: *const c_void) -> u32 {
    if context.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = unsafe { context.read() };
    if ctx.is_null() {
        return FFX_PARAMETER;
    }
    unregister_live_context(ctx as usize);
    // SAFETY: made by create_context; the title destroys it once.
    let mut ctx = unsafe { Box::from_raw(ctx.cast::<Context>()) };
    for slot in [&mut ctx.feature, &mut ctx.rr_feature] {
        if let Some(feature) = slot.get_mut().unwrap_or_else(|e| e.into_inner()).feature.take() {
            retire_feature(feature);
        }
    }
    drop(ctx);
    // SAFETY: the title's slot.
    unsafe { context.write(std::ptr::null_mut()) };
    tracing::debug!("upscaler: the title destroyed its FidelityFX context");
    FFX_OK
}

/// FSR's Halton number (`ffx_fsr3upscaler.cpp` `halton`).
fn halton(index: i32, base: i32) -> f32 {
    let (mut f, mut result) = (1.0f32, 0.0f32);
    let mut current = index;
    while current > 0 {
        f /= base as f32;
        result += f * (current % base) as f32;
        current = (current as f32 / base as f32).floor() as i32;
    }
    result
}

/// `ffxQuery(context, description)`: on an FSR context the runtime's
/// answer ([`crate::fsr::query`]), else answered here.
pub extern "system" fn query(context: *mut *mut c_void, desc: *mut u8) -> u32 {
    if desc.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = if context.is_null() { std::ptr::null_mut() } else { unsafe { context.read() } };
    if !ctx.is_null() {
        // SAFETY: made by `create_context`, alive until the title destroys
        // it.
        let ctx = unsafe { &*ctx.cast::<Context>() };
        if let Some(fsr) = &ctx.fsr
            && let Some(code) = crate::fsr::query(fsr, desc)
        {
            let i = match header_type(desc) {
                QUERY_PHASE_COUNT => 0,
                QUERY_JITTER_OFFSET => 1,
                _ => 2,
            };
            QUERIES[i].fetch_add(1, Relaxed);
            return code;
        }
    }
    let desc = desc.cast_const();
    match header_type(desc) {
        QUERY_PHASE_COUNT => {
            QUERIES[0].fetch_add(1, Relaxed);
            let render: u32 = read(desc, 0x10);
            let display: u32 = read(desc, 0x14);
            let out: *mut i32 = read(desc, 0x18);
            if render == 0 || out.is_null() {
                return FFX_PARAMETER;
            }
            // As FSR: 8 times the ratio of pixel areas.
            let count = (8.0f32 * (display as f32 / render as f32).powf(2.0)) as i32;
            // SAFETY: the title's out pointer.
            unsafe { out.write(count) };
            FFX_OK
        }
        QUERY_JITTER_OFFSET => {
            QUERIES[1].fetch_add(1, Relaxed);
            let index: i32 = read(desc, 0x10);
            let count: i32 = read(desc, 0x14);
            let (x, y): (*mut f32, *mut f32) = (read(desc, 0x18), read(desc, 0x20));
            if count <= 0 || x.is_null() || y.is_null() {
                return FFX_PARAMETER;
            }
            let i = index.rem_euclid(count) + 1;
            // SAFETY: the title's out pointers.
            unsafe {
                x.write(halton(i, 2) - 0.5);
                y.write(halton(i, 3) - 0.5);
            }
            FFX_OK
        }
        QUERY_GPU_MEMORY => {
            QUERIES[2].fetch_add(1, Relaxed);
            let out: *mut u64 = read(desc, 0x10);
            if out.is_null() {
                return FFX_PARAMETER;
            }
            // SAFETY: `FfxApiEffectMemoryUsage`: total, aliasable.
            unsafe {
                out.write_unaligned(0);
                out.add(1).write_unaligned(0);
            }
            FFX_OK
        }
        other => {
            QUERIES[3].fetch_add(1, Relaxed);
            once_unknown("query", other);
            FFX_UNKNOWN_DESCTYPE
        }
    }
}

fn once_unknown(call: &str, kind: u64) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::warn!(call, kind = format_args!("{kind:#x}"), "DLSS: a FidelityFX description of a kind not answered (said once)");
    }
}

fn once_failed(what: &str, result: u32) {
    FAILED.fetch_add(1, Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::error!(
            what,
            result = %result_text(result),
            "DLSS: a call failed; the title's upscaled picture is not written (said once; counted)"
        );
    }
}

/// The perf-quality value for a render-to-output ratio. A size on the
/// title's grid ([`GRID`]) lies a little to either side of its mode's
/// ratio.
fn perf_quality(ratio: f32) -> i32 {
    match ratio {
        r if r >= 0.98 => 5,  // DLAA
        r if r >= 0.65 => 2,  // MaxQuality (0.667)
        r if r >= 0.57 => 1,  // Balanced (0.58)
        r if r >= 0.49 => 0,  // MaxPerf (0.5)
        _ => 3,               // UltraPerformance (0.333)
    }
}

/// Inputs prepared for the first RR evaluation if feature creation succeeds.
struct RrCreateInputs {
    render: [u32; 2],
    reactive_bound: bool,
    sampler_scale: f32,
}

/// Makes a feature on `list` for a render size up to `render` and an output
/// of `output`.
fn make_feature(
    ngx: &Ngx,
    ctx: &Context,
    list: *mut c_void,
    render: [u32; 2],
    output: [u32; 2],
    auto_exposure: bool,
    rr_create: Option<RrCreateInputs>,
) -> Result<Feature, (&'static str, u32)> {
    let rr = rr_create.is_some();
    let _zone = larp_tracy::zone!("upscaler: make the feature");
    let mut params = std::ptr::null_mut();
    // SAFETY: the export; it writes the map's pointer.
    let result = unsafe { (ngx.allocate)(&mut params) };
    if !succeeded(result) || params.is_null() {
        return Err(("allocating a parameter map", result));
    }
    let map = Map { params, layout: ngx.layout };
    let quality = perf_quality(render[0] as f32 / output[0].max(1) as f32);
    let mut flags = 0;
    if ctx.flags & FFX_HDR != 0 {
        flags |= DLSS_IS_HDR;
    }
    if ctx.flags & FFX_DISPLAY_RESOLUTION_MV == 0 {
        flags |= DLSS_MV_LOW_RES;
    }
    if ctx.flags & FFX_MV_JITTERED != 0 {
        flags |= DLSS_MV_JITTERED;
    }
    if ctx.flags & FFX_DEPTH_INVERTED != 0 {
        flags |= DLSS_DEPTH_INVERTED;
    }
    if auto_exposure {
        flags |= DLSS_AUTO_EXPOSURE;
    }
    map.set_u32(c"CreationNodeMask", 1);
    map.set_u32(c"VisibilityNodeMask", 1);
    map.set_u32(c"Width", render[0]);
    map.set_u32(c"Height", render[1]);
    map.set_u32(c"OutWidth", output[0]);
    map.set_u32(c"OutHeight", output[1]);
    map.set_i32(c"PerfQualityValue", quality);
    map.set_i32(c"DLSS.Feature.Create.Flags", flags);
    map.set_i32(c"DLSS.Enable.Output.Subrects", 0);
    map.set_i32(c"FreeMemOnReleaseFeature", 1);
    let preset = current_preset(ngx, rr);
    if rr {
        map.set_i32(c"DLSS.Denoise.Mode", 1);
        map.set_u32(c"DLSS.Roughness.Mode", 1);
        map.set_u32(c"DLSS.Use.HW.Depth", 1);
        for (hint, value) in rr_preset_hints(preset) {
            map.set_u32(hint, value);
        }
    } else {
        for hint in [
            c"DLSS.Hint.Render.Preset.DLAA",
            c"DLSS.Hint.Render.Preset.Quality",
            c"DLSS.Hint.Render.Preset.Balanced",
            c"DLSS.Hint.Render.Preset.Performance",
            c"DLSS.Hint.Render.Preset.UltraPerformance",
            c"DLSS.Hint.Render.Preset.UltraQuality",
        ] {
            map.set_u32(hint, preset);
        }
    }
    let mut handle = std::ptr::null_mut();
    let memory = |when| {
        if let Some(host) = crate::host::host() {
            host.log_video_memory(when);
        }
    };
    if let Some(inputs) = rr_create {
        tracing::info!(
            frame = crate::frame::current(),
            wanted_render = ?render,
            ctx_max_render = ?ctx.max_render,
            dispatch_render = ?inputs.render,
            output = ?output,
            perf_quality = quality,
            hinted_preset = %preset_name(rr_render_preset(preset, matches!(quality, 0 | 3))),
            preset_request = %preset_name(preset),
            flags = format_args!("{flags:#x}"),
            alias_share = ?crate::cardmem::alias_share_snapshot(),
            discard_zero = ?crate::barriers::discard_zero_mode(),
            reactive_bound_for_eval = inputs.reactive_bound,
            sampler_scale = inputs.sampler_scale,
            rr_shader_gate = larp_shader::emit::rr_shader_gate(),
            "DLSS Ray Reconstruction: creating feature"
        );
    }
    memory("right before the DLSS feature is made");
    let feature_kind = if rr { NGX_FEATURE_RAY_RECONSTRUCTION } else { NGX_FEATURE_SUPER_SAMPLING };
    // SAFETY: an open host list, a map of the core's and its out pointer.
    let result = unsafe { (ngx.create)(list, feature_kind, params, &mut handle) };
    memory("right after the DLSS feature is made");
    if !succeeded(result) || handle.is_null() {
        // SAFETY: a map from `allocate`.
        unsafe { (ngx.destroy)(params) };
        return Err(("creating the feature", result));
    }
    CREATED.fetch_add(1, Relaxed);
    tracing::info!(
        render = format_args!("{}x{}", render[0], render[1]),
        output = format_args!("{}x{}", output[0], output[1]),
        perf_quality = quality,
        preset = preset_name(preset),
        flags = format_args!("{flags:#x}"),
        ray_reconstruction = rr,
        "DLSS: feature made"
    );
    Ok(Feature {
        handle: handle as usize,
        params: params as usize,
        history: History::default(),
        render,
        output,
        auto_exposure,
        preset,
        camera: Mutex::new([[[0.0; 4]; 4]; 2]),
    })
}

/// A title resource's host copy, made readable as a draw's shader view is
/// (`draw.rs` `readable`): the title hands its upscaler inputs in a layout
/// shaders read them in.
fn input(list: &crate::host::HostList, resource: This) -> Option<*mut c_void> {
    input_resource(list, resource).map(ID3D12Resource::as_raw)
}

/// As [`input`], the host copy itself (for [`crate::fsr`]).
pub(crate) fn input_resource<'a>(list: &crate::host::HostList, resource: This) -> Option<&'a ID3D12Resource> {
    resolved_input(list, resource, crate::resource::alias_of(resource))
}

pub(crate) fn resolved_input<'a>(
    list: &crate::host::HostList,
    resource: This,
    source: Option<This>,
) -> Option<&'a ID3D12Resource> {
    const NON_PIXEL_SHADER_RESOURCE: u32 = 0x40;
    if resource.is_null() {
        return None;
    }
    let aliased = source.is_some_and(|source| crate::texture::alias(list, resource, source));
    #[cfg(feature = "diagnostics")]
    if !aliased
        && let Some(t) = crate::resource::host_resource(resource)
        && crate::texture::title_written(t)
    {
        crate::texture::used(resource);
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = aliased;
    crate::list::uses(list, resource, NON_PIXEL_SHADER_RESOURCE);
    crate::resource::host_resource(resource)
}

/// The output's host copy: the title hands its upscaler an output in the
/// unordered access layout.
fn output(list: &crate::host::HostList, resource: This) -> Option<*mut c_void> {
    output_resource(list, resource).map(ID3D12Resource::as_raw)
}

/// As [`output`], the host copy itself (for [`crate::fsr`]).
pub(crate) fn output_resource<'a>(list: &crate::host::HostList, resource: This) -> Option<&'a ID3D12Resource> {
    const UNORDERED_ACCESS: u32 = 0x8;
    if resource.is_null() {
        return None;
    }
    crate::list::uses(list, resource, UNORDERED_ACCESS);
    crate::resource::host_resource(resource)
}

/// What the card's time in the feature's making and evaluation goes under
/// (`crate::cardzones`).
pub(crate) const CARD_UPSCALING: &str = "layer: DLSS upscaling";

fn parse_reactive_env(value: Option<&str>) -> bool {
    value.is_some_and(|v| matches!(v.trim(), "1" | "on" | "true" | "yes"))
}

fn reactive_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let raw = std::env::var("LARP_DLSS_REACTIVE").ok();
        let on = parse_reactive_env(raw.as_deref());
        tracing::info!(on, "DLSS: title reactive mask as DLSS current-color bias (LARP_DLSS_REACTIVE)");
        on
    })
}

const MASK_READ: u32 = 0x40; // D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
const MASK_OFFSET: usize = 0xD8;
const MASK_STATE: usize = MASK_OFFSET + std::mem::offset_of!(crate::ffx::Resource, state);
const _: () = assert!(MASK_STATE == 0x100);

/// RR and its SR fallback borrow the same title texture. Restore the
/// producer's layout once on drop, including on early returns.
struct RestoreMask<F: Fn(u32, u32)> {
    transition: F,
    before: u32,
}

impl<F: Fn(u32, u32)> Drop for RestoreMask<F> {
    fn drop(&mut self) {
        (self.transition)(MASK_READ, self.before);
    }
}

fn reactive_input<T, F: Fn(u32, u32)>(
    state: Option<u32>,
    placed_alias: bool,
    transition: F,
    input: impl FnOnce() -> Option<T>,
) -> (Option<T>, Option<RestoreMask<F>>) {
    let Some(state) = state else { return (None, None) };
    let Some(before) = crate::ffx::texture_legacy_state(state) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                state = format_args!("{state:#x}"),
                "DLSS: skipping title reactive mask with unsupported texture state (said once)"
            );
        }
        return (None, None);
    };
    // For a format alias the input path copies into an untracked placed
    // texture in COMMON. The producer layout does not describe that copy.
    let restore = (!placed_alias && before & MASK_READ == 0).then(|| {
        transition(before, MASK_READ);
        RestoreMask { transition, before }
    });
    match input() {
        Some(resource) => (Some(resource), restore),
        None => (None, None),
    }
}

/// `ffxDispatch(context, description)`: on an FSR context the runtime's
/// dispatch ([`crate::fsr::dispatch`]), else DLSS evaluated where the
/// title's list stands.
pub extern "system" fn dispatch(context: *mut *mut c_void, desc: *const u8) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: evaluate");
    if context.is_null() || desc.is_null() {
        return FFX_PARAMETER;
    }
    if header_type(desc) != DISPATCH_UPSCALE {
        once_unknown("dispatch", header_type(desc));
        return FFX_UNKNOWN_DESCTYPE;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = unsafe { context.read() };
    if ctx.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: made by `create_context`, alive until the title destroys it.
    let ctx = unsafe { &*ctx.cast::<Context>() };
    let title_list = read::<usize>(desc, 0x10) as This;
    // `FfxApiResource`: the resource first, 0x30 bytes each.
    let resource = |offset: usize| read::<usize>(desc, offset) as This;
    let (color, depth, vectors, exposure, out) =
        (resource(0x18), resource(0x48), resource(0x78), resource(0xA8), resource(0x138));
    // The title's FSR reactive mask (fog, particles) and the state it names for it.
    let reactive = if reactive_on() { resource(MASK_OFFSET) } else { std::ptr::null_mut() };
    let reactive_state: u32 = read(desc, MASK_STATE);
    let mut jitter: [f32; 2] = [read(desc, 0x168), read(desc, 0x16C)];
    // Sanitize non-finite inputs before DLSS evaluation so a single NaN/Inf
    // cannot poison temporal history (pink/white artifact blobs).
    for j in &mut jitter {
        if !j.is_finite() {
            *j = 0.0;
        }
    }
    if ctx.fsr.is_none() && ctx.xess.is_none() && NGX.get().is_some_and(|ngx| ngx.negate_jitter) {
        jitter = [-jitter[0], -jitter[1]];
    }
    let mut scale: [f32; 2] = [read(desc, 0x170), read(desc, 0x174)];
    for s in &mut scale {
        if !s.is_finite() || *s == 0.0 {
            *s = 1.0;
        }
    }
    let render: [u32; 2] = [read(desc, 0x178), read(desc, 0x17C)];
    let upscale: [u32; 2] = [read(desc, 0x180), read(desc, 0x184)];
    let raw_frame_ms: f32 = read(desc, 0x190);
    let frame_ms: f32 = if raw_frame_ms.is_finite() && raw_frame_ms >= 0.0 {
        raw_frame_ms
    } else {
        16.667
    };
    let raw_pre_exposure: f32 = read(desc, 0x194);
    let pre_exposure: f32 = if raw_pre_exposure.is_finite() && raw_pre_exposure > 0.0 {
        raw_pre_exposure
    } else {
        1.0
    };
    let reset = read::<u8>(desc, 0x198) != 0;
    let dispatch_flags: u32 = read(desc, 0x1AC);
    if dispatch_flags != 0 && ctx.fsr.is_none() && ctx.xess.is_none() {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(flags = format_args!("{dispatch_flags:#x}"), "DLSS: a dispatch has FidelityFX flags DLSS has no input for (said once)");
        }
    }
    for (i, v) in render.iter().chain(&upscale).enumerate() {
        SIZES[i].store(*v, Relaxed);
    }
    {
        let mut j = JITTER.lock().unwrap_or_else(|e| e.into_inner());
        let j = j.get_or_insert([f32::MAX, f32::MIN, f32::MAX, f32::MIN]);
        *j = [j[0].min(jitter[0]), j[1].max(jitter[0]), j[2].min(jitter[1]), j[3].max(jitter[1])];
    }
    {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::debug!(
                render = format_args!("{}x{}", render[0], render[1]),
                upscale = format_args!("{}x{}", upscale[0], upscale[1]),
                jitter = format_args!("{} {}", jitter[0], jitter[1]),
                motion_scale = format_args!("{} {}", scale[0], scale[1]),
                frame_ms,
                pre_exposure,
                reset,
                exposure_given = !exposure.is_null(),
                upscaler = if ctx.fsr.is_some() {
                    "FSR"
                } else if ctx.xess.is_some() {
                    "XeSS"
                } else {
                    "DLSS"
                },
                "upscaler: the title's first upscaler dispatch"
            );
        }
    }
    #[cfg(feature = "diagnostics")]
    asked(
        Asked {
            resources: [color, depth, vectors, exposure, out].map(|r| r as usize),
            sizes: [render[0], render[1], upscale[0], upscale[1]],
            reset,
            sound: [pre_exposure.is_finite() && pre_exposure > 0.0, frame_ms.is_finite() && frame_ms > 0.0],
        },
        pre_exposure,
        frame_ms,
    );
    record_dispatched_sizes(render, upscale);
    crate::list::with_state(title_list, |list, _| crate::barriers::flush(list));
    if let Some(fsr) = &ctx.fsr {
        return crate::fsr::dispatch(fsr, ctx.flags, desc, title_list);
    }
    if let Some(xess) = &ctx.xess {
        let mut code = FFX_ERROR;
        let mut ran = false;
        crate::list::with_state(title_list, |list, state| {
            ran = true;
            let asked = crate::xess::Dispatch {
                color,
                depth,
                vectors,
                exposure,
                output: out,
                jitter,
                vectors_scale: scale,
                render,
                upscale,
                pre_exposure,
                reset,
            };
            if crate::xess::dispatch(xess, list, state, &asked).is_err() {
                return;
            }
            code = FFX_OK;
            crate::dlssfg::dispatched(
                list,
                title_list,
                &crate::dlssfg::Dispatched {
                    depth,
                    vectors,
                    render,
                    upscale,
                    vectors_scale: scale,
                    jitter,
                    reset,
                    planes: [read(desc, 0x19C), read(desc, 0x1A0)],
                    fov: read(desc, 0x1A4),
                    depth_inverted: ctx.flags & FFX_DEPTH_INVERTED != 0,
                    vectors_jittered: ctx.flags & FFX_MV_JITTERED != 0,
                    vectors_at_output: ctx.flags & FFX_DISPLAY_RESOLUTION_MV != 0,
                },
            );
            if let Some(out_raw) = output(list, out) {
                crate::sharpen::record(list, state, out_raw, ctx.flags & FFX_HDR != 0);
            }
        });
        if !ran {
            SKIPPED.fetch_add(1, Relaxed);
        }
        if code == FFX_OK {
            EVALUATED.fetch_add(1, Relaxed);
            if reset {
                RESETS.fetch_add(1, Relaxed);
            }
        } else {
            FAILED.fetch_add(1, Relaxed);
            crate::dlssfg::missed_upscale(ran.then_some(title_list));
        }
        return code;
    }
    let Some(ngx) = NGX.get() else {
        crate::list::with_state(title_list, |_, _| crate::dlssfg::missed_upscale(Some(title_list)));
        return FFX_ERROR;
    };
    let dispatch = ctx.dispatches.fetch_add(1, Relaxed).wrapping_add(1);
    let mut code = FFX_ERROR;
    let mut ran = false;
    let (title_depth, title_vectors) = (depth, vectors);
    let planes: [f32; 2] = [read(desc, 0x19C), read(desc, 0x1A0)];
    let fov: f32 = read(desc, 0x1A4);
    let depth_inverted = ctx.flags & FFX_DEPTH_INVERTED != 0;
    crate::list::with_state(title_list, |list, state| {
        ran = true;
        let found = (input(list, color), input(list, depth), input(list, vectors), output(list, out));
        let (Some(color), Some(depth), Some(vectors), Some(out)) = found else {
            SKIPPED.fetch_add(1, Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    colour = found.0.is_some(),
                    depth = found.1.is_some(),
                    motion_vectors = found.2.is_some(),
                    output = found.3.is_some(),
                    "DLSS: a dispatch recorded nothing; a resource the title named has no host copy (false), and the \
                     output keeps what it had (said once; counted)"
                );
            }
            return;
        };
        let exposure = input(list, exposure);
        if exposure.is_none() {
            NO_EXPOSURE.fetch_add(1, Relaxed);
        }
        list.mark_work();
        let raw = list.list.as_raw();
        let wanted_render = [ctx.max_render[0].max(render[0]), ctx.max_render[1].max(render[1])];
        let rr_inputs = ctx.rr.then(|| rr_inputs(render, planes, fov, depth_inverted));
        let rr_reason = rr_inputs.as_ref().and_then(|inputs| inputs.as_ref().err().copied());
        let rr_inputs = rr_inputs.and_then(Result::ok);
        let rr_targets = rr_inputs.as_ref().map(|(guides, _)| guides.targets.map(|t| input_resource(list, t)));
        let guide_sizes = rr_targets.unwrap_or([None; 3]).map(|target| target.map(|target| {
            // SAFETY: input_resource keeps the host texture alive for this list.
            let desc = unsafe { target.GetDesc() };
            [desc.Width, u64::from(desc.Height)]
        }));
        let fail_rr = |why: &'static str, result: Option<u32>| {
            if !RR_BROKEN.swap(true, Relaxed) {
                tracing::warn!(
                    active = ?render,
                    create = ?wanted_render,
                    output = ?upscale,
                    guides = ?guide_sizes,
                    ngx = ?result.map(result_text),
                    "{}", rr_broke_message(why, rr_rt_blend_active())
                );
            }
        };
        let try_rr = rr_inputs.is_some() && crate::gbuffer::guides_cover(guide_sizes, render);
        if ctx.rr {
            rr_fell_back(rr_reason.or_else(|| (!try_rr).then_some("a guide is missing or smaller than the scene")));
        }
        if rr_inputs.is_some() && !try_rr {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(active = ?render, create = ?wanted_render, output = ?upscale, guides = ?guide_sizes,
                "DLSS Ray Reconstruction: a guide is missing or smaller than the scene; using Super Resolution");
            }
        }
        crate::cardzones::own(list, "layer: upscaler (DLSS)");
        // Keep the reactive mask readable for both evaluations, then restore via RAII.
        let mask_state = (!reactive.is_null() && crate::resource::host_side(reactive).is_some())
            .then_some(reactive_state);
        let mask_alias = mask_state.and_then(|_| crate::resource::alias_of(reactive));
        let (mask, restore_mask) = reactive_input(
            mask_state,
            mask_alias.is_some(),
            |from, to| crate::barriers::title_transition(list, reactive as usize, u32::MAX, from, to),
            || resolved_input(list, reactive, mask_alias).map(ID3D12Resource::as_raw),
        );
        {
            static GIVEN: AtomicBool = AtomicBool::new(false);
            if mask.is_some() && !GIVEN.swap(true, Relaxed) {
                tracing::info!("DLSS: the title's reactive mask is passed on (opt-in via LARP_DLSS_REACTIVE=1)");
            }
        }
        crate::barriers::flush(list);
        let evaluated = evaluate_with_sr_fallback(try_rr, |rr| {
            let wanted_preset = current_preset(ngx, rr);
            let (feature, old) = {
                // A transient SR fallback must leave the RR allocation alone. When RR
                // resumes, the history tracker still resets across missing motion vectors.
                let mut slot = feature_slot(rr, &ctx.feature, &ctx.rr_feature)
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let auto_exposure = ctx.flags & FFX_AUTO_EXPOSURE != 0 || exposure.is_none();
                let size_ok = |made: [u32; 2], asked: [u32; 2]| {
                    if rr {
                        made == asked
                    } else {
                        asked[0] <= made[0] && asked[1] <= made[1]
                    }
                };
                let fits = slot.feature.as_ref().is_some_and(|f| {
                    f.output == upscale
                        && size_ok(f.render, if rr { wanted_render } else { render })
                        && (f.auto_exposure || !auto_exposure)
                        && f.preset == wanted_preset
                });
                let asked = (wanted_render, upscale, auto_exposure, wanted_preset);
                if fits {
                    (slot.feature.clone(), None)
                } else if slot.refused == Some(asked) {
                    (None, slot.feature.take())
                } else {
                    crate::cardzones::own(list, CARD_UPSCALING);
                    let made = {
                        let rr_create = rr.then(|| RrCreateInputs {
                            render,
                            reactive_bound: mask.is_some(),
                            sampler_scale: render_scale(),
                        });
                        let _held = lock();
                        list.foreign(|| make_feature(ngx, ctx, raw, wanted_render, upscale, auto_exposure, rr_create))
                    };
                    state.after_foreign(list);
                    slot.refused = made.is_err().then_some(asked);
                    let feature = match made {
                        Ok(feature) => Some(Arc::new(feature)),
                        Err((why, result)) => {
                            if rr {
                                fail_rr(why, Some(result));
                            } else {
                                once_failed(why, result);
                            }
                            None
                        }
                    };
                    let old = std::mem::replace(&mut slot.feature, feature.clone());
                    (feature, old)
                }
            };
            if let Some(old) = old {
                retire_feature(old);
            }
            let feature = feature?;
            list.hold(Box::new(feature.clone()));
            let guides = if rr {
                let Some([Some(albedo), Some(normals), Some(specular)]) = rr_targets else { return None };
                let (guides, camera) = rr_inputs.as_ref()?;
                match crate::rrdecode::record(
                    list,
                    [albedo, normals, specular],
                    guides.albedo_srgb,
                    render,
                    input_resource(list, title_depth),
                    planes,
                    depth_inverted,
                    camera,
                ) {
                    Ok(outputs) => Some(outputs),
                    Err(why) => {
                        fail_rr(why, None);
                        state.after_foreign(list);
                        return None;
                    }
                }
            } else {
                None
            };
            let map = Map { params: feature.params as *mut Params, layout: ngx.layout };
            crate::cardzones::own(list, CARD_UPSCALING);
            let (result, reset) = {
                let _held = lock();
                if feature.history.skipped(dispatch) && !reset {
                    // Said for the first few: a release build counts resets nowhere else.
                    static SAID: AtomicU64 = AtomicU64::new(0);
                    if SAID.fetch_add(1, Relaxed) < 3 {
                        tracing::info!(
                            dispatch,
                            "DLSS: history restarted, the upscaler did not get the dispatch before this one (said 3 times at most)"
                        );
                    }
                }
                let reset = feature.history.needs_reset(dispatch, reset);
                if let (Some((outputs, has_hit)), Some((_, camera))) = (&guides, &rr_inputs) {
                    let mut kept = feature.camera.lock().unwrap_or_else(|e| e.into_inner());
                    *kept = *camera;
                    bind_rr_guide_params(
                        &map,
                        [outputs.albedo.as_raw(), outputs.specular.as_raw(), outputs.normal_roughness.as_raw()],
                        outputs.hit_distance.as_raw(),
                        crate::rrhit::wanted(),
                        *has_hit,
                        &*kept,
                    );
                }
                map.set_resource(c"Color", color);
                map.set_resource(c"Output", out);
                map.set_resource(c"Depth", depth);
                map.set_resource(c"MotionVectors", vectors);
                map.set_resource(c"ExposureTexture", exposure.unwrap_or(std::ptr::null_mut()));
                map.set_resource(c"DLSS.Input.Bias.Current.Color.Mask", mask.unwrap_or(std::ptr::null_mut()));
                map.set_f32(c"Jitter.Offset.X", jitter[0]);
                map.set_f32(c"Jitter.Offset.Y", jitter[1]);
                map.set_f32(c"MV.Scale.X", if scale[0] == 0.0 { 1.0 } else { scale[0] });
                map.set_f32(c"MV.Scale.Y", if scale[1] == 0.0 { 1.0 } else { scale[1] });
                map.set_i32(c"Reset", i32::from(reset));
                map.set_f32(c"Sharpness", 0.0);
                map.set_u32(c"DLSS.Render.Subrect.Dimensions.Width", render[0]);
                map.set_u32(c"DLSS.Render.Subrect.Dimensions.Height", render[1]);
                map.set_f32(c"DLSS.Pre.Exposure", if pre_exposure == 0.0 { 1.0 } else { pre_exposure });
                map.set_f32(c"DLSS.Exposure.Scale", 1.0);
                map.set_f32(c"FrameTimeDeltaInMsec", frame_ms);
                // SAFETY: an open host list, a live feature and its map.
                let result = list.foreign(|| unsafe { (ngx.evaluate)(raw, feature.handle as *const c_void, map.params, std::ptr::null()) });
                feature.history.evaluated(dispatch, result);
                (result, reset)
            };
            // Restore title recording state before a possible SR retry.
            state.after_foreign(list);
            if succeeded(result) {
                Some((rr, reset))
            } else {
                if rr {
                    fail_rr("DLSSD evaluation failed", Some(result));
                } else {
                    once_failed("evaluating", result);
                }
                None
            }
        }, || {
            // SAFETY: a device status query. Order any partial RR UAV writes before SR.
            let healthy = crate::host::host().is_some_and(|host| unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
            if healthy {
                crate::barriers::compute_uav(list);
            }
            healthy
        });
        // Restore the reactive mask to the title's state before sharpening/FG.
        drop(restore_mask);
        if let Some((rr, reset)) = evaluated {
            EVALUATED.fetch_add(1, Relaxed);
            RECONSTRUCTED.fetch_add(u64::from(rr), Relaxed);
            RESETS.fetch_add(u64::from(reset), Relaxed);
            code = FFX_OK;
            crate::sharpen::record(list, state, out, ctx.flags & FFX_HDR != 0);
            // The frame's depth, motion vectors and camera, for the frame
            // generated at its present.
            crate::dlssfg::dispatched(
                list,
                title_list,
                &crate::dlssfg::Dispatched {
                    depth: title_depth,
                    vectors: title_vectors,
                    render,
                    upscale,
                    vectors_scale: scale,
                    jitter,
                    reset,
                    planes: [read(desc, 0x19C), read(desc, 0x1A0)],
                    fov: read(desc, 0x1A4),
                    depth_inverted: ctx.flags & FFX_DEPTH_INVERTED != 0,
                    vectors_jittered: ctx.flags & FFX_MV_JITTERED != 0,
                    vectors_at_output: ctx.flags & FFX_DISPLAY_RESOLUTION_MV != 0,
                },
            );
        }
        crate::cardzones::own(list, crate::cardzones::AFTER_UPSCALER);
    });
    if !ran {
        SKIPPED.fetch_add(1, Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                list = format_args!("{:#x}", title_list as usize),
                "DLSS: a dispatch recorded nothing; the list the title named has no host list, and the output keeps \
                 what it had (said once; counted)"
            );
        }
    }
    if code != FFX_OK {
        crate::dlssfg::missed_upscale(ran.then_some(title_list));
    }
    code
}

const RR_NO_CAMERA: &str = "no matching camera record (camera hook)";

static RR_FELL_BACK: Mutex<Option<&'static str>> = Mutex::new(None);
static RR_BROKEN: AtomicBool = AtomicBool::new(false);
static RECONSTRUCTED: AtomicU64 = AtomicU64::new(0);

fn rr_fell_back(why: Option<&'static str>) {
    let was = std::mem::replace(&mut *RR_FELL_BACK.lock().unwrap_or_else(|e| e.into_inner()), why);
    if was != why {
        match why {
            Some(why) => tracing::info!("DLSS Ray Reconstruction: Super Resolution fallback ({why})"),
            None => tracing::info!("DLSS Ray Reconstruction: active"),
        }
    }
}

fn rr_broke_message(why: &'static str, blend_active: bool) -> String {
    if blend_active {
        format!(
            "DLSS Ray Reconstruction failed ({why}); falling back to DLSS Super Resolution \
             (RT denoiser bypass remains active until restart)"
        )
    } else {
        format!("DLSS Ray Reconstruction failed ({why}); falling back to DLSS Super Resolution")
    }
}

fn rr_broke(why: &'static str) {
    if !RR_BROKEN.swap(true, Relaxed) {
        tracing::warn!("{}", rr_broke_message(why, rr_rt_blend_active()));
    }
}

fn rr_inputs(
    render: [u32; 2],
    planes: [f32; 2],
    fov: f32,
    depth_inverted: bool,
) -> Result<(crate::gbuffer::Guides, [[[f32; 4]; 4]; 2]), &'static str> {
    if RR_BROKEN.load(Relaxed) {
        return Err("a ray reconstruction call failed earlier in the run");
    }
    if crate::rrdecode::failed() {
        rr_broke("the guide decode pass failed to compile");
        return Err("a ray reconstruction call failed earlier in the run");
    }
    if !crate::rrdecode::ready() {
        return Err("the guide decode pass is not compiled yet");
    }
    let guides = crate::gbuffer::guides(render)?;
    let camera = crate::dlssfg::camera_matrices(planes, fov, depth_inverted)
        .ok_or(RR_NO_CAMERA)?;
    Ok((guides, camera))
}

fn evaluate_with_sr_fallback<T>(
    rr: bool,
    mut attempt: impl FnMut(bool) -> Option<T>,
    device_healthy: impl FnOnce() -> bool,
) -> Option<T> {
    let first = attempt(rr);
    if first.is_none() && rr && device_healthy() {
        return attempt(false);
    }
    first
}

/// Explicitly sets `DLSSD.SpecularHitDistance` on the persistent NGX parameter map every
/// evaluation, clearing it to `null_mut()` whenever the hit-distance guide is disabled or
/// unavailable for the current frame so stale bindings never persist across frames or resizes (P1-RR1).
/// Populates all Ray Reconstruction guide resources and camera pointers on the persistent NGX
/// parameter map, unconditionally writing `DLSSD.SpecularHitDistance` (to `null_mut()` whenever
/// the hit-distance guide is disabled or unavailable) so stale bindings never persist (P1-RR1).
fn bind_rr_guide_params(
    map: &Map,
    guides: [*mut c_void; 3],
    hit_distance_raw: *mut c_void,
    wanted: bool,
    has_hit: bool,
    camera: &[[[f32; 4]; 4]; 2],
) {
    map.set_resource(c"DLSS.Input.DiffuseAlbedo", guides[0]);
    map.set_resource(c"DLSS.Input.SpecularAlbedo", guides[1]);
    map.set_resource(c"GBuffer.Normals", guides[2]);
    let hit = if wanted && has_hit {
        hit_distance_raw
    } else {
        std::ptr::null_mut()
    };
    map.set_resource(c"DLSSD.SpecularHitDistance", hit);
    let [to_view, to_clip] = camera;
    map.set_pointer(c"WorldToViewMatrix", to_view.as_ptr().cast());
    map.set_pointer(c"ViewToClipMatrix", to_clip.as_ptr().cast());
}

#[cfg(test)]
mod tests {
    use super::{GRID, History, MAX_TILES, lit_scale, parse_negate_jitter, scaled_size};

    const NGX_SUCCESS: u32 = 1;
    const NGX_FAIL: u32 = 0xBAD0_0000;

    #[test]
    fn failed_rr_retries_sr_on_the_same_dispatch() {
        let mut calls = Vec::new();
        let output = super::evaluate_with_sr_fallback(true, |rr| {
            calls.push(rr);
            (!rr).then_some("SR output")
        }, || true);
        assert_eq!(calls, [true, false]);
        assert_eq!(output, Some("SR output"));
    }

    #[test]
    fn sr_fallback_uses_a_separate_feature_slot() {
        use super::{FeatureSlot, feature_slot};
        use std::sync::Mutex;

        let sr = Mutex::new(FeatureSlot::default());
        let rr = Mutex::new(FeatureSlot::default());
        let denied_rr = ([1280, 720], [1920, 1080], true, 5);
        let result = super::evaluate_with_sr_fallback(true, |reconstruction| {
            let mut slot = feature_slot(reconstruction, &sr, &rr).lock().unwrap();
            assert!(slot.refused.is_none());
            if reconstruction {
                slot.refused = Some(denied_rr);
                None
            } else {
                Some(())
            }
        }, || true);
        assert_eq!(result, Some(()));
        assert_eq!(feature_slot(true, &sr, &rr).lock().unwrap().refused, Some(denied_rr));
        assert!(sr.lock().unwrap().refused.is_none());
    }

    #[test]
    fn rr_success_or_device_removal_never_retries() {
        for (output, healthy) in [(Some("RR output"), true), (None, false)] {
            let mut calls = Vec::new();
            assert_eq!(super::evaluate_with_sr_fallback(true, |rr| {
                calls.push(rr);
                output
            }, || healthy), output);
            assert_eq!(calls, [true]);
        }
    }

    #[test]
    fn negate_jitter_flag_trims_environment_whitespace() {
        assert!(parse_negate_jitter(Some("negate")));
        assert!(parse_negate_jitter(Some(" negate \r\n")));
        assert!(!parse_negate_jitter(None));
        assert!(!parse_negate_jitter(Some("")));
        assert!(!parse_negate_jitter(Some("on")));
        assert!(!parse_negate_jitter(Some("NEGATE")));
    }

    fn rendered(width: i32, height: i32, scale: f64) -> (i32, i32) {
        scaled_size(width, height, lit_scale(width, height, scale))
    }

    #[test]
    fn native_render_sizes_cap_the_long_side_at_4096() {
        // Tile columns beyond 255 overlapped the row bits.
        for (width, height, expected) in [
            (5120, 1440, (4096, 1152)),
            (5120, 2160, (4096, 1728)),
            (5120, 2880, (4096, 2304)),
            (1440, 5120, (1152, 4096)),
            (2160, 5120, (1728, 4096)),
            (5120, 5120, (4096, 4096)),
            (4096, 1440, (4096, 1440)),
            (4097, 1440, (4096, 1440)),
        ] {
            assert_eq!(rendered(width, height, 1.0), expected, "{width}x{height}");
        }
        assert_eq!(rendered(7680, 2160, 2.0 / 3.0), (4096, 1152));
    }

    #[test]
    fn render_scale_reports_the_lighting_cap_to_samplers() {
        use super::{
            ASKED_SCALE, EFFECTIVE_SCALE, NOT_TAKEN, Relaxed, SCALE_NOT_TAKEN, TAKEN, ask_scale, mode_picked,
            render_scale, render_size,
        };

        const CHILD: &str = "LARP_TEST_RENDER_SCALE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", std::thread::current().name().unwrap()])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
            return;
        }

        ASKED_SCALE.store(1.0_f32.to_bits(), Relaxed);
        assert_eq!(render_scale(), 1.0);
        for (width, height) in [(1280, 720), (1920, 1080), (2560, 1440), (3840, 2160)] {
            assert_eq!(render_size(width, height), rendered(width, height, 1.0));
            assert_eq!(EFFECTIVE_SCALE.load(Relaxed), SCALE_NOT_TAKEN);
        }
        assert_eq!((render_size(5120, 1440), render_scale()), ((4096, 1152), 0.8));
        assert_eq!(EFFECTIVE_SCALE.load(Relaxed), 0.8_f32.to_bits());
        assert_eq!((render_size(4096, 1440), render_scale()), ((4096, 1440), 1.0));
        assert_eq!(EFFECTIVE_SCALE.load(Relaxed), SCALE_NOT_TAKEN);

        let quality = 0.77_f32;
        ask_scale(f64::from(quality));
        TAKEN.store(u64::from(quality.to_bits()), Relaxed);
        assert_eq!(render_size(3840, 2160), rendered(3840, 2160, f64::from(quality)));
        assert_eq!(render_scale(), quality);
        assert_eq!(EFFECTIVE_SCALE.load(Relaxed), SCALE_NOT_TAKEN);
        ask_scale(1.0);
        assert_eq!(render_scale(), 1.0);
        TAKEN.store(NOT_TAKEN, Relaxed);

        assert_eq!((render_size(5120, 1440), render_scale()), ((4096, 1152), 0.8));
        mode_picked(7, 7);
        assert_eq!(render_scale(), 0.8);
        mode_picked(7, 6);
        assert_eq!(EFFECTIVE_SCALE.load(Relaxed), SCALE_NOT_TAKEN);
        assert_eq!(render_scale(), 1.0);
    }

    #[test]
    fn the_last_lighting_tile_round_trips_through_the_packed_index() {
        for (width, height) in [(5120, 1440), (5120, 2160), (7680, 2160), (7680, 4320), (2160, 5120), (2160, 7680)] {
            for scale in [1.0, 0.95, 0.81, 0.8, 0.77, 0.58, 1.0 / 3.0] {
                let (w, h) = rendered(width, height, scale);
                assert_eq!((w % GRID, h % GRID), (0, 0));
                let tile = [(w - 1) / GRID, (h - 1) / GRID];
                assert!(tile.iter().all(|&t| t < MAX_TILES), "{width}x{height} at {scale}: {w}x{h}");
                let listed = tile[1] << 8 | tile[0];
                assert_eq!([listed & 0xff, listed >> 8], tile);
            }
        }
    }

    #[test]
    fn render_sizes_within_the_lighting_limit_keep_the_original_grid_rounding() {
        for (width, height, native) in [
            (1920, 1080, (1920, 1072)),
            (2560, 1440, (2560, 1440)),
            (3440, 1440, (3440, 1440)),
            (3840, 2160, (3840, 2160)),
        ] {
            assert_eq!(rendered(width, height, 1.0), native);
            for scale in [1.0, 0.77, 2.0 / 3.0, 0.58, 0.5, 1.0 / 3.0] {
                assert_eq!(rendered(width, height, scale), scaled_size(width, height, scale));
            }
        }
        assert_eq!(rendered(5120, 1440, f64::from(0.77f32)), (3936, 1104));
        assert_eq!(rendered(5120, 1440, f64::from(2.0f32 / 3.0)), (3408, 960));
        assert_eq!(rendered(5120, 1440, f64::from(0.58f32)), (2976, 832));
        assert_eq!(rendered(5120, 1440, 0.5), (2560, 720));
    }

    #[test]
    fn a_missed_dispatch_resets_history_once() {
        let history = History::default();
        assert!(history.needs_reset(1, false));
        history.evaluated(1, NGX_SUCCESS);
        assert!(!history.needs_reset(2, false));
        // Dispatch 2 has no host list or input, so NGX never sees it.
        assert!(history.needs_reset(3, false));
        history.evaluated(3, NGX_SUCCESS);
        assert!(!history.needs_reset(4, false));
    }

    #[test]
    fn a_failed_camera_cut_is_retried_on_the_next_evaluation() {
        let history = History::default();
        history.evaluated(1, NGX_SUCCESS);
        assert!(history.needs_reset(2, true));
        history.evaluated(2, NGX_FAIL);
        assert!(history.needs_reset(3, false));
        history.evaluated(3, NGX_FAIL);
        assert!(history.needs_reset(4, false));
        history.evaluated(4, NGX_SUCCESS);
        assert!(!history.needs_reset(5, false));
        assert!(History::default().needs_reset(5, false));
    }

    #[test]
    fn only_a_history_a_dispatch_does_not_follow_counts_as_skipped() {
        let history = History::default();
        // A new feature and one whose evaluation failed have no history to skip from.
        assert!(!history.skipped(1));
        history.evaluated(1, NGX_SUCCESS);
        assert!(!history.skipped(2));
        assert!(history.skipped(3));
        history.evaluated(3, NGX_FAIL);
        assert!(!history.skipped(4));
    }

    #[test]
    fn reactive_mask_defaults_off_and_accepts_explicit_opt_in() {
        use super::parse_reactive_env;
        assert!(!parse_reactive_env(None));
        assert!(!parse_reactive_env(Some("0")));
        assert!(!parse_reactive_env(Some("false")));
        assert!(!parse_reactive_env(Some("")));
        assert!(parse_reactive_env(Some("1")));
        assert!(parse_reactive_env(Some("on")));
        assert!(parse_reactive_env(Some("true")));
        assert!(parse_reactive_env(Some("yes")));
        assert!(parse_reactive_env(Some(" 1 ")));
    }
}

/// The report's line (diagnostics builds): what was counted since the last.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    if NGX.get().is_none() && !crate::fsr::ready(crate::ffx::Library::Amd) && !crate::fsr::ready(crate::ffx::Library::Ditto) {
        return;
    }
    let per = |v: &AtomicU64| v.swap(0, Relaxed) as f64 / frames;
    let jitter = JITTER.lock().unwrap_or_else(|e| e.into_inner()).take();
    let jitter = jitter.map_or("none".to_owned(), |j| format!("x {:.3}..{:.3}, y {:.3}..{:.3}", j[0], j[1], j[2], j[3]));
    let s: Vec<u32> = SIZES.iter().map(|v| v.load(Relaxed)).collect();
    let pre = PRE_EXPOSURE.lock().unwrap_or_else(|e| e.into_inner()).take();
    let pre = pre.map_or("none".to_owned(), |(p, bad)| format!("{}..{}, {bad} not finite", p[0], p[1]));
    let fsr = crate::fsr::report(frames);
    tracing::debug!(
        "  upscaler (LARP_UPSCALER) per frame: DLSS {:.2} evaluated, {:.2} failed, {:.2} resets, {:.2} dispatches \
         with nothing recorded (no host list or resource), {:.2} without an exposure texture; {fsr}; queries {:.2} \
         phase counts, {:.2} jitters, {:.2} memory, {:.2} other; jitter passed {jitter}; pre-exposure passed {pre}; \
         last render {}x{}, output {}x{}; since the start {} DLSS features made, {} released, {} mode picks answered \
         with FidelityFX",
        per(&EVALUATED),
        per(&FAILED),
        per(&RESETS),
        per(&SKIPPED),
        per(&NO_EXPOSURE),
        per(&QUERIES[0]),
        per(&QUERIES[1]),
        per(&QUERIES[2]),
        per(&QUERIES[3]),
        s[0],
        s[1],
        s[2],
        s[3],
        CREATED.load(Relaxed),
        RELEASED.load(Relaxed),
        FORCED.load(Relaxed),
    );
}

#[cfg(test)]
mod rr_tests {
    use super::*;

    #[test]
    fn rr_preset_parsing_and_fallback_when_ngx_unavailable() {
        assert_eq!(parse_rr_preset("default"), Some(0));
        assert_eq!(parse_rr_preset("auto"), Some(0));
        assert_eq!(parse_rr_preset("D"), Some(4));
        assert_eq!(parse_rr_preset("e"), Some(5));
        assert_eq!(parse_rr_preset("F"), Some(6));
        assert_eq!(parse_rr_preset("invalid"), None);

        assert!(!ready(DLSS_RR));
        assert!(startup_rr_shader_gate_for(true, false, true, DLSS_RR));
        assert!(!startup_rr_shader_gate_for(false, false, true, DLSS_RR));
        assert!(!startup_rr_shader_gate_for(true, true, true, DLSS_RR));
        assert!(!startup_rr_shader_gate_for(true, false, false, DLSS_RR));
        assert!(!startup_rr_shader_gate_for(true, false, true, DLSS));

        assert!(rr_toggle_notice(DLSS, DLSS_RR, true, true, false, false, false).is_none());
        assert!(rr_toggle_notice(DLSS_RR, DLSS, false, true, true, false, false).is_none());
        assert!(rr_toggle_notice(DLSS, DLSS_RR, true, false, false, true, false).is_none());
        let to_rr = rr_toggle_notice(DLSS, DLSS_RR, true, true, false, true, false).unwrap();
        assert!(to_rr.contains("takes effect on next start"));
        let away_rr = rr_toggle_notice(DLSS_RR, DLSS, false, true, true, true, true).unwrap();
        assert!(away_rr.contains("RT denoiser bypass remains active until restart"));
        assert!(rr_toggle_notice(DLSS_RR, DLSS, false, true, false, true, false).is_none());
        assert!(rr_toggle_notice(DLSS, FSR, false, true, false, true, true).is_none());

        let broke_bypass = rr_broke_message("DLSSD evaluation failed", true);
        assert!(broke_bypass.contains("Super Resolution (RT denoiser bypass remains active until restart)"));
        assert!(!broke_bypass.contains("  "));
        let broke_plain = rr_broke_message("DLSSD evaluation failed", false);
        assert!(!broke_plain.contains("bypass"));
        assert!(!broke_plain.contains("  "));

        ask_upscaler(Some(DLSS_RR));
        assert_ne!(asked_upscaler(), DLSS_RR);
        assert!(!startup_rr_shader_gate());
        assert!(!larp_shader::emit::latch_rr_shader_gate(startup_rr_shader_gate()));
        assert!(!larp_shader::emit::latch_rr_shader_gate(true));
        assert!(!larp_shader::emit::rr_shader_gate());
        assert!(!rr_rt_blend_active());
        assert_eq!(larp_shader::emit::rr_rt_blend_for(Some(0.0), larp_shader::emit::rr_shader_gate()), None);
        assert!(larp_shader::emit::rr_rt_blend_excluded_hashes().is_empty());
        ask_upscaler(None);

        for _ in 0..120 {
            rr_fell_back(Some(RR_NO_CAMERA));
        }
        assert!(!RR_BROKEN.load(Relaxed));
        rr_fell_back(None);
        assert_eq!(*RR_FELL_BACK.lock().unwrap_or_else(|e| e.into_inner()), None);
        assert!(!RR_BROKEN.load(Relaxed));
    }

    #[test]
    fn rr_hit_distance_param_explicitly_clears_persistent_ngx_map_when_missing_or_unwanted() {
        use std::collections::HashMap;
        use std::ffi::{CStr, c_void};

        #[repr(C)]
        struct FakeParams {
            head: Params,
            entries: HashMap<String, usize>,
        }

        unsafe extern "C" fn fake_set_d3d12(params: *mut Params, name: *const u8, value: *mut c_void) {
            let fake = unsafe { &mut *(params as *mut FakeParams) };
            let key = unsafe { CStr::from_ptr(name.cast()) }.to_string_lossy().into_owned();
            fake.entries.insert(key, value as usize);
        }

        unsafe extern "C" fn fake_set_ptr(params: *mut Params, name: *const u8, value: *const c_void) {
            let fake = unsafe { &mut *(params as *mut FakeParams) };
            let key = unsafe { CStr::from_ptr(name.cast()) }.to_string_lossy().into_owned();
            fake.entries.insert(key, value as usize);
        }

        let mut vtable = [0usize; 17];
        let layout = LAYOUTS[0];
        vtable[layout.set_d3d12] = fake_set_d3d12 as *const () as usize;
        vtable[layout.set_pointer] = fake_set_ptr as *const () as usize;
        let mut fake = FakeParams {
            head: Params { vtable: vtable.as_ptr() },
            entries: HashMap::new(),
        };
        let map = Map { params: (&raw mut fake.head), layout };

        let guides = [0xA100usize as *mut c_void, 0xA200usize as *mut c_void, 0xA300usize as *mut c_void];
        let camera = [[[0.0f32; 4]; 4]; 2];
        let tex_a = 0x1000_1000usize as *mut c_void;
        let tex_b = 0x2000_2000usize as *mut c_void;
        let tex_c = 0x3000_3000usize as *mut c_void;

        // Frame 1: valid guide -> binds guides, camera matrices, and tex_a.
        bind_rr_guide_params(&map, guides, tex_a, true, true, &camera);
        assert_eq!(fake.entries.get("DLSS.Input.DiffuseAlbedo").copied(), Some(guides[0] as usize));
        assert_eq!(fake.entries.get("DLSSD.SpecularHitDistance").copied(), Some(tex_a as usize));
        assert_eq!(fake.entries.get("WorldToViewMatrix").copied(), Some(camera[0].as_ptr() as usize));

        // Frame 2: failed snapshot -> MUST explicitly clear persistent map entry to null (not retain tex_a).
        bind_rr_guide_params(&map, guides, tex_a, true, false, &camera);
        assert_eq!(fake.entries.get("DLSSD.SpecularHitDistance").copied(), Some(0));

        // Frame 3: valid guide after recovery -> binds tex_b.
        bind_rr_guide_params(&map, guides, tex_b, true, true, &camera);
        assert_eq!(fake.entries.get("DLSSD.SpecularHitDistance").copied(), Some(tex_b as usize));

        // Frame 4: resize allocates new output tex_c, followed by failed snapshot -> clears to null.
        bind_rr_guide_params(&map, guides, tex_c, true, true, &camera);
        assert_eq!(fake.entries.get("DLSSD.SpecularHitDistance").copied(), Some(tex_c as usize));
        bind_rr_guide_params(&map, guides, tex_c, true, false, &camera);
        assert_eq!(fake.entries.get("DLSSD.SpecularHitDistance").copied(), Some(0));

        // Frame 5: wanted=false even with has_hit=true -> explicitly null.
        bind_rr_guide_params(&map, guides, tex_c, true, true, &camera);
        bind_rr_guide_params(&map, guides, tex_c, false, true, &camera);
        assert_eq!(fake.entries.get("DLSSD.SpecularHitDistance").copied(), Some(0));
    }

    #[test]
    fn rr_preset_hints_select_preset_e_on_balanced_and_above_and_honor_explicit_override() {
        let default_hints = rr_preset_hints(0);
        assert_eq!(
            default_hints,
            [
                (c"RayReconstruction.Hint.Render.Preset.DLAA", 5),
                (c"RayReconstruction.Hint.Render.Preset.UltraQuality", 5),
                (c"RayReconstruction.Hint.Render.Preset.Quality", 5),
                (c"RayReconstruction.Hint.Render.Preset.Balanced", 5),
                (c"RayReconstruction.Hint.Render.Preset.Performance", 6),
                (c"RayReconstruction.Hint.Render.Preset.UltraPerformance", 6),
            ]
        );

        // Explicit LARP_DLSS_RR_PRESET overrides (d=4, e=5, f=6) apply uniformly to all 6 modes.
        for explicit in [4u32, 5, 6] {
            let hints = rr_preset_hints(explicit);
            assert!(hints.iter().all(|&(_, v)| v == explicit));
            assert_eq!(hints.len(), 6);
        }
    }

    #[test]
    fn reactive_mask_rejects_unsupported_states() {
        for state in [None, Some(0), Some(1 << 7), Some(1 << 6), Some(0x8000_0004), Some(2 | 4)] {
            let (input, restore) = super::reactive_input::<u32, _>(
                state,
                false,
                |_, _| panic!("unexpected barrier"),
                || panic!("unexpected input"),
            );
            assert_eq!(input, None);
            assert!(restore.is_none());
        }
    }

    #[test]
    fn reactive_mask_alias_and_compute_read_skip_transitions() {
        let (input, restore) = super::reactive_input(
            Some(crate::ffx::STATE_UNORDERED_ACCESS),
            true,
            |_, _| panic!("producer state does not apply to placed alias"),
            || Some(7),
        );
        assert_eq!(input, Some(7));
        assert!(restore.is_none());

        for state in [4, 4 | 8, 4 | 16] {
            let (input, restore) = super::reactive_input(
                Some(state),
                false,
                |_, _| panic!("unexpected barrier"),
                || Some(7),
            );
            assert_eq!(input, Some(7));
            assert!(restore.is_none());
        }
    }

    #[test]
    fn reactive_mask_transitions_and_raii_restores_on_drop_or_missing_input() {
        use std::cell::RefCell;
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Step {
            Barrier(u32, u32),
            Lookup,
            Eval,
        }
        use Step::*;
        for (state, before) in [(1, 0), (2, 8), (8, 0x80), (16, 0x800), (32, 0x400), (256, 4), (512, 0x10)] {
            for found in [false, true] {
                let trace = RefCell::new(Vec::new());
                {
                    let (input, restore) = super::reactive_input(
                        Some(state),
                        false,
                        |from, to| trace.borrow_mut().push(Barrier(from, to)),
                        || {
                            trace.borrow_mut().push(Lookup);
                            found.then_some(7)
                        },
                    );
                    if !found {
                        assert_eq!(input, None);
                        assert!(restore.is_none());
                    } else {
                        assert_eq!(input, Some(7));
                        assert!(restore.is_some());
                        trace.borrow_mut().push(Eval);
                    }
                }
                let expected = if found {
                    vec![
                        Barrier(before, super::MASK_READ),
                        Lookup,
                        Eval,
                        Barrier(super::MASK_READ, before),
                    ]
                } else {
                    vec![
                        Barrier(before, super::MASK_READ),
                        Lookup,
                        Barrier(super::MASK_READ, before),
                    ]
                };
                assert_eq!(*trace.borrow(), expected, "state={state:#x} found={found}");
            }
        }
    }
}
