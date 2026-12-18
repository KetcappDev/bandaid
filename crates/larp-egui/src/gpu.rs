//! A small Direct3D 12 painter for egui's triangles, as Dear ImGui's DX12 backend is: one root signature (two
//! constants, the screen's size in points; one view of a texture; a linear, clamped sampler), a pipeline a
//! back-buffer format and way of blending, a scissor a mesh, egui's textures in a shader-visible heap of their own.
//!
//! Two ways of blending. egui's meshes (the menu, the caller's corner panel): premultiplied colours, blended (ONE,
//! INV_SRC_ALPHA) in the back buffer's own (gamma) space. The panels' meshes, between `scene::Straight` marks: straight
//! colours as the old ImGui drawing gave its vertices, blended as it blended them (SRC_ALPHA, INV_SRC_ALPHA): where the
//! card can view a fully typed back buffer in another format of its family (D3D12 OPTIONS3
//! CastingFullyTypedFormatSupported) and the back buffer has an sRGB twin (8-bit ones; not R10G10B10A2), through its
//! `_SRGB` view with the vertex colours made linear first (the old `colours_to_linear`, byte to byte), i.e. in linear
//! light; else in gamma space. `LARP_UI_LINEAR=0` keeps them in gamma space, as the old drawing's switch did.
//!
//! The triangles go into upload memory, a slot of it a frame built ([`Gpu::prepare`]), and are drawn from there
//! ([`Gpu::record`]) for as many presents as the frame stays the same. A slot is written again only when the
//! presents since it was last drawn are at least the frames in flight; what is let go (a texture, a grown buffer, a
//! texture's upload) is kept as long. Textures are sent up with copies recorded before the drawing on the same list.
//!
//! Shaders are compiled at the start with the system's compiler (`d3dcompiler_47.dll`, shader model 5.0).

use std::collections::HashMap;
use std::ffi::c_void;

use egui::epaint::{ClippedPrimitive, ImageData, Primitive, TextureId, Vertex};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::scene::Painted;

/// The shaders: points to clip space; egui's (`ps`): the vertex colour (sRGB, premultiplied) times the texture's
/// texel, no change of space; the panels' (`ps_straight`): the vertex colour (straight) with its alpha times the
/// texel's (their texture is white, its coverage in alpha), as ImGui's shader with its white atlas.
const SHADER: &str = r#"
cbuffer Screen : register(b0) { float2 size; };
struct In { float2 pos : POSITION; float2 uv : TEXCOORD0; float4 colour : COLOR0; };
struct Out { float4 pos : SV_Position; float2 uv : TEXCOORD0; float4 colour : COLOR0; };
Out vs(In i) {
    Out o;
    o.pos = float4(i.pos.x * 2.0 / size.x - 1.0, 1.0 - i.pos.y * 2.0 / size.y, 0.0, 1.0);
    o.uv = i.uv;
    o.colour = i.colour;
    return o;
}
Texture2D image : register(t0);
SamplerState linear_clamp : register(s0);
float4 ps(Out i) : SV_Target {
    return i.colour * image.Sample(linear_clamp, i.uv);
}
float4 ps_straight(Out i) : SV_Target {
    return float4(i.colour.rgb, i.colour.a * image.Sample(linear_clamp, i.uv).a);
}
"#;

/// How a draw's colours are blended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    /// egui's: premultiplied, in gamma space.
    Premultiplied,
    /// The panels': straight, in gamma space.
    Straight,
    /// The panels': straight, made linear, through the back buffer's sRGB view.
    Linear,
}

/// The sRGB twin of a back buffer's format, if it has one.
pub(crate) fn srgb_of(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => Some(DXGI_FORMAT_R8G8B8A8_UNORM_SRGB),
        DXGI_FORMAT_B8G8R8A8_UNORM => Some(DXGI_FORMAT_B8G8R8A8_UNORM_SRGB),
        _ => None,
    }
}

/// An sRGB byte made linear, a byte again (the old drawing's table).
fn linear_byte(c: u8) -> u8 {
    let c = f32::from(c) / 255.0;
    let l = if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) };
    (l * 255.0 + 0.5) as u8
}

/// Views of textures in the shader-visible heap.
const VIEWS: u32 = 256;
/// The upload memory's first size for a slot's vertices and indices, bytes.
const FIRST_BYTES: u64 = 256 << 10;

/// The back-buffer formats drawn on (not HDR's).
pub(crate) fn takes(format: DXGI_FORMAT) -> bool {
    matches!(format, DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R10G10B10A2_UNORM)
}

/// A buffer in upload memory, mapped for as long as it lives.
struct Mapped {
    resource: ID3D12Resource,
    at: *mut u8,
    size: u64,
}

