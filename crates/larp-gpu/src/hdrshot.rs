//! HDR screenshots for the launcher's HDR calibration (F11 in play): the scene before the tone mapping,
//! saved so that the launcher can tone map it again with any calibration, live, as the game would.
//!
//! The tone mapping's replacement (`7c649c422f6208e4.pixel.hdr.hlsl`) draws, while a shot is taken, the
//! scene it would tone map instead of its picture: tone mapper 10 the ungraded scene, 11 the scene through
//! the game's own grade (the two the grade strength blends), each times [`SCALE`] nits, with a marker in
//! the top left corner so the frame that shows it is known. The picture before the interface planes (the
//! HUD-less one) is read back at the present, decoded (PQ, BT.2020) to the tone mapping's own units (AP1,
//! 1.0 the paper white) and, both read, saved as `<LARP_HDR_SHOTS>\hdr-<unix seconds>.lhdr`:
//!
//! - `LHDR` and the version (u32, 1), the width and height (u32), the paper white and peak in nits at the
//!   shot (f32, as the settings stood);
//! - the ungraded scene, then the graded one: width x height x RGB, half floats, rows top first.
//!
//! The two marked frames flash on the screen. Only where the tone mapping runs (HDR on, the tone mapper
//! not off, at the start) and the picture is HDR10.
//!
//! Before them, the same press saves the frame as it is shown (the HUD in it, the tone mapping as set) to
//! `LARP_SCREENSHOTS` as `larp <date> <time>`: in HDR a `.jxr` (JPEG XR, scRGB half floats, as Windows'
//! Game Bar saves HDR captures: Photos, browsers and editors show it in HDR) and a `.png` tone mapped to SDR
//! beside it; in SDR the `.png` alone.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// Nits per unit of the scene in a shot's frames (the scene's brightest, some 100 units, fits PQ's 10,000).
const SCALE: f32 = 100.0;
/// The widest a saved shot is (it is shrunk by a whole factor to fit).
const MAX_WIDTH: u32 = 1280;
/// Frames a shot waits for its marked frames before it gives up.
const PATIENCE: u32 = 90;

/// 0 none, 3 the frame as shown wanted (the screenshot), then 1 the ungraded scene, 2 the graded one.
static STAGE: AtomicU8 = AtomicU8::new(0);
static WAITED: AtomicU32 = AtomicU32::new(0);
/// The ungraded scene, read (width, height, RGB).
static FIRST: Mutex<Option<(u32, u32, Vec<f32>)>> = Mutex::new(None);

/// The folder shots go to: `LARP_HDR_SHOTS` (the launcher's `hdrcalibration`).
fn folder() -> Option<std::path::PathBuf> {
    std::env::var_os("LARP_HDR_SHOTS").map(std::path::PathBuf::from)
}

/// The shot key: an HDR screenshot over the next frames.
pub fn key() {
    if STAGE.load(Relaxed) != 0 {
        return;
    }
    WAITED.store(0, Relaxed);
    *FIRST.lock().unwrap_or_else(|e| e.into_inner()) = None;
    STAGE.store(3, Relaxed);
}

/// After the screenshot: the calibration's two frames, where the tone mapping runs.
fn calibration_next() {
    if crate::tonemap::wanted() && folder().is_some() {
        STAGE.store(1, Relaxed);
        tracing::info!("HDR screenshot: the scene for the launcher's calibration (two frames flash)");
    } else {
        STAGE.store(0, Relaxed);
    }
}

/// Whether the present reads the frame as shown back (the screenshot).
pub(crate) fn final_wanted() -> bool {
    STAGE.load(Relaxed) == 3
}

/// Whether the present reads the picture before the planes back (the calibration's scene).
pub(crate) fn calibrating() -> bool {
    matches!(STAGE.load(Relaxed), 1 | 2)
}

/// The tone mapper the replacement draws with while a shot is taken.
pub(crate) fn tone_mapper() -> Option<f32> {
    match STAGE.load(Relaxed) {
        1 => Some(10.0),
        2 => Some(11.0),
        _ => None,
    }
}

/// Whether the present reads its picture back for a shot.
pub(crate) fn reading() -> bool {
    STAGE.load(Relaxed) != 0
}

