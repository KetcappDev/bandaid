// The player's own picture behind the panels, decoded by Windows (WIC). (An Open window of its own, `browse`, is
// not here: this crate has no `Win32_UI_Controls_Dialogs`, and a new feature would change the crate's symbols and so
// its profile-guided build. The settings menu (`larp_hle`'s `settings::oplite`) opens the shell's own window instead
// and hands the path over ([`keep`]).)
//! The player's own picture behind every oplite panel: the file picked in
//! the menu (kept in `oplite-background.txt` beside the layer's other data),
//! else `background.png` or `.jpg` next to `larp.exe` or one folder up.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::core::HSTRING;

/// RGB pixels, rows top to bottom.
pub(crate) struct Image {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Vec<[u8; 3]>,
}

impl Image {
    /// The pixel for `(x, y)` of a panel `w` x `h`: the picture sized to
    /// fill the panel, its shape and its middle kept.
    pub(crate) fn fit(&self, x: u32, y: u32, w: u32, h: u32) -> [u8; 3] {
        let k = (w as f32 / self.width as f32).max(h as f32 / self.height as f32);
        let at = |p: u32, panel: u32, image: u32| {
            let v = (p as f32 + 0.5 - panel as f32 / 2.0) / k + image as f32 / 2.0;
            (v.max(0.0) as u32).min(image - 1)
        };
        self.pixels[(at(y, h, self.height) * self.width + at(x, w, self.width)) as usize]
    }
}

const NAMES: [&str; 6] =
    ["background.png", "background.jpg", "background.jpeg", "background.bmp", "background.webp", "background.gif"];

/// Where the picked file's path is kept: beside the layer's other data, else beside `larp.exe`.
fn picked_file() -> Option<PathBuf> {
    let dir = std::env::var_os("LARP_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok()?.parent().map(Path::to_path_buf))?;
    Some(dir.join("oplite-background.txt"))
}

/// Keeps `path` as the picture for this and the next starts.
pub(crate) fn keep(path: &Path) {
    if let Some(file) = picked_file()
        && let Err(e) = std::fs::write(&file, path.to_string_lossy().as_bytes())
    {
        tracing::warn!("menu background: the pick was not kept: {e}");
    }
}

/// The picked file, else a `background.*` in the build's folder.
fn find() -> Option<PathBuf> {
    let kept = picked_file().and_then(|file| std::fs::read_to_string(file).ok()).map(|text| PathBuf::from(text.trim()));
    if let Some(path) = kept.filter(|path| path.is_file()) {
        return Some(path);
    }
    let exe = std::env::current_exe().ok()?;
    let bin = exe.parent()?;
    [Some(bin), bin.parent()]
        .into_iter()
        .flatten()
        .flat_map(|folder| NAMES.map(|name| folder.join(name)))
        .find(|path| path.is_file())
}

/// Reads the picture, on a thread of its own (COM's apartment is the thread's).
pub(crate) fn load() -> Option<Image> {
    let Some(path) = find() else {
        tracing::warn!("menu background: no picture picked, and no background.png or background.jpg in the build's folder");
        return None;
    };
    std::thread::spawn(move || match decode(&path) {
        Ok(image) => Some(image),
        Err(e) => {
            tracing::warn!("menu background: {} not read: {e}", path.display());
            None
        }
    })
    .join()
    .ok()
    .flatten()
}

/// Widest and highest kept: a larger picture is made smaller first.
const LIMIT: u32 = 2048;

pub(crate) fn decode(path: &Path) -> windows::core::Result<Image> {
    // SAFETY: COM calls on this thread with live arguments; the buffer is
    // `stride * height` bytes, which CopyPixels is told.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
        let decoder = factory.CreateDecoderFromFilename(
            &HSTRING::from(path),
            None,
            GENERIC_READ,
            WICDecodeMetadataCacheOnDemand,
        )?;
        let frame = decoder.GetFrame(0)?;
        let (mut width, mut height) = (0, 0);
        frame.GetSize(&mut width, &mut height)?;
        let shrink = (LIMIT as f32 / width.max(height).max(1) as f32).min(1.0);
        let (width, height) = (((width as f32 * shrink) as u32).max(1), ((height as f32 * shrink) as u32).max(1));
        let scaler = factory.CreateBitmapScaler()?;
        scaler.Initialize(&frame, width, height, WICBitmapInterpolationModeFant)?;
        // Converted after the scaler, which may hand on another channel order.
        let converter = factory.CreateFormatConverter()?;
        converter.Initialize(&scaler, &GUID_WICPixelFormat32bppRGBA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
        let mut bytes = vec![0u8; (width * height * 4) as usize];
        converter.CopyPixels(std::ptr::null(), width * 4, &mut bytes)?;
        let pixels = bytes.chunks_exact(4).map(|p| [p[0], p[1], p[2]]).collect();
        Ok(Image { width, height, pixels })
    }
}