impl Mapped {
    fn new(device: &ID3D12Device, size: u64) -> windows::core::Result<Mapped> {
        let resource = committed(device, D3D12_HEAP_TYPE_UPLOAD, &buffer_desc(size), D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut at: *mut c_void = std::ptr::null_mut();
        // SAFETY: an upload buffer of ours, mapped once for writing.
        unsafe { resource.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }), Some(&mut at))? };
        if at.is_null() {
            return Err(windows::core::Error::empty());
        }
        Ok(Mapped { resource, at: at.cast(), size })
    }

    /// Writes `bytes` at `offset`.
    fn write(&mut self, offset: usize, bytes: &[u8]) {
        assert!(offset + bytes.len() <= self.size as usize, "the upload buffer is too small");
        // SAFETY: within the mapped buffer (checked above); the card does not read this part now (the slot rule).
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.at.add(offset), bytes.len()) };
    }
}

/// A slot of upload memory for a frame's vertices and indices.
#[derive(Default)]
struct Slot {
    vertices: Option<Mapped>,
    indices: Option<Mapped>,
    /// The record (`Gpu::records`) it was drawn at last, if ever.
    drawn_at: Option<u64>,
}

/// One of egui's textures on the card.
struct Texture {
    resource: ID3D12Resource,
    view: u32,
    size: [usize; 2],
}

/// A copy of a texture's part, sent up at the next record.
struct Upload {
    buffer: ID3D12Resource,
    texture: ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    at: [u32; 2],
    /// The texture is new: in the copy-destination state until its first copies are recorded.
    fresh: bool,
}

/// A mesh's draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Draw {
    pub mode: Mode,
    pub view: u32,
    pub scissor: [i32; 4],
    pub first_index: u32,
    pub indices: u32,
    pub base_vertex: i32,
}

/// The frame built last: its slot and draws.
struct Frame {
    slot: usize,
    draws: Vec<Draw>,
    vertex_bytes: u32,
    index_bytes: u32,
    /// The screen in points (the shaders' constants) and in pixels.
    points: [f32; 2],
    pixels: [u32; 2],
    format: DXGI_FORMAT,
}

/// What is let go, kept until the card is done with it.
enum Doomed {
    Resource(#[allow(dead_code)] ID3D12Resource),
    View(u32),
}

pub(crate) struct Gpu {
    device: ID3D12Device,
    root: ID3D12RootSignature,
    vs: Vec<u8>,
    ps: Vec<u8>,
    ps_straight: Vec<u8>,
    pipelines: Vec<((DXGI_FORMAT, Mode), ID3D12PipelineState)>,
    /// The panels can be blended in linear light (the card views a back buffer in its sRGB format).
    linear: bool,
    /// The bytes made linear, by sRGB byte.
    to_linear: [u8; 256],
    views: ID3D12DescriptorHeap,
    view_step: u32,
    free_views: Vec<u32>,
    rtv: ID3D12DescriptorHeap,
    textures: HashMap<TextureId, Texture>,
    slots: Vec<Slot>,
    next_slot: usize,
    frame: Option<Frame>,
    pending: Vec<Upload>,
    doomed: Vec<(u64, Doomed)>,
    /// Frames recorded so far, and the frames in flight at most.
    records: u64,
    frames: u64,
}

impl Gpu {
    /// # Safety
    /// `device` is a live `ID3D12Device`.
    pub(crate) unsafe fn new(device: *mut c_void, frames: u32) -> Option<Gpu> {
        // SAFETY: the caller's live device, borrowed and then held.
        let device = unsafe { ID3D12Device::from_raw_borrowed(&device) }?.clone();
        match Self::make(device, frames.max(2)) {
            Ok(gpu) => Some(gpu),
            Err(e) => {
                eprintln!("larp-egui: the painter could not start: {e}");
                None
            }
        }
    }