fn pq_to_nits(v: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let p = v.clamp(0.0, 1.0).powf(1.0 / M2);
    10000.0 * ((p - C1).max(0.0) / (C2 - C3 * p)).powf(1.0 / M1)
}

/// BT.2020 (D65) to AP1 (D60, Bradford): the inverse of the replacement's AP1 to BT.2020.
const BT2020_TO_AP1: [[f32; 3]; 3] = [
    [0.974_895, 0.019_599, 0.005_506],
    [0.002_180, 0.995_535, 0.002_285],
    [0.004_797, 0.024_530, 0.970_673],
];

fn to_scene(word: u32) -> [f32; 3] {
    let c = [word & 0x3ff, (word >> 10) & 0x3ff, (word >> 20) & 0x3ff].map(|v| pq_to_nits(v as f32 / 1023.0));
    BT2020_TO_AP1.map(|row| (row[0] * c[0] + row[1] * c[1] + row[2] * c[2]) / SCALE)
}

/// Takes the picture read back at a present (the copy done), if a shot waits for it.
pub(crate) fn take(buffer: &ID3D12Resource, footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT) {
    let stage = STAGE.load(Relaxed);
    if !matches!(stage, 1 | 2) {
        return;
    }
    if WAITED.fetch_add(1, Relaxed) > PATIENCE {
        STAGE.store(0, Relaxed);
        tracing::warn!("HDR screenshot: not taken; the tone mapping did not draw the scene (a menu or a loading screen?)");
        return;
    }
    let f = footprint.Footprint;
    if f.Format != DXGI_FORMAT_R10G10B10A2_UNORM {
        STAGE.store(0, Relaxed);
        tracing::warn!(format = f.Format.0, "HDR screenshot: not taken; the picture is not HDR10");
        return;
    }
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished (the present's list is waited for when read back); the mapping spans the
    // footprint's rows.
    let image = unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let pitch = f.RowPitch as usize;
        let rows = std::slice::from_raw_parts(data.cast::<u8>(), pitch * f.Height as usize);
        let word = |x: u32, y: u32| {
            let at = y as usize * pitch + x as usize * 4;
            u32::from_le_bytes([rows[at], rows[at + 1], rows[at + 2], rows[at + 3]])
        };
        // The marker: red for the ungraded scene, blue for the graded (some 1,000 nits).
        let m = to_scene(word(1, 1));
        let marked = if stage == 1 { m[0] > 5.0 && m[2] < 1.0 } else { m[2] > 5.0 && m[0] < 1.0 };
        let image = marked.then(|| {
            let k = f.Width.div_ceil(MAX_WIDTH).max(1);
            let (w, h) = (f.Width / k, f.Height / k);
            let mut out = Vec::with_capacity((w * h * 3) as usize);
            for y in 0..h {
                for x in 0..w {
                    let mut sum = [0.0f32; 3];
                    for dy in 0..k {
                        for dx in 0..k {
                            let (px, py) = (x * k + dx, y * k + dy);
                            // The marker's corner takes its neighbours' colour.
                            let c = to_scene(if px < 4 && py < 4 { word(4, 4) } else { word(px, py) });
                            for i in 0..3 {
                                sum[i] += c[i];
                            }
                        }
                    }
                    out.extend(sum.map(|s| s / (k * k) as f32));
                }
            }
            (w, h, out)
        });
        buffer.Unmap(0, None);
        image
    };
    let Some(image) = image else { return };
    if stage == 1 {
        *FIRST.lock().unwrap_or_else(|e| e.into_inner()) = Some(image);
        STAGE.store(2, Relaxed);
        return;
    }
    STAGE.store(0, Relaxed);
    let Some(first) = FIRST.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    let values = crate::tonemap::constants();
    let game_nits = f32::from_bits(values[crate::tonemap::Field::GameNits as usize]);
    let peak = f32::from_bits(values[crate::tonemap::Field::PeakNits as usize]);
    std::thread::spawn(move || save(first, image, game_nits, peak));
}

fn half(v: f32) -> u16 {
    let v = if v.is_finite() { v.clamp(0.0, 65000.0) } else { 0.0 };
    let bits = v.to_bits();
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let man = bits & 0x7f_ffff;
    if exp <= 0 {
        if exp < -10 {
            return 0;
        }
        let m = (man | 0x80_0000) >> (1 - exp);
        return ((m + 0x1000) >> 13) as u16;
    }
    if exp >= 31 {
        return 0x7bff;
    }
    let h = ((exp as u32) << 10) | (man >> 13);
    (h + ((man >> 12) & 1)) as u16
}