    fn make(device: ID3D12Device, frames: u32) -> windows::core::Result<Gpu> {
        let vs = compile(SHADER, windows::core::s!("vs"), windows::core::s!("vs_5_0"))?;
        let ps = compile(SHADER, windows::core::s!("ps"), windows::core::s!("ps_5_0"))?;
        let ps_straight = compile(SHADER, windows::core::s!("ps_straight"), windows::core::s!("ps_5_0"))?;
        let linear = {
            let mut o3 = D3D12_FEATURE_DATA_D3D12_OPTIONS3::default();
            // SAFETY: a plain query into our own structure of its size.
            let cast = unsafe {
                device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS3, (&mut o3 as *mut D3D12_FEATURE_DATA_D3D12_OPTIONS3).cast(), size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS3>() as u32)
            }
            .is_ok()
                && o3.CastingFullyTypedFormatSupported.as_bool();
            let off = std::env::var("LARP_UI_LINEAR").is_ok_and(|v| v == "0" || v.eq_ignore_ascii_case("off"));
            cast && !off
        };
        let root = root_signature(&device)?;
        // SAFETY: plain creations on the device.
        let (views, rtv, view_step) = unsafe {
            let views: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: VIEWS,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })?;
            let rtv: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                // The back buffer's view in its own format, and in its sRGB twin.
                NumDescriptors: 2,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_NONE,
                NodeMask: 0,
            })?;
            (views, rtv, device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV))
        };
        Ok(Gpu {
            device,
            root,
            vs,
            ps,
            ps_straight,
            pipelines: Vec::new(),
            linear,
            to_linear: std::array::from_fn(|i| linear_byte(i as u8)),
            views,
            view_step,
            free_views: (0..VIEWS).rev().collect(),
            rtv,
            textures: HashMap::new(),
            slots: (0..frames).map(|_| Slot::default()).collect(),
            next_slot: 0,
            frame: None,
            pending: Vec::new(),
            doomed: Vec::new(),
            records: 0,
            frames: u64::from(frames),
        })
    }

    /// Whether the panels are blended in linear light on 8-bit back buffers (their text is laid thinner then).
    pub(crate) fn linear(&self) -> bool {
        self.linear
    }

    /// The pipeline for back buffers of `format` blending as `mode`, made the first time.
    fn pipeline(&mut self, format: DXGI_FORMAT, mode: Mode) -> Option<ID3D12PipelineState> {
        if let Some((_, p)) = self.pipelines.iter().find(|(k, _)| *k == (format, mode)) {
            return Some(p.clone());
        }
        let target = if mode == Mode::Linear { srgb_of(format).unwrap_or(format) } else { format };
        let ps = if mode == Mode::Premultiplied { &self.ps } else { &self.ps_straight };
        match pipeline(&self.device, &self.root, &self.vs, ps, target, mode != Mode::Premultiplied) {
            Ok(p) => {
                self.pipelines.push(((format, mode), p.clone()));
                Some(p)
            }
            Err(e) => {
                eprintln!("larp-egui: no pipeline for format {}: {e}", format.0);
                None
            }
        }
    }

    /// Takes a frame built by egui: its textures' changes (sent up at the next record) and its triangles (into the
    /// next slot of upload memory). True if it draws anything.
    pub(crate) fn prepare(&mut self, mut painted: Painted, width: u32, height: u32, format: u32) -> bool {
        let format = DXGI_FORMAT(format as i32);
        let set: Vec<_> = painted.textures.set.drain().collect();
        for (id, deltas) in &set {
            for delta in deltas {
                if let Err(e) = self.set_texture(*id, delta) {
                    eprintln!("larp-egui: a texture could not be sent up: {e}");
                }
            }
        }
        let frees: Vec<TextureId> = painted.textures.free.drain().collect();
        self.frame = None;
        if takes(format) && self.pipeline(format, Mode::Premultiplied).is_some() {
            match self.fill(&painted.primitives, painted.pixels_per_point, width, height, format) {
                Ok(frame) => self.frame = frame,
                Err(e) => eprintln!("larp-egui: the frame could not be laid in upload memory: {e}"),
            }
        }
        for id in frees {
            if let Some(t) = self.textures.remove(&id) {
                self.doom(Doomed::Resource(t.resource));
                self.doom(Doomed::View(t.view));
            }
        }
        self.frame.is_some()
    }

    fn doom(&mut self, what: Doomed) {
        self.doomed.push((self.records, what));
    }

    /// Lets go of what the card is done with.
    fn release(&mut self) {
        let (records, frames) = (self.records, self.frames);
        let mut kept = Vec::with_capacity(self.doomed.len());
        for (at, what) in self.doomed.drain(..) {
            if records >= at + frames {
                if let Doomed::View(v) = what {
                    self.free_views.push(v);
                }
            } else {
                kept.push((at, what));
            }
        }
        self.doomed = kept;
    }

    fn set_texture(&mut self, id: TextureId, delta: &egui::epaint::ImageDelta) -> windows::core::Result<()> {
        let ImageData::Color(image) = &delta.image;
        let [w, h] = image.resolution();
        if w == 0 || h == 0 {
            return Ok(());
        }
        let mut fresh = false;
        let whole = delta.pos.is_none();
        let need_new = match self.textures.get(&id) {
            None => true,
            // A whole image of another size is a new texture; one of the same size is written over.
            Some(t) => whole && t.size != [w, h],
        };
        if need_new {
            if !whole {
                // A part of a texture never sent whole: nothing to write it into.
                return Ok(());
            }
            let resource = committed(
                &self.device,
                D3D12_HEAP_TYPE_DEFAULT,
                &D3D12_RESOURCE_DESC {
                    Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                    Width: w as u64,
                    Height: h as u32,
                    DepthOrArraySize: 1,
                    MipLevels: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    ..Default::default()
                },
                D3D12_RESOURCE_STATE_COPY_DEST,
            )?;
            let Some(view) = self.free_views.pop() else {
                return Err(windows::core::Error::empty());
            };
            // SAFETY: a view of our new texture in our heap's free place.
            unsafe {
                self.device.CreateShaderResourceView(
                    &resource,
                    Some(&D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: 0, ResourceMinLODClamp: 0.0 },
                        },
                    }),
                    self.cpu_view(view),
                );
            }
            if let Some(old) = self.textures.insert(id, Texture { resource, view, size: [w, h] }) {
                self.doom(Doomed::Resource(old.resource));
                self.doom(Doomed::View(old.view));
            }
            fresh = true;
        }
        let texture = self.textures.get(&id).map(|t| t.resource.clone()).ok_or_else(windows::core::Error::empty)?;
        let layout = upload_layout(w, h);
        let mut buffer = Mapped::new(&self.device, layout.bytes)?;
        let pixels = image.pixels();
        for y in 0..h {
            let row = &pixels[y * w..(y + 1) * w];
            // SAFETY: `Color32` is four bytes, red first.
            let bytes = unsafe { std::slice::from_raw_parts(row.as_ptr().cast::<u8>(), w * 4) };
            buffer.write(y * layout.pitch as usize, bytes);
        }
        let [x, y] = delta.pos.unwrap_or([0, 0]);
        self.pending.push(Upload {
            buffer: buffer.resource,
            texture,
            footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                Offset: 0,
                Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    Width: w as u32,
                    Height: h as u32,
                    Depth: 1,
                    RowPitch: layout.pitch,
                },
            },
            at: [x as u32, y as u32],
            fresh,
        });
        Ok(())
    }

    fn cpu_view(&self, view: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a plain query of our heap.
        let start = unsafe { self.views.GetCPUDescriptorHandleForHeapStart() };
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + (view * self.view_step) as usize }
    }

    fn gpu_view(&self, view: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        // SAFETY: a plain query of our heap.
        let start = unsafe { self.views.GetGPUDescriptorHandleForHeapStart() };
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: start.ptr + u64::from(view * self.view_step) }
    }

    /// The triangles into the next slot of upload memory, and their draws.
    fn fill(
        &mut self,
        primitives: &[ClippedPrimitive],
        ppp: f32,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<Option<Frame>> {
        let views: HashMap<TextureId, u32> = self.textures.iter().map(|(id, t)| (*id, t.view)).collect();
        let mut laid = lay_out(primitives, ppp, [width, height], &views);
        if laid.draws.is_empty() {
            return Ok(None);
        }
        // The panels' draws: in linear light where the back buffer has an sRGB view, their colours made linear (byte
        // to byte, as the old drawing's); else in gamma space as they are.
        let linear = self.linear && srgb_of(format).is_some();
        for d in &mut laid.draws {
            if d.mode != Mode::Straight {
                continue;
            }
            if linear {
                d.mode = Mode::Linear;
                let first = d.base_vertex as usize;
                let last = laid.indices[d.first_index as usize..(d.first_index + d.indices) as usize].iter().copied().max().unwrap_or(0) as usize;
                for v in &mut laid.vertices[first..=first + last] {
                    let [r, g, b, a] = v.color.to_array();
                    v.color = egui::Color32::from_rgba_premultiplied(self.to_linear[r as usize], self.to_linear[g as usize], self.to_linear[b as usize], a);
                }
            }
        }
        let modes: Vec<Mode> = laid.draws.iter().map(|d| d.mode).collect();
        for mode in modes {
            if self.pipeline(format, mode).is_none() {
                return Ok(None);
            }
        }
        let slot = self.next_slot;
        self.next_slot = (self.next_slot + 1) % self.slots.len();
        let (records, frames) = (self.records, self.frames);
        // A slot the card may still read (drawn too few presents ago, as when frames are built and not drawn) is
        // not written: it gets new buffers and the old ones are kept until the card is done with them.
        let busy = self.slots[slot].drawn_at.is_some_and(|at| records < at + frames);
        let vb = (laid.vertices.len() * size_of::<Vertex>()) as u64;
        let ib = (laid.indices.len() * 4) as u64;
        let mut old = Vec::new();
        {
            let s = &mut self.slots[slot];
            let grow = |m: &mut Option<Mapped>, need: u64, old: &mut Vec<ID3D12Resource>, device: &ID3D12Device| -> windows::core::Result<()> {
                if busy || m.as_ref().is_none_or(|m| m.size < need) {
                    let size = need.max(FIRST_BYTES).next_power_of_two();
                    if let Some(m) = m.replace(Mapped::new(device, size)?) {
                        old.push(m.resource);
                    }
                }
                Ok(())
            };
            grow(&mut s.vertices, vb, &mut old, &self.device)?;
            grow(&mut s.indices, ib, &mut old, &self.device)?;
            if busy {
                s.drawn_at = None;
            }
        }
        for r in old {
            self.doom(Doomed::Resource(r));
        }
        let s = &mut self.slots[slot];
        // SAFETY: `Vertex` is plain data of 20 bytes (`repr(C)`), the indices `u32`s.
        let (vbytes, ibytes) = unsafe {
            (
                std::slice::from_raw_parts(laid.vertices.as_ptr().cast::<u8>(), vb as usize),
                std::slice::from_raw_parts(laid.indices.as_ptr().cast::<u8>(), ib as usize),
            )
        };
        if let (Some(v), Some(i)) = (s.vertices.as_mut(), s.indices.as_mut()) {
            v.write(0, vbytes);
            i.write(0, ibytes);
        }
        Ok(Some(Frame {
            slot,
            draws: laid.draws,
            vertex_bytes: vb as u32,
            index_bytes: ib as u32,
            points: [width as f32 / ppp, height as f32 / ppp],
            pixels: [width, height],
            format,
        }))
    }

    /// Records the frame built last into `list` over `target`, the textures' copies first.
    ///
    /// # Safety
    /// `list` is an open `ID3D12GraphicsCommandList`, `target` a live texture of the frame's size and format in the
    /// render-target state.
    pub(crate) unsafe fn record(&mut self, list: *mut c_void, target: *mut c_void) -> bool {
        // SAFETY: the caller's live objects, borrowed for the call.
        let (Some(list), Some(target)) =
            (unsafe { ID3D12GraphicsCommandList::from_raw_borrowed(&list) }, unsafe { ID3D12Resource::from_raw_borrowed(&target) })
        else {
            return false;
        };
        let list = list.clone();
        let target = target.clone();
        self.send_textures(&list);
        let Some(frame) = self.frame.as_ref() else {
            self.records += 1;
            self.release();
            return false;
        };
        let pipeline_of = |mode: Mode| self.pipelines.iter().find(|(k, _)| *k == (frame.format, mode)).map(|p| p.1.clone());
        if frame.draws.iter().any(|d| pipeline_of(d.mode).is_none()) {
            return false;
        }
        let s = &self.slots[frame.slot];
        let (Some(vertices), Some(indices)) = (s.vertices.as_ref(), s.indices.as_ref()) else { return false };
        // SAFETY: the list is open; every object bound is ours or the caller's and alive.
        unsafe {
            let start = self.rtv.GetCPUDescriptorHandleForHeapStart();
            let step = self.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
            // The back buffer's own view, and its sRGB twin where the panels are blended in linear light.
            let views = [start, D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start.ptr + step }];
            let mut formats = vec![frame.format];
            if frame.draws.iter().any(|d| d.mode == Mode::Linear) {
                formats.push(srgb_of(frame.format).unwrap_or(frame.format));
            }
            for (view, format) in views.iter().zip(&formats) {
                self.device.CreateRenderTargetView(
                    &target,
                    Some(&D3D12_RENDER_TARGET_VIEW_DESC {
                        Format: *format,
                        ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D12_RENDER_TARGET_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_RTV { MipSlice: 0, PlaneSlice: 0 } },
                    }),
                    *view,
                );
            }
            let first_mode = frame.draws.first().map_or(Mode::Premultiplied, |d| d.mode);
            list.OMSetRenderTargets(1, Some(&views[usize::from(first_mode == Mode::Linear)]), false, None);
            list.RSSetViewports(&[D3D12_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: frame.pixels[0] as f32,
                Height: frame.pixels[1] as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]);
            list.SetGraphicsRootSignature(&self.root);
            list.SetDescriptorHeaps(&[Some(self.views.clone())]);
            list.SetGraphicsRoot32BitConstants(0, 2, frame.points.as_ptr().cast(), 0);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.IASetVertexBuffers(
                0,
                Some(&[D3D12_VERTEX_BUFFER_VIEW {
                    BufferLocation: vertices.resource.GetGPUVirtualAddress(),
                    SizeInBytes: frame.vertex_bytes,
                    StrideInBytes: size_of::<Vertex>() as u32,
                }]),
            );
            list.IASetIndexBuffer(Some(&D3D12_INDEX_BUFFER_VIEW {
                BufferLocation: indices.resource.GetGPUVirtualAddress(),
                SizeInBytes: frame.index_bytes,
                Format: DXGI_FORMAT_R32_UINT,
            }));
            let mut bound = u32::MAX;
            let mut mode = None;
            for d in &frame.draws {
                if mode != Some(d.mode) {
                    if mode.is_some() && (mode == Some(Mode::Linear)) != (d.mode == Mode::Linear) {
                        list.OMSetRenderTargets(1, Some(&views[usize::from(d.mode == Mode::Linear)]), false, None);
                    }
                    if let Some(p) = pipeline_of(d.mode) {
                        list.SetPipelineState(&p);
                    }
                    mode = Some(d.mode);
                }
                if d.view != bound {
                    list.SetGraphicsRootDescriptorTable(1, self.gpu_view(d.view));
                    bound = d.view;
                }
                list.RSSetScissorRects(&[RECT { left: d.scissor[0], top: d.scissor[1], right: d.scissor[2], bottom: d.scissor[3] }]);
                list.DrawIndexedInstanced(d.indices, 1, d.first_index, d.base_vertex, 0);
            }
        }
        let slot = frame.slot;
        self.slots[slot].drawn_at = Some(self.records);
        self.records += 1;
        self.release();
        true
    }

    /// Records the textures' copies waiting, each texture moved to the copy state and back to be read.
    fn send_textures(&mut self, list: &ID3D12GraphicsCommandList) {
        if self.pending.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending);
        // The textures in the order first met, each with whether it is new (in the copy state).
        let mut order: Vec<(ID3D12Resource, bool)> = Vec::new();
        for u in &pending {
            if let Some(o) = order.iter_mut().find(|(t, _)| t.as_raw() == u.texture.as_raw()) {
                o.1 |= u.fresh;
            } else {
                order.push((u.texture.clone(), u.fresh));
            }
        }
        // SAFETY: the list is open; the textures and buffers are ours and kept alive past the card's use (doomed).
        unsafe {
            let to_copy: Vec<D3D12_RESOURCE_BARRIER> = order
                .iter()
                .filter(|(_, fresh)| !fresh)
                .map(|(t, _)| transition(t, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_COPY_DEST))
                .collect();
            if !to_copy.is_empty() {
                list.ResourceBarrier(&to_copy);
            }
            for u in &pending {
                list.CopyTextureRegion(
                    &D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&u.texture),
                        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                    },
                    u.at[0],
                    u.at[1],
                    0,
                    &D3D12_TEXTURE_COPY_LOCATION {
                        pResource: std::mem::transmute_copy(&u.buffer),
                        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: u.footprint },
                    },
                    None,
                );
            }
            let to_read: Vec<D3D12_RESOURCE_BARRIER> = order
                .iter()
                .map(|(t, _)| transition(t, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE))
                .collect();
            list.ResourceBarrier(&to_read);
        }
        for u in pending {
            self.doom(Doomed::Resource(u.buffer));
        }
    }
}

/// How a texture's part of `w` x `h` texels lies in upload memory: its rows' pitch (a multiple of 256 bytes) and
/// its bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UploadLayout {
    pub pitch: u32,
    pub bytes: u64,
}

pub(crate) fn upload_layout(w: usize, h: usize) -> UploadLayout {
    let pitch = (w as u32 * 4).div_ceil(D3D12_TEXTURE_DATA_PITCH_ALIGNMENT) * D3D12_TEXTURE_DATA_PITCH_ALIGNMENT;
    UploadLayout { pitch, bytes: u64::from(pitch) * h as u64 }
}

/// A frame's triangles laid end to end, with a draw a mesh.
pub(crate) struct Laid {
    pub vertices: Vec<Vertex>,
    pub indices: Vec<u32>,
    pub draws: Vec<Draw>,
}

/// Lays egui's meshes end to end: each mesh's draw with its texture's view (meshes of a texture not on the card are
/// left out), its clip as a scissor in pixels (empty ones left out) and its way of blending (straight between the
/// `scene::Straight` marks, else premultiplied).
pub(crate) fn lay_out(primitives: &[ClippedPrimitive], ppp: f32, pixels: [u32; 2], views: &HashMap<TextureId, u32>) -> Laid {
    let mut out = Laid { vertices: Vec::new(), indices: Vec::new(), draws: Vec::new() };
    let mut straight = false;
    for p in primitives {
        let mesh = match &p.primitive {
            Primitive::Mesh(mesh) => mesh,
            Primitive::Callback(c) => {
                if let Some(mark) = c.callback.downcast_ref::<crate::scene::Straight>() {
                    straight = mark.0;
                }
                continue;
            }
            _ => continue,
        };
        if mesh.indices.is_empty() || mesh.vertices.is_empty() {
            continue;
        }
        let Some(&view) = views.get(&mesh.texture_id) else { continue };
        let c = p.clip_rect;
        let x0 = (c.min.x * ppp).round().clamp(0.0, pixels[0] as f32) as i32;
        let y0 = (c.min.y * ppp).round().clamp(0.0, pixels[1] as f32) as i32;
        let x1 = (c.max.x * ppp).round().clamp(0.0, pixels[0] as f32) as i32;
        let y1 = (c.max.y * ppp).round().clamp(0.0, pixels[1] as f32) as i32;
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let draw = Draw {
            mode: if straight { Mode::Straight } else { Mode::Premultiplied },
            view,
            scissor: [x0, y0, x1, y1],
            first_index: out.indices.len() as u32,
            indices: mesh.indices.len() as u32,
            base_vertex: out.vertices.len() as i32,
        };
        out.vertices.extend_from_slice(&mesh.vertices);
        out.indices.extend_from_slice(&mesh.indices);
        out.draws.push(draw);
    }
    out
}