fn save(first: (u32, u32, Vec<f32>), second: (u32, u32, Vec<f32>), game_nits: f32, peak: f32) {
    let Some(dir) = folder() else { return };
    if first.0 != second.0 || first.1 != second.1 {
        tracing::warn!("HDR screenshot: not saved; the picture changed size between its frames");
        return;
    }
    let _ = std::fs::create_dir_all(&dir);
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let path = dir.join(format!("hdr-{secs}.lhdr"));
    let mut bytes = Vec::with_capacity(24 + first.2.len() * 4);
    bytes.extend_from_slice(b"LHDR");
    for v in [1u32, first.0, first.1] {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes.extend_from_slice(&game_nits.to_le_bytes());
    bytes.extend_from_slice(&peak.to_le_bytes());
    for v in first.2.iter().chain(&second.2) {
        bytes.extend_from_slice(&half(*v).to_le_bytes());
    }
    match std::fs::write(&path, &bytes) {
        Ok(()) => tracing::info!(path = %path.display(), width = first.0, height = first.1, "HDR screenshot: saved, for the launcher's HDR calibration"),
        Err(e) => tracing::warn!(path = %path.display(), error = %e, "HDR screenshot: not saved"),
    }
}

// ---------------------------------------------------------------- the screenshot (the frame as shown)

/// The folder screenshots go to: `LARP_SCREENSHOTS` (the install's `screenshots`).
fn shots_folder() -> Option<std::path::PathBuf> {
    std::env::var_os("LARP_SCREENSHOTS").map(std::path::PathBuf::from)
}

/// `larp YYYY-MM-DD HH-MM-SS` (UTC) for the file names.
fn stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Days to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("larp {y:04}-{m:02}-{d:02} {:02}-{:02}-{:02}", rem / 3600, rem / 60 % 60, rem % 60)
}

/// BT.2020 to BT.709, both linear.
const BT2020_TO_709: [[f32; 3]; 3] = [
    [1.660_49, -0.587_64, -0.072_85],
    [-0.124_55, 1.132_9, -0.008_35],
    [-0.018_15, -0.100_58, 1.118_73],
];

fn srgb(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let e = if v <= 0.003_130_8 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
    (e * 255.0 + 0.5) as u8
}