fn transition(resource: &ID3D12Resource, before: D3D12_RESOURCE_STATES, after: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // SAFETY: a borrowed pointer; the barrier never releases it.
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn buffer_desc(size: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    }
}

fn committed(
    device: &ID3D12Device,
    kind: D3D12_HEAP_TYPE,
    desc: &D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation on the device.
    unsafe {
        device.CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() },
            D3D12_HEAP_FLAG_NONE,
            desc,
            state,
            None,
            &mut made,
        )?
    };
    made.ok_or_else(windows::core::Error::empty)
}

/// Compiles function `entry` of `source` for `target` with the system's compiler.
fn compile(source: &str, entry: windows::core::PCSTR, target: windows::core::PCSTR) -> windows::core::Result<Vec<u8>> {
    use windows::Win32::Graphics::Direct3D::Fxc::{D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile};
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: the source and names live through the call; the out pointers are ours.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            windows::core::s!("larp-egui"),
            None,
            None,
            entry,
            target,
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = compiled {
        if let Some(errors) = errors {
            // SAFETY: the blob's own bytes.
            let text = unsafe { std::slice::from_raw_parts(errors.GetBufferPointer().cast::<u8>(), errors.GetBufferSize()) };
            eprintln!("larp-egui: a shader did not compile: {}", String::from_utf8_lossy(text));
        }
        return Err(e);
    }
    let code = code.ok_or_else(windows::core::Error::empty)?;
    // SAFETY: the blob's own bytes.
    Ok(unsafe { std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize()) }.to_vec())
}