/// Takes the frame as shown, read back at a present (the copy done): saved, and the calibration next.
pub(crate) fn take_final(buffer: &ID3D12Resource, footprint: &D3D12_PLACED_SUBRESOURCE_FOOTPRINT) {
    if STAGE.load(Relaxed) != 3 {
        return;
    }
    calibration_next();
    let Some(dir) = shots_folder() else {
        tracing::warn!("screenshot: not taken; no folder (LARP_SCREENSHOTS)");
        return;
    };
    let f = footprint.Footprint;
    let (w, h, pitch) = (f.Width as usize, f.Height as usize, f.RowPitch as usize);
    let hdr = f.Format == DXGI_FORMAT_R10G10B10A2_UNORM;
    let sdr8 = matches!(
        f.Format,
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB | DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
    );
    if !hdr && !sdr8 {
        tracing::warn!(format = f.Format.0, "screenshot: not taken; a picture format not read");
        return;
    }
    let bgr = matches!(f.Format, DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB);
    let mut data = std::ptr::null_mut();
    // SAFETY: the copy finished (the present's list is waited for when read back); the mapping spans the rows.
    let rows: Vec<u8> = unsafe {
        if buffer.Map(0, None, Some(&mut data)).is_err() {
            return;
        }
        let v = std::slice::from_raw_parts(data.cast::<u8>(), pitch * h).to_vec();
        buffer.Unmap(0, None);
        v
    };
    let values = crate::tonemap::constants();
    let paper = f32::from_bits(values[crate::tonemap::Field::GameNits as usize]).max(80.0);
    let peak = f32::from_bits(values[crate::tonemap::Field::PeakNits as usize]).max(paper);
    let _ = std::fs::create_dir_all(&dir);
    let base = dir.join(stamp());
    std::thread::spawn(move || {
        let word = |x: usize, y: usize| {
            let at = y * pitch + x * 4;
            u32::from_le_bytes([rows[at], rows[at + 1], rows[at + 2], rows[at + 3]])
        };
        let mut png = Vec::with_capacity(w * h * 3);
        if !hdr {
            for y in 0..h {
                for x in 0..w {
                    let p = &rows[y * pitch + x * 4..][..3];
                    if bgr { png.extend([p[2], p[1], p[0]]) } else { png.extend_from_slice(p) }
                }
            }
            crate::capture::write_png(&base.with_extension("png"), w as u32, h as u32, png);
            return;
        }
        // HDR10: PQ BT.2020 to linear BT.709 nits; scRGB (1.0 = 80 nits) for the JPEG XR, and an SDR picture
        // (the brightest channel through an extended Reinhard: paper white at half, the peak at white, hue kept).
        let wr = peak / paper;
        let mut scrgb = Vec::with_capacity(w * h * 8);
        for y in 0..h {
            for x in 0..w {
                let v = word(x, y);
                let c = [v & 0x3ff, (v >> 10) & 0x3ff, (v >> 20) & 0x3ff].map(|c| pq_to_nits(c as f32 / 1023.0));
                let n = BT2020_TO_709.map(|r| r[0] * c[0] + r[1] * c[1] + r[2] * c[2]);
                for ch in n {
                    scrgb.extend_from_slice(&half_signed(ch / 80.0).to_le_bytes());
                }
                scrgb.extend_from_slice(&0x3c00u16.to_le_bytes());
                let m = n.iter().fold(0.0f32, |a, &b| a.max(b)) / paper;
                let k = if m > 1e-6 { (m * (1.0 + m / (wr * wr)) / (1.0 + m)) / m } else { 0.0 };
                png.extend(n.map(|ch| srgb(ch / paper * k)));
            }
        }
        crate::capture::write_png(&base.with_extension("png"), w as u32, h as u32, png);
        match write_jxr(&base.with_extension("jxr"), w as u32, h as u32, &scrgb) {
            Ok(()) => tracing::info!(path = %base.with_extension("jxr").display(), "screenshot: saved in HDR (JPEG XR) and SDR (PNG)"),
            Err(e) => tracing::warn!(error = %e, "screenshot: the HDR picture (JPEG XR) not saved; the SDR one (PNG) is"),
        }
    });
}

/// A half float of `v`, its sign kept (scRGB holds colours outside BT.709 as negatives).
fn half_signed(v: f32) -> u16 {
    if v < 0.0 { 0x8000 | half(-v) } else { half(v) }
}

/// Writes 64bpp RGBA half-float scRGB pixels as a JPEG XR file, through Windows' imaging component.
fn write_jxr(path: &std::path::Path, w: u32, h: u32, pixels: &[u8]) -> windows::core::Result<()> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    let wide: Vec<u16> = path.as_os_str().encode_wide_nul();
    // SAFETY: COM on this thread of ours; the factory's own objects; `pixels` is h rows of w * 8 bytes.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let stream = factory.CreateStream()?;
        stream.InitializeFromFilename(windows::core::PCWSTR(wide.as_ptr()), windows::Win32::Foundation::GENERIC_WRITE.0)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatWmp, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let mut frame: Option<IWICBitmapFrameEncode> = None;
        let mut props: Option<windows::Win32::System::Com::StructuredStorage::IPropertyBag2> = None;
        encoder.CreateNewFrame(&mut frame, &mut props)?;
        let frame = frame.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        frame.Initialize(props.as_ref())?;
        frame.SetSize(w, h)?;
        let mut format = GUID_WICPixelFormat64bppRGBAHalf;
        frame.SetPixelFormat(&mut format)?;
        if format != GUID_WICPixelFormat64bppRGBAHalf {
            return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
        }
        frame.WritePixels(h, w * 8, pixels)?;
        frame.Commit()?;
        encoder.Commit()?;
    }
    Ok(())
}

trait WideNul {
    fn encode_wide_nul(&self) -> Vec<u16>;
}
impl WideNul for std::ffi::OsStr {
    fn encode_wide_nul(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(Some(0)).collect()
    }
}

// SDR pictures of a frame for its bug bundle.
fn hdr10_nits(word: u32) -> [f32; 3] {
    let c = [word & 0x3ff, (word >> 10) & 0x3ff, (word >> 20) & 0x3ff].map(|c| pq_to_nits(c as f32 / 1023.0));
    BT2020_TO_709.map(|r| r[0] * c[0] + r[1] * c[1] + r[2] * c[2])
}

fn is_hdr10_format(format: DXGI_FORMAT) -> bool {
    matches!(format, DXGI_FORMAT_R10G10B10A2_UNORM | DXGI_FORMAT_R10G10B10A2_TYPELESS)
}

fn is_sdr8_format(format: DXGI_FORMAT) -> bool {
    matches!(
        format,
        DXGI_FORMAT_R8G8B8A8_UNORM
            | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
            | DXGI_FORMAT_R8G8B8A8_TYPELESS
            | DXGI_FORMAT_B8G8R8A8_UNORM
            | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
            | DXGI_FORMAT_B8G8R8A8_TYPELESS
    )
}

pub(crate) fn active_hdr_nits() -> (f32, f32) {
    let values = crate::tonemap::constants();
    let game_nits = f32::from_bits(values[crate::tonemap::Field::GameNits as usize]).max(80.0);
    let peak = f32::from_bits(values[crate::tonemap::Field::PeakNits as usize]).max(game_nits);
    (game_nits, peak)
}

/// Linear BT.709 nits tone mapped to 8-bit sRGB: the brightest channel through an extended Reinhard,
/// paper white at half and `white_ratio` (peak over paper) at white, the hue kept.
fn sdr_from_nits(n: [f32; 3], paper: f32, white_ratio: f32) -> [u8; 3] {
    let m = n.iter().fold(0.0f32, |a, &b| a.max(b)) / paper;
    let k = if m > 1e-6 { (m * (1.0 + m / (white_ratio * white_ratio)) / (1.0 + m)) / m } else { 0.0 };
    n.map(|ch| srgb(ch / paper * k))
}

fn is_bgr8_format(format: DXGI_FORMAT) -> bool {
    matches!(format, DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB | DXGI_FORMAT_B8G8R8A8_TYPELESS)
}

/// Whether a frame in `format` can be turned into an SDR picture.
pub(crate) fn readable(format: DXGI_FORMAT) -> bool {
    is_hdr10_format(format) || is_sdr8_format(format)
}

/// A frame read back as 8-bit sRGB RGB rows, shrunk by a whole factor to at most `max_width` wide:
/// SDR as shown, HDR10 tone mapped as the screenshot's SDR picture is. `None` for any other format.
#[allow(clippy::too_many_arguments)]
pub(crate) fn sdr_picture(
    rows: &[u8],
    width: usize,
    height: usize,
    pitch: usize,
    format: DXGI_FORMAT,
    paper: f32,
    peak: f32,
    max_width: usize,
) -> Option<(u32, u32, Vec<u8>)> {
    let hdr = is_hdr10_format(format);
    if !hdr && !is_sdr8_format(format) {
        return None;
    }
    let bgr = is_bgr8_format(format);
    let k = width.div_ceil(max_width.max(1)).max(1);
    let (w, h) = (width / k, height / k);
    let paper = paper.max(1.0);
    let white_ratio = (peak / paper).max(1.0);
    let mut out = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            let mut sum = [0.0f32; 3];
            for dy in 0..k {
                for dx in 0..k {
                    let at = (y * k + dy) * pitch + (x * k + dx) * 4;
                    let p = &rows[at..at + 4];
                    let c = if hdr {
                        hdr10_nits(u32::from_le_bytes([p[0], p[1], p[2], p[3]]))
                    } else if bgr {
                        [p[2], p[1], p[0]].map(f32::from)
                    } else {
                        [p[0], p[1], p[2]].map(f32::from)
                    };
                    for i in 0..3 {
                        sum[i] += c[i];
                    }
                }
            }
            let mean = sum.map(|v| v / (k * k) as f32);
            if hdr {
                out.extend(sdr_from_nits(mean, paper, white_ratio));
            } else {
                out.extend(mean.map(|v| (v + 0.5) as u8));
            }
        }
    }
    Some((w as u32, h as u32, out))
}