/// The root signature: the screen's size (two constants, b0), a texture's view (t0), a linear clamped sampler (s0).
fn root_signature(device: &ID3D12Device) -> windows::core::Result<ID3D12RootSignature> {
    let range = D3D12_DESCRIPTOR_RANGE {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: 0,
        RegisterSpace: 0,
        OffsetInDescriptorsFromTableStart: 0,
    };
    let params = [
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 2 },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_VERTEX,
        },
        D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE { NumDescriptorRanges: 1, pDescriptorRanges: &range },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
        },
    ];
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MipLODBias: 0.0,
        MaxAnisotropy: 0,
        ComparisonFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        BorderColor: D3D12_STATIC_BORDER_COLOR_TRANSPARENT_BLACK,
        MinLOD: 0.0,
        MaxLOD: D3D12_FLOAT32_MAX,
        ShaderRegister: 0,
        RegisterSpace: 0,
        ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
    };
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: params.len() as u32,
        pParameters: params.as_ptr(),
        NumStaticSamplers: 1,
        pStaticSamplers: &sampler,
        Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT,
    };
    // SAFETY: `desc` points at live locals; the blob's bytes are read before it is dropped.
    unsafe {
        let mut blob: Option<ID3DBlob> = None;
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)?;
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes = std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device.CreateRootSignature(0, bytes)
    }
}

fn pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    vs: &[u8],
    ps: &[u8],
    format: DXGI_FORMAT,
    straight: bool,
) -> windows::core::Result<ID3D12PipelineState> {
    let elements = [
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: windows::core::s!("POSITION"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: windows::core::s!("TEXCOORD"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 8,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: windows::core::s!("COLOR"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            InputSlot: 0,
            AlignedByteOffset: 16,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
    ];
    let mut blend = D3D12_BLEND_DESC::default();
    blend.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: if straight { D3D12_BLEND_SRC_ALPHA } else { D3D12_BLEND_ONE },
        DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ONE,
        DestBlendAlpha: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
        ..Default::default()
    };
    let mut formats = [DXGI_FORMAT_UNKNOWN; 8];
    formats[0] = format;
    // SAFETY: the description points at live locals; the root signature is borrowed for the call.
    unsafe {
        device.CreateGraphicsPipelineState(&D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::transmute_copy(root),
            VS: D3D12_SHADER_BYTECODE { pShaderBytecode: vs.as_ptr().cast(), BytecodeLength: vs.len() },
            PS: D3D12_SHADER_BYTECODE { pShaderBytecode: ps.as_ptr().cast(), BytecodeLength: ps.len() },
            BlendState: blend,
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            DepthStencilState: D3D12_DEPTH_STENCIL_DESC { DepthEnable: false.into(), StencilEnable: false.into(), ..Default::default() },
            InputLayout: D3D12_INPUT_LAYOUT_DESC { pInputElementDescs: elements.as_ptr(), NumElements: elements.len() as u32 },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            NumRenderTargets: 1,
            RTVFormats: formats,
            DSVFormat: DXGI_FORMAT_UNKNOWN,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::epaint::{Color32, Mesh};
    use egui::{Rect, pos2};

    #[test]
    fn a_vertex_is_as_the_input_layout_reads_it() {
        assert_eq!(size_of::<Vertex>(), 20);
        let v = Vertex { pos: pos2(1.0, 2.0), uv: pos2(3.0, 4.0), color: Color32::from_rgba_premultiplied(5, 6, 7, 8) };
        // SAFETY: plain data.
        let bytes = unsafe { std::slice::from_raw_parts((&v as *const Vertex).cast::<u8>(), 20) };
        assert_eq!(f32::from_le_bytes(bytes[0..4].try_into().unwrap()), 1.0);
        assert_eq!(f32::from_le_bytes(bytes[8..12].try_into().unwrap()), 3.0);
        assert_eq!(&bytes[16..20], &[5, 6, 7, 8]);
    }

    #[test]
    fn rows_of_an_upload_are_256_byte_aligned() {
        assert_eq!(upload_layout(1, 1), UploadLayout { pitch: 256, bytes: 256 });
        assert_eq!(upload_layout(64, 3), UploadLayout { pitch: 256, bytes: 768 });
        assert_eq!(upload_layout(65, 2), UploadLayout { pitch: 512, bytes: 1024 });
        assert_eq!(upload_layout(2048, 64).pitch, 8192);
    }

    #[test]
    fn meshes_are_laid_end_to_end_with_their_scissors() {
        let mesh = |tex: u64, n: u32| {
            let mut m = Mesh::with_texture(TextureId::Managed(tex));
            for i in 0..n {
                m.vertices.push(Vertex { pos: pos2(i as f32, 0.0), uv: pos2(0.0, 0.0), color: Color32::WHITE });
            }
            m.indices.extend([0, 1, 2]);
            m
        };
        let clip = |x0: f32, y0: f32, x1: f32, y1: f32| Rect::from_min_max(pos2(x0, y0), pos2(x1, y1));
        let prims = vec![
            ClippedPrimitive { clip_rect: clip(0.0, 0.0, 100.0, 100.0), primitive: Primitive::Mesh(mesh(0, 3)) },
            // A texture not on the card: left out.
            ClippedPrimitive { clip_rect: clip(0.0, 0.0, 100.0, 100.0), primitive: Primitive::Mesh(mesh(9, 3)) },
            // Off the screen: left out.
            ClippedPrimitive { clip_rect: clip(500.0, 500.0, 600.0, 600.0), primitive: Primitive::Mesh(mesh(0, 3)) },
            ClippedPrimitive { clip_rect: clip(10.25, -5.0, 2000.0, 20.0), primitive: Primitive::Mesh(mesh(1, 4)) },
        ];
        let views: HashMap<TextureId, u32> = [(TextureId::Managed(0), 7), (TextureId::Managed(1), 3)].into_iter().collect();
        let laid = lay_out(&prims, 2.0, [400, 300], &views);
        assert_eq!(laid.vertices.len(), 7);
        assert_eq!(laid.indices.len(), 6);
        assert_eq!(laid.draws.len(), 2);
        assert_eq!(laid.draws[0], Draw { mode: Mode::Premultiplied, view: 7, scissor: [0, 0, 200, 200], first_index: 0, indices: 3, base_vertex: 0 });
        assert_eq!(laid.draws[1], Draw { mode: Mode::Premultiplied, view: 3, scissor: [21, 0, 400, 40], first_index: 3, indices: 3, base_vertex: 3 });
        // Between the panels' marks: straight colours.
        let mark = |on: bool| ClippedPrimitive {
            clip_rect: clip(0.0, 0.0, 100.0, 100.0),
            primitive: Primitive::Callback(egui::epaint::PaintCallback { rect: clip(0.0, 0.0, 100.0, 100.0), callback: std::sync::Arc::new(crate::scene::Straight(on)) }),
        };
        let prims = vec![
            mark(true),
            ClippedPrimitive { clip_rect: clip(0.0, 0.0, 100.0, 100.0), primitive: Primitive::Mesh(mesh(0, 3)) },
            mark(false),
            ClippedPrimitive { clip_rect: clip(0.0, 0.0, 100.0, 100.0), primitive: Primitive::Mesh(mesh(0, 3)) },
        ];
        let laid = lay_out(&prims, 1.0, [400, 300], &views);
        assert_eq!(laid.draws.iter().map(|d| d.mode).collect::<Vec<_>>(), [Mode::Straight, Mode::Premultiplied]);
        assert_eq!((linear_byte(0), linear_byte(15), linear_byte(128), linear_byte(255)), (0, 1, 55, 255));
    }
}
