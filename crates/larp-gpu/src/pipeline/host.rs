//! Host pipelines for title pipelines (decision 0007, step 3): the
//! title's graphics state with the translated shaders, under a root
//! signature of our own that the translated shaders' bindings define
//! (`larp_shader::emit`): per stage one block of root constants for the
//! user data, root views for the title's root views, static samplers for
//! the immediate samplers, and directly indexed heaps.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::sync::{Arc, LazyLock, Mutex, RwLock, Weak};

use larp_shader::emit::{ROOT_CBV_SPACE, SAMPLER_SPACE, USER_DATA_SPACE};
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::{Interface, PCSTR};

use super::{Shader, Translated};
use crate::host::host;

/// A stream's graphics state, owned (the title's stream lives only for the
/// creation call). Subobjects the stream leaves out keep D3D12's defaults.
pub(crate) struct GraphicsState {
    blend: D3D12_BLEND_DESC,
    sample_mask: u32,
    rasterizer: D3D12_RASTERIZER_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC,
    depth_bounds: bool,
    /// Input elements, their names pointing into `names`.
    inputs: Vec<D3D12_INPUT_ELEMENT_DESC>,
    names: Vec<CString>,
    strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE,
    pub(crate) topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE,
    pub(crate) targets: D3D12_RT_FORMAT_ARRAY,
    depth_format: DXGI_FORMAT,
    samples: DXGI_SAMPLE_DESC,
}

impl GraphicsState {
    /// `LARP_PIPE_SKIP`: whether a draw with this state writes depth or stencil (depth test on with a write
    /// mask, or stencil on with a write mask).
    /// The depth target's format (`DXGI_FORMAT_UNKNOWN`: none), for `LARP_MESH_WARM=2`'s stand-in targets.
    pub(crate) fn depth_target_format(&self) -> DXGI_FORMAT {
        self.depth_format
    }

    /// The sample count of the targets, for `LARP_MESH_WARM=2`'s stand-in targets.
    pub(crate) fn sample_count(&self) -> u32 {
        self.samples.Count.max(1)
    }

    pub(crate) fn writes_depth_or_stencil(&self) -> bool {
        let d = &self.depth;
        (d.DepthEnable.as_bool() && d.DepthWriteMask != D3D12_DEPTH_WRITE_MASK_ZERO)
            || (d.StencilEnable.as_bool() && d.StencilWriteMask != 0)
    }

    /// Whether the draws are a pass over the screen: no vertex
    /// input, no depth or stencil test, a target, triangles. Such passes fill what later passes and frames read, so
    /// one is never skipped while its pipeline is made (`LARP_PIPE_SKIP=wide`).
    pub(crate) fn screen_pass(&self) -> bool {
        self.inputs.is_empty()
            && (self.depth_format == DXGI_FORMAT_UNKNOWN
                || !self.depth.DepthEnable.as_bool() && !self.depth.StencilEnable.as_bool())
            && self.targets.NumRenderTargets > 0
            && self.topology == D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
    }
}

impl Default for GraphicsState {
    fn default() -> Self {
        let target = D3D12_RENDER_TARGET_BLEND_DESC {
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ZERO,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let keep = D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        };
        GraphicsState {
            blend: D3D12_BLEND_DESC {
                RenderTarget: [target; 8],
                ..Default::default()
            },
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_BACK,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            depth: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_LESS,
                StencilReadMask: 0xff,
                StencilWriteMask: 0xff,
                FrontFace: keep,
                BackFace: keep,
                ..Default::default()
            },
            depth_bounds: false,
            inputs: Vec::new(),
            names: Vec::new(),
            strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE_DISABLED,
            topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE_UNDEFINED,
            targets: D3D12_RT_FORMAT_ARRAY::default(),
            depth_format: DXGI_FORMAT_UNKNOWN,
            samples: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
        }
    }
}

/// Integer render target formats: D3D12 cannot blend into them.
fn integer_format(f: DXGI_FORMAT) -> bool {
    matches!(
        f,
        DXGI_FORMAT_R32G32B32A32_UINT
            | DXGI_FORMAT_R32G32B32A32_SINT
            | DXGI_FORMAT_R32G32B32_UINT
            | DXGI_FORMAT_R32G32B32_SINT
            | DXGI_FORMAT_R16G16B16A16_UINT
            | DXGI_FORMAT_R16G16B16A16_SINT
            | DXGI_FORMAT_R32G32_UINT
            | DXGI_FORMAT_R32G32_SINT
            | DXGI_FORMAT_R10G10B10A2_UINT
            | DXGI_FORMAT_R8G8B8A8_UINT
            | DXGI_FORMAT_R8G8B8A8_SINT
            | DXGI_FORMAT_R16G16_UINT
            | DXGI_FORMAT_R16G16_SINT
            | DXGI_FORMAT_R32_UINT
            | DXGI_FORMAT_R32_SINT
            | DXGI_FORMAT_R8G8_UINT
            | DXGI_FORMAT_R8G8_SINT
            | DXGI_FORMAT_R16_UINT
            | DXGI_FORMAT_R16_SINT
            | DXGI_FORMAT_R8_UINT
            | DXGI_FORMAT_R8_SINT
    )
}

/// The title's blend state as the host takes it: blending off on integer
/// render targets. The console ignores blending there, and titles leave it
/// on (the world sets it on an `R8_UINT` target), but D3D12 does not allow
/// it: vkd3d-proton refuses such a pipeline with `E_INVALIDARG` ("using
/// integer format is not supported"), and its draws are lost. With one
/// description for every target, each target gets its own copy so the
/// others keep theirs.
fn host_blend(blend: &D3D12_BLEND_DESC, targets: &D3D12_RT_FORMAT_ARRAY) -> D3D12_BLEND_DESC {
    let count = (targets.NumRenderTargets as usize).min(8);
    let per_target = blend.IndependentBlendEnable.as_bool();
    let blends = |i: usize| {
    #[cfg(test)]
    pub(super) fn shed_test_state() -> Self {
        let mut graphics = Self {
            topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ..Default::default()
        };
        graphics.depth.DepthEnable = false.into();
        graphics.targets.NumRenderTargets = 1;
        graphics.targets.RTFormats[0] = DXGI_FORMAT_R32G32B32A32_FLOAT;
        graphics
    }

        blend.RenderTarget[if per_target { i } else { 0 }]
            .BlendEnable
            .as_bool()
    };
    if !(0..count).any(|i| integer_format(targets.RTFormats[i]) && blends(i)) {
        return *blend;
    }
    let mut host = *blend;
    if !per_target {
        host.IndependentBlendEnable = true.into();
        host.RenderTarget = [blend.RenderTarget[0]; 8];
    }
    for i in 0..count {
        if integer_format(targets.RTFormats[i]) {
            host.RenderTarget[i].BlendEnable = false.into();
        }
    }
    host
}

impl GraphicsState {
    /// `LARP_REMAKE_QUEUE`: whether draws with this state give the same picture in any order among themselves and
    /// others like them: the depth test on, of a kind that keeps the nearer (or the farther) one, with depth
    /// written; no blending and no logic operation on any target; stencil, where on, tested against nothing
    /// ("always") and written only by keeping or replacing where the draw passes, so its last value is the visible
    /// surface's. (Two surfaces at the very same depth in one pixel: which shows goes by the order.)
    pub(crate) fn order_free(&self) -> bool {
        let d = &self.depth;
        let kept = |f: &D3D12_DEPTH_STENCILOP_DESC| {
            f.StencilFunc == D3D12_COMPARISON_FUNC_ALWAYS
                && f.StencilFailOp == D3D12_STENCIL_OP_KEEP
                && f.StencilDepthFailOp == D3D12_STENCIL_OP_KEEP
                && matches!(f.StencilPassOp, D3D12_STENCIL_OP_KEEP | D3D12_STENCIL_OP_REPLACE)
        };
        let targets = if self.blend.IndependentBlendEnable.as_bool() { 8 } else { 1 };
        self.depth_format != DXGI_FORMAT_UNKNOWN
            && d.DepthEnable.as_bool()
            && d.DepthWriteMask != D3D12_DEPTH_WRITE_MASK_ZERO
            && matches!(
                d.DepthFunc,
                D3D12_COMPARISON_FUNC_LESS | D3D12_COMPARISON_FUNC_LESS_EQUAL | D3D12_COMPARISON_FUNC_GREATER | D3D12_COMPARISON_FUNC_GREATER_EQUAL
            )
            && (!d.StencilEnable.as_bool() || kept(&d.FrontFace) && kept(&d.BackFace))
            && self.blend.RenderTarget[..targets].iter().all(|t| !t.BlendEnable.as_bool() && !t.LogicOpEnable.as_bool())
    }

    /// Takes in one subobject of a stream: its type, then its data at +4
    /// (+8 for those holding pointers). Whether it took anything from it.
    ///
    /// # Safety
    /// `at` points at a whole subobject of type `kind`.
    pub(crate) unsafe fn read(&mut self, kind: u32, at: *const u8) -> bool {
        // SAFETY: the caller passes a whole subobject.
        unsafe {
            let data = at.add(4);
            match kind {
                8 => self.blend = data.cast::<D3D12_BLEND_DESC>().read_unaligned(),
                9 => self.sample_mask = data.cast::<u32>().read_unaligned(),
                10 => self.rasterizer = data.cast::<D3D12_RASTERIZER_DESC>().read_unaligned(),
                11 => {
                    self.depth = data.cast::<D3D12_DEPTH_STENCIL_DESC>().read_unaligned();
                    self.depth_bounds = false;
                }
                21 => {
                    let d = data.cast::<D3D12_DEPTH_STENCIL_DESC1>().read_unaligned();
                    self.depth_bounds = d.DepthBoundsTestEnable.as_bool();
                    self.depth = D3D12_DEPTH_STENCIL_DESC {
                        DepthEnable: d.DepthEnable,
                        DepthWriteMask: d.DepthWriteMask,
                        DepthFunc: d.DepthFunc,
                        StencilEnable: d.StencilEnable,
                        StencilReadMask: d.StencilReadMask,
                        StencilWriteMask: d.StencilWriteMask,
                        FrontFace: d.FrontFace,
                        BackFace: d.BackFace,
                    };
                }
                12 => {
                    let layout = at.add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().read_unaligned();
                    if layout.pInputElementDescs.is_null() {
                        return false;
                    }
                    let elements = std::slice::from_raw_parts(
                        layout.pInputElementDescs,
                        layout.NumElements as usize,
                    );
                    self.names = elements
                        .iter()
                        .map(|e| CStr::from_ptr(e.SemanticName.0.cast()).to_owned())
                        .collect();
                    self.inputs = elements
                        .iter()
                        .zip(&self.names)
                        .map(|(e, name)| D3D12_INPUT_ELEMENT_DESC {
                            SemanticName: PCSTR(name.as_ptr().cast()),
                            Format: DXGI_FORMAT(
                                crate::resource::pc_format(e.Format.0 as u32) as i32
                            ),
                            ..*e
                        })
                        .collect();
                }
                13 => {
                    self.strip_cut =
                        D3D12_INDEX_BUFFER_STRIP_CUT_VALUE(data.cast::<i32>().read_unaligned())
                }
                14 => {
                    self.topology =
                        D3D12_PRIMITIVE_TOPOLOGY_TYPE(data.cast::<i32>().read_unaligned())
                }
                15 => {
                    self.targets = data.cast::<D3D12_RT_FORMAT_ARRAY>().read_unaligned();
                    for f in &mut self.targets.RTFormats {
                        f.0 = crate::resource::target_format(crate::resource::pc_format(
                            f.0 as u32,
                        )) as i32;
                    }
                }
                16 => {
                    let f = data.cast::<u32>().read_unaligned();
                    self.depth_format = DXGI_FORMAT(crate::resource::pc_format(f) as i32);
                }
                17 => self.samples = data.cast::<DXGI_SAMPLE_DESC>().read_unaligned(),
                _ => return false,
            }
        }
        true
    }

    /// Collapses depth-biased shadow PSOs in verified depth formats to a single
    /// shared dynamic-depth-bias host PSO; zero-bias pipelines keep their existing cache entry.
    fn host_raster(&self, dynamic_bias: bool) -> (D3D12_RASTERIZER_DESC, Option<[f32; 3]>) {
        let r = self.rasterizer;
        let bias = [r.DepthBias as f32, r.DepthBiasClamp, r.SlopeScaledDepthBias];
        if dynamic_bias
            && matches!(
                self.depth_format,
                DXGI_FORMAT_D16_UNORM | DXGI_FORMAT_D32_FLOAT | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
            )
            && r.DepthBias.unsigned_abs() <= 1 << 24
            && bias.iter().all(|v| v.is_finite())
            && bias != [0.0; 3]
        {
            (
                D3D12_RASTERIZER_DESC {
                    DepthBias: 0,
                    DepthBiasClamp: 0.0,
                    SlopeScaledDepthBias: 0.0,
                    ..r
                },
                Some(bias),
            )
        } else {
            (r, None)
        }
    }

    /// Everything the state holds, as text: part of a pipeline's name in
    /// its blob on disk and of the key a title pipeline has across runs.
    pub(crate) fn describe(&self) -> String {
        self.describe_raster(self.rasterizer)
    }

    fn describe_raster(&self, raster: D3D12_RASTERIZER_DESC) -> String {
        let inputs: Vec<String> = self
            .inputs
            .iter()
            .zip(&self.names)
            .map(|(e, name)| {
                format!(
                    "{name:?} {} {} {} {} {} {}",
                    e.SemanticIndex, e.Format.0, e.InputSlot, e.AlignedByteOffset, e.InputSlotClass.0, e.InstanceDataStepRate
                )
            })
            .collect();
        let bounds = if self.depth_bounds {
            " depth-bounds"
        } else {
            ""
        };
        format!(
            "{:?} {} {:?} {:?}{bounds} {inputs:?} {} {} {:?} {} {:?}",
            self.blend,
            self.sample_mask,
            raster,
            self.depth,
            self.strip_cut.0,
            self.topology.0,
            self.targets,
            self.depth_format.0,
            self.samples
        )
    }

    fn depth1(&self) -> D3D12_DEPTH_STENCIL_DESC1 {
        let d = &self.depth;
        D3D12_DEPTH_STENCIL_DESC1 {
            DepthEnable: d.DepthEnable,
            DepthWriteMask: d.DepthWriteMask,
            DepthFunc: d.DepthFunc,
            StencilEnable: d.StencilEnable,
            StencilReadMask: d.StencilReadMask,
            StencilWriteMask: d.StencilWriteMask,
            FrontFace: d.FrontFace,
            BackFace: d.BackFace,
            DepthBoundsTestEnable: self.depth_bounds.into(),
        }
    }

    /// The vertex buffer slots the input layout reads.
    fn slots(&self) -> u32 {
        self.inputs
            .iter()
            .fold(0, |m, e| m | 1 << e.InputSlot.min(31))
    }

    /// The input elements with their byte offsets worked out.
    fn elements(&self) -> Vec<Input> {
        let mut next = [0u32; 32];
        self.inputs
            .iter()
            .map(|e| {
                let slot = e.InputSlot.min(31) as usize;
                let format = e.Format.0 as u32;
                let offset = if e.AlignedByteOffset == D3D12_APPEND_ALIGNED_ELEMENT {
                    next[slot]
                } else {
                    e.AlignedByteOffset
                };
                let bytes = crate::resource::element(format).map_or(0, |(b, _)| b as u32);
                next[slot] = offset.saturating_add(bytes);
                Input {
                    slot: slot as u32,
                    offset,
                    format,
                    per_instance: e.InputSlotClass == D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                }
            })
            .collect()
    }
}

/// One input element: vertex buffer slot, byte offset, format.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Input {
    pub(crate) slot: u32,
    pub(crate) offset: u32,
    pub(crate) format: u32,
    pub(crate) per_instance: bool,
}

/// The console's own primitive topology types.
const RECTANGLES: i32 = 19;
const QUADS: i32 = 32;

/// One stage of a host pipeline and where its bindings go.
pub(crate) struct Stage {
    pub(crate) shader: Arc<Shader>,
    /// The root parameter of its user data, and its size in dwords.
    pub(crate) user_data: Option<(u32, u32)>,
    /// Pre-filtered `(user_data_index, root_slot, dword)` for `RootType::Constants`
    /// entries, used by `draw::State`'s constant-only fast-bind path.
    pub(crate) const_user_data: Vec<(u32, u8, u32)>,
    /// Root parameters of its root views: (title root parameter, ours).
    pub(crate) root_cbvs: Vec<(u8, u32)>,
    /// `W11-FLAT-TABLE-ULDC` `space3` flat-table Root CBVs: `(title_table_slot, host_root_param)`.
    pub(crate) flat_tables: Vec<(u8, u32)>,
    /// `W11-PROMO-CBV-ULDC` `space2` promoted constant-buffer Root CBVs: `(PromoCbv, host_root_param)`.
    pub(crate) promo_cbvs: Vec<(larp_shader::emit::PromoCbv, u32)>,
    pub(crate) promo_window: bool,
    pub(crate) canon_unused_cbvs: Vec<u32>,
    pub(crate) root_srvs: Vec<(u8, u32)>,
    /// Root UAVs: one-view tables.
    pub(crate) root_uavs: Vec<(u8, u32)>,
    /// The program walks structures by the sites table
    /// (`larp_shader::emit::sites::listed`) and binds no host structure
    /// view: what `crate::rt::walks_bound` is told of at each bind.
    pub(crate) walks_listed: bool,
    /// Its replacement picks structures from the view heap
    /// (`crate::shader_replace::heap_structures`): each bind keeps what the
    /// heap's structure slots show (`crate::rt::heap_structures`).
    pub(crate) heap_structures: bool,
    /// The stage runs its program's quad mask variant (`Shader::quad_translated`).
    pub(crate) quad: bool,
    /// Root parameter of the layer's constants (`b13 space50`, `crate::tonemap`) when bound.
    pub(crate) layer_constants: Option<u32>,
    /// The stage fell back to the unreplaced translation after D3D12 refused
    /// a pipeline using a shader replacement (`Shader::unreplaced_translated`).
    pub(crate) fallback: bool,
    /// Optional specialized fallback translation (e.g. 64-DW root-sig ULDC fallback).
    pub(crate) specialized: Option<Arc<Translated>>,
    /// What a bind reads of the stage's program ([`Plan`]).
    pub(crate) plan: Plan,
    /// `LARP_BIND_PLAN`: what a bind of the stage does, in one block ([`Steps`]), laid out at the stage's
    /// first bind.
    pub(crate) steps: std::sync::OnceLock<Steps>,
}

/// One thing a bind of a stage does ([`Steps`]): 12 bytes.
#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct Step {
    pub(crate) kind: u8,
    /// The title's root parameter.
    pub(crate) slot: u8,
    /// A user-data value: its dword in the stage's user data. A table: its [`Step::INDEXED`] bits.
    pub(crate) at: u16,
    /// A user-data value: the dword within the title's parameter. A view: our root parameter. A table: the
    /// entries the program reaches.
    pub(crate) dword: u32,
    /// A value the host computes: its kind. A title root SRV: 1 where the program adds the view's early bytes.
    /// A structure view: its number.
    pub(crate) extra: u32,
}

impl Step {
    /// User-data values: a table's place, a dword of the title's constants, a root view's early bytes, a value
    /// the host computes.
    pub(crate) const TABLE: u8 = 1;
    pub(crate) const CONSTANT: u8 = 2;
    pub(crate) const BIAS: u8 = 3;
    pub(crate) const HOST: u8 = 4;
    /// Root views: the title's constant view, the title's raw view, then ours: title memory's directory, a
    /// structure, the tables' words, the heap's strides, the heap's shifts.
    pub(crate) const VIEW_CBV: u8 = 10;
    pub(crate) const VIEW_SRV: u8 = 11;
    pub(crate) const VIEW_MEMORY: u8 = 12;
    pub(crate) const VIEW_STRUCTURE: u8 = 13;
    pub(crate) const VIEW_TABLES: u8 = 14;
    pub(crate) const VIEW_STRIDES: u8 = 15;
    pub(crate) const VIEW_SHIFTS: u8 = 16;
    /// A table of the stage's [`Plan`], in its order.
    pub(crate) const A_TABLE: u8 = 20;
    /// Bits of a table's `at`: it picks views by a root constant; it moves halves through an entry past what a
    /// list holds; it moves halves through entries; it takes an entry's dword as a view's slot alone.
    pub(crate) const INDEXED: u16 = 1;
    pub(crate) const HALVES_FAR: u16 = 2;
    pub(crate) const HALVES: u16 = 4;
    pub(crate) const TAKES_SLOTS: u16 = 8;

    /// The kind of the root view at the title's root parameter `slot` (a raw view if `srv`), as a bind tells
    /// them apart, in its order.
    pub(crate) fn view_kind(srv: bool, slot: u8) -> u8 {
        use larp_shader::emit::{SLOT_MEMORY, SLOT_SHIFTS, SLOT_STRIDES, SLOT_TABLES, sites};
        if !srv {
            Step::VIEW_CBV
        } else if slot == SLOT_MEMORY {
            Step::VIEW_MEMORY
        } else if sites::is_rtas_slot(slot) {
            Step::VIEW_STRUCTURE
        } else if slot == SLOT_TABLES {
            Step::VIEW_TABLES
        } else if slot == SLOT_STRIDES {
            Step::VIEW_STRIDES
        } else if slot == SLOT_SHIFTS {
            Step::VIEW_SHIFTS
        } else {
            Step::VIEW_SRV
        }
    }
}

/// `LARP_BIND_PLAN`: everything a bind of a stage does, worked out once for the stage and laid in one block of
/// memory: the user-data values (where each goes and where it comes from), then the root views (the constant
/// views, then the raw ones, as a bind sets them), then the tables of the [`Plan`] in its order. A bind read
/// the same from the program's translation, the stage's vectors and each table's vectors at every draw: a dozen
/// places in memory no draw before it had touched (a third of the bind).
pub(crate) struct Steps {
    all: Box<[Step]>,
    values: u16,
    views: u16,
    /// The program stores (`Translated::stores`), and by address (`stores_by_address`).
    pub(crate) stores: bool,
    pub(crate) stores_by_address: bool,
    /// The program takes the tables' words with their shifts packed (`Translated::packed_shifts`).
    pub(crate) packed_shifts: bool,
    /// The program moves halves (`half_views`). (The table lists read the translation.)
    #[allow(dead_code)]
    pub(crate) halves: bool,
    /// False where a value does not fit a [`Step`] or is of a kind a bind does not know: the bind reads the
    /// translation as ever.
    pub(crate) usable: bool,
}

impl Steps {
    fn of(stage: &Stage) -> Steps {
        use larp_shader::RootType;
        use larp_shader::emit::USER_VIEW_BIAS;
        let t = stage.translated();
        let mut usable = true;
        let mut all = Vec::new();
        for u in &t.host.user_data {
            let (kind, extra) = match u.root {
                RootType::Table => (Step::TABLE, 0),
                RootType::Constants => (Step::CONSTANT, 0),
                // (extra: whether the view is a root SRV of the stage, whose bias may be wide, `State::root_srv`.)
                RootType::Other(USER_VIEW_BIAS) => (Step::BIAS, u32::from(stage.root_srvs.iter().any(|&(s, _)| s == u.slot))),
                RootType::Other(kind) => (Step::HOST, kind),
                _ => {
                    usable = false;
                    (Step::HOST, 0)
                }
            };
            usable &= u.index <= u32::from(u16::MAX);
            all.push(Step { kind, slot: u.slot, at: u.index as u16, dword: u.dword, extra });
        }
        let values = all.len();
        for (views, srv) in [(&stage.root_cbvs, false), (&stage.root_srvs, true)] {
            for &(slot, param) in views {
                let kind = Step::view_kind(srv, slot);
                let extra = match kind {
                    Step::VIEW_SRV => u32::from(stage.plan.biased(slot)),
                    Step::VIEW_STRUCTURE => u32::from(slot - larp_shader::emit::sites::SLOT_RTAS),
                    _ => 0,
                };
                all.push(Step { kind, slot, at: 0, dword: param, extra });
            }
        }
        let views = all.len() - values;
        for table in &stage.plan.tables {
            let mut at = 0;
            if !table.indexed.is_empty() {
                at |= Step::INDEXED;
            }
            if table.halves.last().is_some_and(|&k| k >= crate::draw::LIST_MOST) {
                at |= Step::HALVES_FAR;
            }
            if !table.half_dwords.is_empty() {
                at |= Step::HALVES;
            }
            if table.every_slot || table.slot_bits.iter().any(|&w| w != 0) {
                at |= Step::TAKES_SLOTS;
            }
            let reach = (table.named.len() as u32).max(table.halves.last().map_or(0, |&k| k + 1));
            all.push(Step { kind: Step::A_TABLE, slot: table.slot, at, dword: reach, extra: 0 });
        }
        usable &= values <= usize::from(u16::MAX) && views <= usize::from(u16::MAX);
        Steps {
            all: all.into(),
            values: values as u16,
            views: views as u16,
            stores: t.stores,
            stores_by_address: t.stores_by_address,
            packed_shifts: t.packed_shifts,
            halves: !t.host.half_views.is_empty(),
            usable,
        }
    }

    pub(crate) fn values(&self) -> &[Step] {
        &self.all[..usize::from(self.values)]
    }

    pub(crate) fn views(&self) -> &[Step] {
        &self.all[usize::from(self.values)..usize::from(self.values) + usize::from(self.views)]
    }

    /// One a table of the stage's [`Plan`], in its order. (As [`Steps::halves`]: not read.)
    #[allow(dead_code)]
    pub(crate) fn tables(&self) -> &[Step] {
        &self.all[usize::from(self.values) + usize::from(self.views)..]
    }
}

/// What a bind of a stage reads of its program alone, laid out once when
/// the host pipeline is made (`crate::draw`'s `bind` and `table_lists`).
pub(crate) struct Plan {
    /// It reads its view tables through lists (`t<SLOT_TABLES>` and/or `space3`/`space2`).
    pub(crate) lists: bool,
    /// It binds `t<SLOT_TABLES>` (`SLOT_TABLES` SRV table); false when all table reads use `space3`.
    pub(crate) needs_t252: bool,
    /// Promoted `space3` flat-table Root CBVs: `(title_table_slot, min_entries)`.
    pub(crate) flat_tables: Vec<(u8, u32)>,
    /// Promoted `space2` constant-buffer Root CBVs (`W11-PROMO-CBV-ULDC`).
    pub(crate) promo_cbvs: Vec<larp_shader::emit::PromoCbv>,
    /// It reads title memory by address (`t<SLOT_MEMORY>`); it traces a
    /// host structure (a structure view's root SRV).
    pub(crate) memory: bool,
    pub(crate) structures: bool,
    /// The root SRV slots whose raw view's early bytes the shader adds
    /// (`USER_VIEW_BIAS`), one bit per slot.
    pub(crate) biased: [u64; 4],
    /// The user-data entry that holds structure view k's title address:
    /// (root parameter, dword).
    pub(crate) structure_user: [Option<(u8, u32)>; larp_shader::emit::sites::RTAS_VIEWS as usize],
    /// The used-resource entries read through tables.
    pub(crate) table_used: Vec<larp_shader::UsedResource>,
    /// The tables whose user-data dword the stage reads or whose entries it
    /// names, by root parameter in order.
    pub(crate) tables: Vec<TablePlan>,
}

/// One table of a [`Plan`].
pub(crate) struct TablePlan {
    pub(crate) slot: u8,
    /// Its used-resource entries.
    pub(crate) used: Vec<larp_shader::UsedResource>,
    /// The kind the stage names entry k as (its first used-resource entry
    /// there), for k up to the highest entry it names.
    pub(crate) named: Vec<Option<larp_shader::ResourceType>>,
    /// The entries it names, a bit each (entry k: bit k % 64 of word
    /// k / 64): what a bind tests a list's owed entries against.
    pub(crate) named_bits: Vec<u64>,
    /// The views it picks by a root constant (`root_indexed_views`).
    pub(crate) indexed: Vec<larp_shader::resource::RootIndexedView>,
    /// The entries the shader moves halves through (`half_views`), in order,
    /// each once; and their dwords as the shader gives them.
    pub(crate) halves: Vec<u32>,
    pub(crate) half_dwords: Vec<u32>,
    /// The entries whose dword the shader takes as a view's slot alone
    /// (`slot_views`), as bits (entry k is bit k % 64 of word k / 64);
    /// `every_slot`: every entry of the table. At the others a buffer
    /// view's bytes may be named by their place.
    pub(crate) slot_bits: Vec<u64>,
    pub(crate) every_slot: bool,
    /// The constant views in the table the shader reads (`constant_reads`):
    /// dword of the view, end of its reads at fixed offsets, reads at
    /// computed ones. Diagnostics builds.
    #[cfg(feature = "diagnostics")]
    pub(crate) constant_reads: Vec<(u32, u32, u32)>,
}

impl Plan {
    fn of(t: &Translated) -> Plan {
        use larp_shader::RootType;
        use larp_shader::emit::{SLOT_MEMORY, SLOT_TABLES, USER_VIEW_BIAS, sites};
        let host = &t.host;
        let mut biased = [0u64; 4];
        for u in host.user_data.iter().filter(|u| u.root == RootType::Other(USER_VIEW_BIAS)) {
            biased[usize::from(u.slot / 64)] |= 1 << (u.slot % 64);
        }
        let mut structure_user = [None; sites::RTAS_VIEWS as usize];
        for (k, user) in structure_user.iter_mut().enumerate() {
            *user = host
                .user_data
                .iter()
                .find(|u| u.root == RootType::Other(sites::USER_RTAS + k as u32))
                .map(|u| (u.slot, u.dword));
        }
        let table_used: Vec<_> = t.used.iter().filter(|u| u.root == RootType::Table).copied().collect();
        let mut slots: Vec<u8> = host
            .user_data
            .iter()
            .filter(|u| u.root == RootType::Table)
            .map(|u| u.slot)
            .chain(table_used.iter().map(|u| u.slot))
            .chain(host.flat_tables.iter().map(|&(slot, _)| slot))
            .chain(host.promo_cbvs.iter().map(|c| c.table_slot))
            .collect();
        slots.sort_unstable();
        slots.dedup();
        let tables = slots
            .into_iter()
            .map(|slot| {
                let used: Vec<_> = table_used.iter().filter(|u| u.slot == slot).copied().collect();
                let mut named = Vec::new();
                for u in &used {
                    let k = (u.table_offset_dwords / 8) as usize;
                    if named.len() <= k {
                        named.resize(k + 1, None);
                    }
                    named[k].get_or_insert(u.kind);
                }
                for cbv in host.promo_cbvs.iter().filter(|c| c.table_slot == slot) {
                    let k = usize::from(cbv.entry_idx);
                    if named.len() <= k {
                        named.resize(k + 1, None);
                    }
                    named[k].get_or_insert(larp_shader::ResourceType::Cbv);
                }
                let mut named_bits = vec![0u64; named.len().div_ceil(64)];
                for (k, _) in named.iter().enumerate().filter(|(_, kind)| kind.is_some()) {
                    named_bits[k / 64] |= 1 << (k % 64);
                }
                let half_dwords: Vec<u32> = host.half_views.iter().filter(|h| h.0 == slot).map(|h| h.1).collect();
                let mut halves: Vec<u32> = half_dwords.iter().map(|d| d / 8).collect();
                halves.sort_unstable();
                halves.dedup();
                TablePlan {
                    slot,
                    used,
                    named,
                    named_bits,
                    indexed: host.root_indexed_views.iter().filter(|v| v.table_slot == slot).copied().collect(),
                    halves,
                    half_dwords,
                    slot_bits: {
                        let mut bits = Vec::new();
                        for v in host.slot_views.iter().filter(|v| v.0 == slot && v.1 != larp_shader::emit::EVERY_ENTRY) {
                            let at = v.1 as usize / 64;
                            if bits.len() <= at {
                                bits.resize(at + 1, 0u64);
                            }
                            bits[at] |= 1 << (v.1 % 64);
                        }
                        bits
                    },
                    every_slot: host.slot_views.contains(&(slot, larp_shader::emit::EVERY_ENTRY)),
                    #[cfg(feature = "diagnostics")]
                    constant_reads: host
                        .constant_reads
                        .iter()
                        .filter(|r| r.0 == slot)
                        .map(|&(_, dword, end, computed)| (dword, end, computed))
                        .collect(),
                }
            })
            .collect();
        let needs_t252 = host.root_srvs.contains(&SLOT_TABLES);
        Plan {
            lists: needs_t252 || !host.flat_tables.is_empty() || !host.promo_cbvs.is_empty(),
            needs_t252,
            flat_tables: host.flat_tables.clone(),
            promo_cbvs: host.promo_cbvs.clone(),
            memory: host.root_srvs.contains(&SLOT_MEMORY),
            structures: host.root_srvs.iter().any(|&s| sites::is_rtas_slot(s)),
            biased,
            structure_user,
            table_used,
            tables,
        }
    }

    /// Whether the shader adds the early bytes of root SRV `slot`'s raw view.
    pub(crate) fn biased(&self, slot: u8) -> bool {
        self.biased[usize::from(slot / 64)] & 1 << (slot % 64) != 0
    }
}

// A translated (not replaced) program whose root SRV is a ray-tracing structure slot and whose site the
// translator lists as reading structures through heap views binds the heap's structures too
// (`LARP_RT_SITE_HEAP_STRUCTURES=1`). Without the switch, as before: replaced programs
// alone, and not in the fallback translation.
fn uses_heap_structures(hash: &str, fallback: bool, replaced: bool, root_srvs: &[u8]) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !crate::perf_flags::env_bool_default_off(&ON, "LARP_RT_SITE_HEAP_STRUCTURES", "translated ray-tracing sites bind heap structures") {
        return !fallback && crate::shader_replace::heap_structures(hash);
    }
    if replaced {
        return crate::shader_replace::heap_structures(hash);
    }
    root_srvs.iter().copied().any(larp_shader::emit::sites::is_rtas_slot)
        && u64::from_str_radix(hash, 16).is_ok_and(larp_shader::emit::sites::heap_views)
}
impl Stage {
    /// `LARP_BIND_PLAN`: the stage's [`Steps`], laid out at the first ask (the stage is whole by its first
    /// bind).
    pub(crate) fn steps(&self) -> &Steps {
        self.steps.get_or_init(|| Steps::of(self))
    }

    pub(crate) fn translated(&self) -> &Translated {
        if let Some(t) = &self.specialized {
            return t;
        }
        if self.quad {
            self.shader.quad_translated()
        } else if self.fallback {
            self.shader.unreplaced_translated()
        } else {
            self.shader.translated()
        }
        .expect("host pipelines are made from translated shaders")
    }
}

// A weak index lets existing warm-and-release policies reclaim driver objects.
type ShadowSlot = Mutex<Option<ID3D12PipelineState>>;
static SHADOWS: LazyLock<Mutex<HashMap<String, Weak<ShadowSlot>>>> = LazyLock::new(Default::default);

/// Driver pipelines one title pipeline took from another's with the same name (`LARP_RESIDENT_PSO`).
static RESIDENT_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The driver pipeline named `name`: with `dynamic` (dynamic depth bias) or with `LARP_RESIDENT_PSO=1`, one per name
/// for every title pipeline that names it while one holds it, made by the first; else made by `create` alone.
///
/// Title pipelines whose translation names the same driver pipeline (the blob name hashes the root signature
/// and its places, every stage's code and the whole graphics state, `super::blobs::name_with_hdr`) share one driver
/// object, as the depth-bias ones did here already. The index the depth-bias pipelines use takes them, and
/// each keeps its own root signature (made from the same serialized description).
/// None is shared while a pipeline is made for its blob alone (`super::blobs::warming_now`): such a one
/// is released right after, and its creation may be passed over, which a shared answer would hide.
fn shadow_pipeline(
    name: &str,
    dynamic: bool,
    create: impl FnOnce() -> windows::core::Result<ID3D12PipelineState>,
) -> windows::core::Result<(ID3D12PipelineState, Option<Arc<ShadowSlot>>)> {
    let resident = !dynamic && crate::perf_flags::resident_pso() && !super::blobs::warming_now();
    // An idle hydration's driver call (`LARP_PSO_IDLE_HYDRATE`) holds no shared slot across its creation.
    if (!dynamic && !resident) || super::blobs::is_cached_only() {
        return create().map(|pso| (pso, None));
    }
    let slot = {
        let mut shadows = SHADOWS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = shadows.get(name).and_then(Weak::upgrade) {
            slot
        } else {
            if shadows.len() == shadows.capacity() {
                shadows.retain(|_, slot| slot.strong_count() != 0);
            }
            let slot = Arc::new(Mutex::new(None));
            shadows.insert(name.to_owned(), Arc::downgrade(&slot));
            slot
        }
    };
    // Only builds for this exact shader code and normalized render state wait on each other.
    let mut entry = slot.lock().unwrap_or_else(|e| e.into_inner());
    let pso = match entry.as_ref() {
        Some(pso) => {
            if resident {
                let n = RESIDENT_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!(shared = n, "host pipeline: title pipelines given a driver pipeline made for another (LARP_RESIDENT_PSO)");
                }
            }
            pso.clone()
        }
        None => {
            let pso = create()?;
            *entry = Some(pso.clone());
            pso
        }
    };
    drop(entry);
    Ok((pso, Some(slot)))
}

pub(crate) struct HostPipeline {
    pub(crate) depth_bias: Option<[f32; 3]>,
    _shared_shadow: Option<Arc<ShadowSlot>>,
    /// A compute pipeline (else graphics).
    pub(crate) compute: bool,
    /// A mesh pipeline (graphics without vertex input).
    pub(crate) mesh: bool,
    pub(crate) pso: ID3D12PipelineState,
    pub(crate) root: ID3D12RootSignature,
    /// Vertex, then pixel stage, or the compute stage.
    pub(crate) stages: Vec<Stage>,
    pub(crate) uber: Option<super::dual::Twin>,
    pub(crate) gfx_canon: bool,
    pub(crate) t4_shader_facts: std::sync::OnceLock<(bool, bool)>,
    /// The vertex buffer slots it reads (bit per slot).
    pub(crate) slots: u32,
    pub(crate) inputs: Vec<Input>,
    /// Has the geometry stage that completes the console's rectangles
    /// (`larp_shader::emit::rect_list_gs`): its rectangle draws go out
    /// as the title gives them, three vertices a rectangle.
    pub(crate) rects: bool,
    /// Its shaders, for reports of slow submissions.
    pub(crate) name: std::sync::Arc<str>,
    /// Its depth, stencil, cull and blend state in short, for the frame
    /// listing (empty for compute).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(crate) state: String,
    /// The title's sample count and sample mask for it (1 and all enabled for
    /// compute): what the quad sample mask is compared with
    /// (`crate::draw::State::quad_class`).
    pub(crate) samples: u32,
    pub(crate) sample_mask: u32,
    /// Cached compute `USER_GROUP_BASE` `(root_param, dword_index)` for indirect
    /// dispatch, and `Some` when this compute shader requires indirect split clamping
    /// (`!indirect::bounded`). Avoids `Shader::translated()` + linear scan on every
    /// `ExecuteIndirect`.
    pub(crate) group_base: Option<(u32, u32)>,
    pub(crate) indirect_split: Option<(u32, u32)>,
    /// True when consecutive binds with only `Root::Constants` changes can
    /// safely skip descriptor table / root view resolution.
    pub(crate) fast_bind_const_only: bool,
    /// A quad mask variant (`super::quad_pipeline`) of a title pipeline with
    /// no pixel stage, which it was given (`super::quad_mask_stage`).
    pub(crate) quad_stage: bool,
    /// True for exposure histogram sums (`214cae4f6e1ef745`), which the title
    /// dispatches right after clearing the histograms without a barrier.
    pub(crate) exposure_wait: bool,
    /// What the card's time spent in it goes under (`crate::cardzones::pipeline`): made at its
    /// first mark and kept for the run.
    pub(crate) card_name: std::sync::OnceLock<&'static str>,
    /// `LARP_REMAKE_QUEUE`: [`GraphicsState::order_free`] of the state it was made from (false for compute).
    pub(crate) order_free: bool,
    /// [`HostPipeline::order_free`] and no stage of it storing into title memory, found at the first asking.
    pub(crate) held_free: std::sync::OnceLock<bool>,
}

/// Thread-safe negative fallback cache for mesh pipelines whose shader
/// replacement failed `CreatePipelineState` while the unreplaced translation
/// succeeded. Keyed by `(mesh_hash, pixel_hash, quad, dynamic)` so repeated graphics
/// state variants for the same failing shader pair skip the doomed replacement
/// compile directly instead of retrying ~2.5x per pair or mid-window.
type MeshFallbackKey = (String, Option<String>, bool, bool);

static REFUSED_MESH_REPLACEMENTS: LazyLock<RwLock<HashSet<MeshFallbackKey>>> =
    LazyLock::new(|| RwLock::new(HashSet::new()));

static REFUSED_MESH_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

static REFUSED_MESH_CACHE_HITS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn mesh_fallback_key(
    mesh: Option<&Arc<Shader>>,
    pixel: Option<&Arc<Shader>>,
    quad: bool,
    dynamic: bool,
) -> Option<MeshFallbackKey> {
    let ms = mesh?;
    Some((ms.hash.clone(), pixel.map(|ps| ps.hash.clone()), quad, dynamic))
}

fn is_transient_pso_error(hresult: i32) -> bool {
    const E_OUTOFMEMORY: i32 = 0x8007_000Eu32 as i32;
    const DXGI_ERROR_DEVICE_REMOVED: i32 = 0x887A_0005u32 as i32;
    const DXGI_ERROR_DEVICE_HUNG: i32 = 0x887A_0006u32 as i32;
    const DXGI_ERROR_DEVICE_RESET: i32 = 0x887A_0007u32 as i32;
    matches!(
        hresult,
        E_OUTOFMEMORY | DXGI_ERROR_DEVICE_REMOVED | DXGI_ERROR_DEVICE_HUNG | DXGI_ERROR_DEVICE_RESET
    )
}

fn is_mesh_replacement_refused(key: &MeshFallbackKey) -> bool {
    if REFUSED_MESH_COUNT.load(std::sync::atomic::Ordering::Acquire) == 0 {
        return false;
    }
    let guard = REFUSED_MESH_REPLACEMENTS.read().unwrap_or_else(|e| e.into_inner());
    guard.contains(key)
}

fn record_mesh_replacement_refused(key: MeshFallbackKey) -> bool {
    let mut guard = REFUSED_MESH_REPLACEMENTS.write().unwrap_or_else(|e| e.into_inner());
    let inserted = guard.insert(key);
    if inserted {
        REFUSED_MESH_COUNT.store(guard.len(), std::sync::atomic::Ordering::Release);
    }
    inserted
}

/// Logs a pipeline that gets no host pipeline, once per reason.
fn refuse(reason: &'static str, shaders: &[Arc<Shader>]) -> Option<HostPipeline> {
    static SEEN: std::sync::Mutex<Vec<&str>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&reason) {
        seen.push(reason);
        tracing::warn!(?shaders, "host pipeline: none for this pipeline, {reason}");
    }
    None
}

pub(crate) const MAX_ROOT_SIGNATURE_DWORDS: u32 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RootDataStatic {
    Off,
    Safe,
    AllReadOnly,
}

pub(crate) fn descriptor_range_flags(
    uav: bool,
    slot: u8,
    mode: RootDataStatic,
) -> D3D12_DESCRIPTOR_RANGE_FLAGS {
    if !uav && mode != RootDataStatic::Off && slot == larp_shader::emit::SLOT_TABLES {
        D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
            | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE
    } else {
        D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
            | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
    }
}

pub(crate) fn root_descriptor_flags(
    kind: D3D12_ROOT_PARAMETER_TYPE,
    slot: u8,
    mode: RootDataStatic,
) -> D3D12_ROOT_DESCRIPTOR_FLAGS {
    if mode == RootDataStatic::Off || kind == D3D12_ROOT_PARAMETER_TYPE_UAV {
        return D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE;
    }
    if kind == D3D12_ROOT_PARAMETER_TYPE_CBV {
        return D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE;
    }
    if kind == D3D12_ROOT_PARAMETER_TYPE_SRV {
        if slot == larp_shader::emit::SLOT_MEMORY || larp_shader::emit::sites::is_rtas_slot(slot) {
            return D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE;
        }
        if slot == larp_shader::emit::SLOT_SHIFTS || slot == larp_shader::emit::SLOT_STRIDES {
            return D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE;
        }
        if mode == RootDataStatic::AllReadOnly {
            return D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE;
        }
    }
    D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE
}

// The programs that read the layer's constants: replaced ones, and those the HDR join grades (none without
// `LARP_HDR_JOIN=1`, the join's tag none then).
fn hdr_layer_constants(hash: &str) -> bool {
    crate::shader_replace::layer_constants(hash)
        || u64::from_str_radix(hash, 16).is_ok_and(larp_shader::emit::hdr_join::needs_layer_constants)
}

// `LARP_HDR_JOIN=1`: the layer's constants as a root CBV.
fn hdr_layer_cbv(visibility: D3D12_SHADER_VISIBILITY) -> D3D12_ROOT_PARAMETER1 {
    D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                ShaderRegister: crate::tonemap::LAYER_CONSTANTS_REGISTER,
                RegisterSpace: crate::tonemap::LAYER_CONSTANTS_SPACE,
                Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
            },
        },
        ShaderVisibility: visibility,
    }
}

pub(crate) fn root_signature_dwords(params: &[D3D12_ROOT_PARAMETER1]) -> u32 {
    params
        .iter()
        .map(|p| match p.ParameterType {
            D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => unsafe { p.Anonymous.Constants.Num32BitValues },
            D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => 1,
            D3D12_ROOT_PARAMETER_TYPE_CBV
            | D3D12_ROOT_PARAMETER_TYPE_SRV
            | D3D12_ROOT_PARAMETER_TYPE_UAV => 2,
            _ => 0,
        })
        .sum()
}

fn w42_ps_uldc_preserve() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    crate::perf_flags::env_bool_default_off(
        &ON,
        "LARP_W42_PS_ULDC_PRESERVE",
        "preserve pixel flat tables on >64 DWORD graphics roots",
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RootBudgetRetry {
    DropPromo,
    DropNonPixelFlat,
    DropAllFlat,
}

impl RootBudgetRetry {
    fn next(
        params: &[D3D12_ROOT_PARAMETER1],
        dwords: u32,
        previous: Option<Self>,
        preserve_pixel_flat: bool,
    ) -> Option<Self> {
        if dwords <= MAX_ROOT_SIGNATURE_DWORDS || previous == Some(Self::DropAllFlat) {
            return None;
        }
        let mut any_promo = false;
        let mut pixel_flat = false;
        let mut non_pixel_flat = false;
        for p in params {
            if p.ParameterType == D3D12_ROOT_PARAMETER_TYPE_CBV {
                // SAFETY: A root CBV uses the Descriptor member.
                let space = unsafe { p.Anonymous.Descriptor.RegisterSpace };
                if space == larp_shader::emit::PROMO_CBV_SPACE {
                    any_promo = true;
                } else if space == larp_shader::emit::FLAT_TABLE_SPACE {
                    if p.ShaderVisibility == D3D12_SHADER_VISIBILITY_PIXEL {
                        pixel_flat = true;
                    } else {
                        non_pixel_flat = true;
                    }
                }
            }
        }
        if previous.is_none() && any_promo {
            Some(Self::DropPromo)
        } else if preserve_pixel_flat
            && pixel_flat
            && non_pixel_flat
            && previous != Some(Self::DropNonPixelFlat)
        {
            Some(Self::DropNonPixelFlat)
        } else if pixel_flat || non_pixel_flat {
            Some(Self::DropAllFlat)
        } else {
            None
        }
    }

    fn retranslate(self, visibility: D3D12_SHADER_VISIBILITY, flat: bool, promo: bool) -> bool {
        match self {
            Self::DropPromo => promo,
            Self::DropNonPixelFlat => visibility != D3D12_SHADER_VISIBILITY_PIXEL && flat,
            Self::DropAllFlat => flat || promo,
        }
    }
}

pub(crate) fn hash_root_blob(bytes: &[u8]) -> [u64; 2] {
    let h = blake3::hash(bytes);
    let b = h.as_bytes();
    [
        u64::from_le_bytes(b[0..8].try_into().unwrap()),
        u64::from_le_bytes(b[8..16].try_into().unwrap()),
    ]
}

impl HostPipeline {
    /// A host pipeline for vertex and pixel shaders with the graphics
    /// state `g`, or for one compute shader. With `quad`, the quad mask
    /// variant of the graphics one (`super::quad_pipeline`).
    pub(crate) fn new(shaders: &[Arc<Shader>], g: Option<&GraphicsState>, quad: bool) -> Option<HostPipeline> {
        let dynamic = g.is_some_and(|g| g.host_raster(true).1.is_some()) && host()?.dynamic_depth_bias;
        let made = Self::build(shaders, g, quad, dynamic, false, true);
        if dynamic && made.is_none() && !super::blobs::passed_over() && !super::blobs::is_cached_only() {
            return Self::build(shaders, g, quad, false, false, true);
        }
        made
    }

    fn build(
        shaders: &[Arc<Shader>],
        g: Option<&GraphicsState>,
        quad: bool,
        dynamic: bool,
        fallback: bool,
        try_gfx_canon: bool,
    ) -> Option<HostPipeline> {
        let _zone = larp_tracy::zone!("host pipeline", "{shaders:?}");
        // For the report when the host device is removed: what this thread
        // has on disk from here on.
        super::blobs::label(format!("{shaders:?}"));
        let find = |stage| shaders.iter().find(|s| s.stage == stage);
        let compute = match shaders {
            [cs] if cs.stage == "compute" => Some(cs),
            _ => None,
        };
        if compute.is_none()
            && shaders
                .iter()
                .any(|s| !matches!(s.stage, "vertex" | "pixel" | "mesh"))
        {
            return refuse(
                "only vertex, mesh, pixel and compute stages are translated",
                shaders,
            );
        }
        let mesh = find("mesh");
        let pixel = find("pixel");
        let mesh_key = if !fallback && mesh.is_some() {
            if REFUSED_MESH_COUNT.load(std::sync::atomic::Ordering::Acquire) > 0 {
                mesh_fallback_key(mesh, pixel, quad, dynamic)
            } else {
                None
            }
        } else {
            None
        };
        let fallback = if !fallback
            && let Some(ref key) = mesh_key
            && is_mesh_replacement_refused(key)
        {
            let hits = REFUSED_MESH_CACHE_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            tracing::debug!(
                ?shaders,
                cache_hits = hits,
                "host mesh pipeline: skipping known-refused shader replacement via negative fallback cache"
            );
            true
        } else {
            fallback
        };
        if quad && compute.is_some() {
            return refuse("a quad mask variant of a compute pipeline", shaders);
        }
        // The variant's pixel stage where the pipeline has none.
        let quad_stage = match (quad, find("pixel"), mesh.or(find("vertex"))) {
            (true, None, Some(first)) => Some(super::quad_mask_stage(first)?),
            _ => None,
        };
        // Each stage, and whether it runs its program's quad mask variant.
        let stages = if let Some(cs) = compute {
            vec![(cs, D3D12_SHADER_VISIBILITY_ALL, false)]
        } else {
            let first = match (mesh, find("vertex")) {
                (Some(ms), _) => (ms, D3D12_SHADER_VISIBILITY_MESH, false),
                (None, Some(vs)) => (vs, D3D12_SHADER_VISIBILITY_VERTEX, false),
                (None, None) => return refuse("no vertex or mesh shader", shaders),
            };
            let mut stages = vec![first];
            stages.extend(find("pixel").map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL, quad)));
            stages.extend(quad_stage.as_ref().map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL, false)));
            stages
        };
        if mesh.is_some() && !host()?.mesh_shaders() {
            return refuse("the host GPU has no mesh shaders (or no shader model 6.6)", shaders);
        }
        fn translation(s: &Shader, quad: bool, fallback: bool) -> Option<&Translated> {
            // The idle hydration pass translates nothing itself.
            if super::blobs::is_cached_only() {
                return if quad {
                    s.quad.get()?.as_ref()
                } else if fallback {
                    s.unreplaced.get()?.as_ref()
                } else {
                    s.translated.get()?.as_ref()
                };
            }
            if quad {
                s.quad_translated()
            } else if fallback {
                s.unreplaced_translated()
            } else {
                s.translated()
            }
        }
        let mut can_fallback = false;
        for &(s, _, quad) in &stages {
            let t = translation(s, quad, fallback)?;
            if !fallback && !quad && t.replaced {
                can_fallback = true;
            }
        }
        // Pre-PSO inter-stage 16-bit/32-bit signature linkage check: avoids a
        // wasted CreatePipelineState E_INVALIDARG if a replacement ever disagrees
        // with a translated partner stage (e.g. if W6-MESH-F16-INTRINSIC-SRAM=0).
        if !fallback && can_fallback && compute.is_none() && stages.len() >= 2 {
            for pair in stages.windows(2) {
                let prod = translation(pair[0].0, pair[0].2, false)?;
                let cons = translation(pair[1].0, pair[1].2, false)?;
                let matched = prod.dxil_bytes(pair[0].0).zip(cons.dxil_bytes(pair[1].0)).is_some_and(|(prod, cons)| {
                    crate::shader_replace::stages_link_compatible(&prod, &cons)
                });
                if !matched {
                    tracing::warn!(
                        ?shaders,
                        "host pipeline: stage signature width mismatch with shader replacement, using translation"
                    );
                    return Self::build(shaders, g, quad, dynamic, true, try_gfx_canon);
                }
            }
        }
        if compute.is_none() && g.is_none() {
            return refuse("graphics state not kept (plain description)", shaders);
        }
        let host = host()?;
        // System root SRVs bound to the same GPU VA in every stage (the heap's
        // shifts/strides tables and the title-memory directory): when both
        // stages of a graphics pipeline declare one, share a single root
        // parameter (`SHADER_VISIBILITY_ALL`, bounded by the `DENY_*` flags) to
        // shrink the root signature and skip duplicate root-view binds.
        let is_shared_sys_srv = |slot: u8| {
            slot == larp_shader::emit::SLOT_SHIFTS
                || slot == larp_shader::emit::SLOT_STRIDES
                || slot == larp_shader::emit::SLOT_MEMORY
        };
        let mut shared_sys_srvs: Vec<(u8, u32)> = Vec::new();

        let bank0 = super::cs_canon::cs_bank0();
        let cs_canon_on = bank0.s23() || bank0.single_root() || super::cs_canon::cs_canon_root_env_enabled();
        let cs_single_root = bank0.single_root();
        let mut specialized_stages: Vec<Option<Arc<Translated>>> = vec![None; stages.len()];
        fn resolve_stage<'a>(
            stages: &'a [(&'a Arc<Shader>, D3D12_SHADER_VISIBILITY, bool)],
            spec: &'a [Option<Arc<Translated>>],
            i: usize,
            fallback: bool,
        ) -> Option<&'a Translated> {
            if let Some(s) = spec.get(i).and_then(|o| o.as_deref()) {
                return Some(s);
            }
            stages.get(i).and_then(|&(s, _, q)| {
                if q {
                    s.quad_translated()
                } else if fallback {
                    s.unreplaced_translated()
                } else {
                    s.translated()
                }
            })
        }

        let mut bound = Vec::new();
        let mut places = Vec::new();
        let mut canon_made: Option<(ID3D12RootSignature, Arc<[u8]>)> = None;
        let aniso16 = super::samplers::aniso16_enabled();
        let mut gfx_canon = false;
        let has_layer_constants = stages
            .iter()
            .any(|(s, _, _)| hdr_layer_constants(&s.hash));
        // The HDR join's tag of the pipeline's programs, salting its name (`LARP_HDR_JOIN=1`; none without it).
        let hdr_mode = stages.iter().find_map(|(shader, _, _)| {
            u64::from_str_radix(&shader.hash, 16).ok().and_then(larp_shader::emit::hdr_join::cache_tag)
        });
        if try_gfx_canon
            && !has_layer_constants
            && compute.is_none()
            && !quad
            && g.is_some_and(|g| g.topology.0 != RECTANGLES)
            && super::gfx_canon::unified_root()
        {
            let mut hosts = Vec::with_capacity(stages.len());
            for (i, &(_, visibility, _)) in stages.iter().enumerate() {
                let translated = resolve_stage(&stages, &specialized_stages, i, fallback)?;
                hosts.push((&translated.host, visibility, translated.replaced));
            }
            if let Ok(mapped) = super::gfx_canon::try_map(&hosts, true) {
                let (params, _ranges) = super::gfx_canon::desc(mapped.kind, RootDataStatic::Off);
                let flags = root_flags(false, mapped.kind.mesh(), true, !mapped.kind.mesh(), host.mesh_shaders());
                let samplers = super::gfx_canon::shared_samplers(aniso16);
                if let Ok(root) = root_signature(&host.device, &params, &samplers, flags) {
                    places = super::samplers::places(&host.device, &super::cs_canon::title_static_samplers(aniso16));
                    for (i, mapped) in mapped.stages.into_iter().enumerate() {
                        let (shader, _, quad) = stages[i];
                        let translated = resolve_stage(&stages, &specialized_stages, i, fallback)?;
                        let t = &translated.host;
                        bound.push(Stage {
                            shader: shader.clone(),
                            user_data: mapped.user_data,
                            const_user_data: t.user_data.iter()
                                .filter(|u| u.root == larp_shader::native::RootType::Constants)
                                .map(|u| (u.index, u.slot, u.dword))
                                .collect(),
                            root_cbvs: Vec::new(),
                            flat_tables: mapped.flat_tables,
                            promo_cbvs: mapped.promo_cbvs,
                            promo_window: t.user_data.iter().any(|u| {
                                u.root == larp_shader::native::RootType::Other(larp_shader::emit::USER_PROMO_DELTAS_WIDE)
                            }),
                            canon_unused_cbvs: mapped.unused_cbv_params,
                            root_srvs: mapped.root_srvs,
                            root_uavs: Vec::new(),
                            walks_listed: u64::from_str_radix(&shader.hash, 16).is_ok_and(larp_shader::emit::sites::listed),
                            heap_structures: uses_heap_structures(&shader.hash, fallback, translated.replaced, &t.root_srvs),
                            quad,
                            layer_constants: None,
                            fallback,
                            specialized: specialized_stages[i].clone(),
                            plan: Plan::of(translated),
                            steps: std::sync::OnceLock::new(),
                        });
                    }
                    canon_made = Some(root);
                    gfx_canon = true;
                }
            }
        }

        if !has_layer_constants && cs_canon_on && compute.is_some() && stages.len() == 1 {
            let (shader, _, quad) = stages[0];
            let translated = resolve_stage(&stages, &specialized_stages, 0, fallback)?;
            let t = &translated.host;
            let global = cs_single_root && super::cs_canon::global_title_eligible(t, translated.replaced);
            let (promoted_samplers, mapped) = if global {
                (super::cs_canon::title_static_samplers(aniso16), super::cs_canon::map_compute_stage_global(t))
            } else {
                let (registers, promoted) = super::cs_canon::declared_static_samplers(t, aniso16);
                let mapped = super::cs_canon::map_compute_stage_with_samplers(t, &registers, &promoted);
                (promoted, mapped)
            };
            let root_key = |key: super::cs_canon::CsCanonKey| {
                if global {
                    super::cs_canon::CsCanonRootKey::GlobalTitle {
                        kind: key.kind,
                        root_data: RootDataStatic::Off,
                        aniso16,
                    }
                } else {
                    super::cs_canon::CsCanonRootKey::Keyed(key, RootDataStatic::Off)
                }
            };
            match mapped.map(|mapped| (root_key(mapped.key.clone()), mapped)) {
                Ok((key, mapped)) => match key.blob() {
                    Ok((bytes, _hash)) => match key.root(&host.device, &bytes) {
                        Ok(root) => {
                            places = super::samplers::places(&host.device, &promoted_samplers);
                            let promo_window = t.user_data.iter().any(|u| {
                                u.root == larp_shader::RootType::Other(larp_shader::emit::USER_PROMO_DELTAS_WIDE)
                            });
                            bound.push(Stage {
                                shader: shader.clone(),
                                user_data: mapped.user_data,
                                const_user_data: t
                                    .user_data
                                    .iter()
                                    .filter(|u| u.root == larp_shader::native::RootType::Constants)
                                    .map(|u| (u.index, u.slot, u.dword))
                                    .collect(),
                                root_cbvs: Vec::new(),
                                flat_tables: mapped.flat_tables,
                                promo_cbvs: mapped.promo_cbvs,
                                promo_window,
                                canon_unused_cbvs: mapped.unused_cbv_params,
                                root_srvs: mapped.root_srvs,
                                root_uavs: mapped.root_uavs,
                                walks_listed: !t.root_srvs.iter().any(|&s| larp_shader::emit::sites::is_rtas_slot(s))
                                    && u64::from_str_radix(&shader.hash, 16).is_ok_and(larp_shader::emit::sites::listed),
                                heap_structures: uses_heap_structures(&shader.hash, fallback, translated.replaced, &t.root_srvs),
                                quad,
                                layer_constants: None,
                                fallback,
                                specialized: specialized_stages[0].clone(),
                                plan: Plan::of(translated),
                                steps: std::sync::OnceLock::new(),
                            });
                            super::cs_canon::record_hit(key.kind());
                            canon_made = Some((root, Arc::<[u8]>::from(bytes)));
                        }
                        Err(e) => {
                            super::cs_canon::record_fallback();
                            tracing::warn!(error = %e, ?shaders, ?key, "cs_canon root signature: create failed, falling back to bespoke");
                        }
                    },
                    Err(e) => {
                        super::cs_canon::record_fallback();
                        tracing::warn!(error = %e, ?shaders, ?key, "cs_canon root signature: serialize failed, falling back to bespoke");
                    }
                },
                Err(reason) => {
                    let _ = reason;
                    super::cs_canon::record_fallback();
                }
            }
        }

        let (root, root_blob) = if let Some(made) = canon_made {
            made
        } else {
            // The root signature the translated shaders' bindings define.
            let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
            // The ranges table parameters point at, alive until the root
            // signature is made.
            let mut ranges: Vec<Box<D3D12_DESCRIPTOR_RANGE1>> = Vec::new();
            let mut samplers = Vec::new();
            // Rebuild once per fallback: promo, non-pixel flat tables, then all flat tables.
            let mut previous_retry = None;
            loop {
                params.clear();
                ranges.clear();
                samplers.clear();
                bound.clear();
                places.clear();
                shared_sys_srvs.clear();
                let both_use_sys_srv = |slot: u8| {
                    compute.is_none()
                        && stages.len() >= 2
                        && is_shared_sys_srv(slot)
                        && (0..stages.len()).all(|i| {
                            resolve_stage(&stages, &specialized_stages, i, fallback)
                                .is_some_and(|tr| tr.host.root_srvs.contains(&slot))
                        })
                };
                for (i, &(shader, visibility, quad)) in stages.iter().enumerate() {
                    let translated = resolve_stage(&stages, &specialized_stages, i, fallback)?;
                    let t = &translated.host;
                    let promo_window = t.user_data.iter().any(|u| {
                        u.root == larp_shader::RootType::Other(larp_shader::emit::USER_PROMO_DELTAS_WIDE)
                    });
                    let mut stage = Stage {
                        shader: shader.clone(),
                        user_data: None,
                        const_user_data: t
                            .user_data
                            .iter()
                            .filter(|u| u.root == larp_shader::native::RootType::Constants)
                            .map(|u| (u.index, u.slot, u.dword))
                            .collect(),
                        root_cbvs: Vec::new(),
                        flat_tables: Vec::new(),
                        promo_cbvs: Vec::new(),
                        promo_window,
                        canon_unused_cbvs: Vec::new(),
                        root_srvs: Vec::new(),
                        root_uavs: Vec::new(),
                        walks_listed: !t.root_srvs.iter().any(|&s| larp_shader::emit::sites::is_rtas_slot(s))
                            && u64::from_str_radix(&shader.hash, 16).is_ok_and(larp_shader::emit::sites::listed),
                        heap_structures: uses_heap_structures(&shader.hash, fallback, translated.replaced, &t.root_srvs),
                        quad,
                        layer_constants: None,
                        fallback,
                        specialized: specialized_stages[i].clone(),
                        plan: Plan::of(translated),
                        steps: std::sync::OnceLock::new(),
                    };
                    if crate::hdr::join_asked() {
                        // `LARP_HDR_JOIN=1`: the layer's constants as a root CBV, for replaced and joined
                        // programs alike.
                        if hdr_layer_constants(&shader.hash) {
                            stage.layer_constants = Some(params.len() as u32);
                            params.push(hdr_layer_cbv(visibility));
                        }
                    } else if !fallback && crate::shader_replace::layer_constants(&shader.hash) {
                        stage.layer_constants = Some(params.len() as u32);
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                Constants: D3D12_ROOT_CONSTANTS {
                                    ShaderRegister: crate::tonemap::LAYER_CONSTANTS_REGISTER,
                                    RegisterSpace: crate::tonemap::LAYER_CONSTANTS_SPACE,
                                    Num32BitValues: crate::tonemap::LAYER_CONSTANTS_DWORDS,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                    }
                    let dwords = t.user_data_dwords();
                    if dwords > 0 {
                        stage.user_data = Some((params.len() as u32, dwords));
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                Constants: D3D12_ROOT_CONSTANTS {
                                    ShaderRegister: 0,
                                    RegisterSpace: USER_DATA_SPACE,
                                    Num32BitValues: dwords,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                    }
                    for (slots, kind, out) in [
                        (&t.root_cbvs, D3D12_ROOT_PARAMETER_TYPE_CBV, &mut stage.root_cbvs),
                        (&t.root_srvs, D3D12_ROOT_PARAMETER_TYPE_SRV, &mut stage.root_srvs),
                        (&t.root_uavs, D3D12_ROOT_PARAMETER_TYPE_UAV, &mut stage.root_uavs),
                    ] {
                        for &slot in slots {
                            let uav = kind == D3D12_ROOT_PARAMETER_TYPE_UAV;
                            let tabled = if uav {
                                !(slot == larp_shader::emit::SLOT_FAULTS
                                    || slot == larp_shader::emit::sites::SLOT_RT_COUNTS
                                    || crate::rt::is_positions_slot(slot))
                            } else {
                                kind == D3D12_ROOT_PARAMETER_TYPE_SRV && slot == larp_shader::emit::SLOT_TABLES
                            };
                            if tabled {
                                let range_flags = if uav {
                                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
                                } else {
                                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE
                                };
                                ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                                    RangeType: if uav {
                                        D3D12_DESCRIPTOR_RANGE_TYPE_UAV
                                    } else {
                                        D3D12_DESCRIPTOR_RANGE_TYPE_SRV
                                    },
                                    NumDescriptors: 1,
                                    BaseShaderRegister: u32::from(slot),
                                    RegisterSpace: ROOT_CBV_SPACE,
                                    Flags: range_flags,
                                    OffsetInDescriptorsFromTableStart: 0,
                                }));
                                let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                                out.push((slot, params.len() as u32));
                                params.push(D3D12_ROOT_PARAMETER1 {
                                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                            NumDescriptorRanges: 1,
                                            pDescriptorRanges: range,
                                        },
                                    },
                                    ShaderVisibility: visibility,
                                });
                            } else if kind == D3D12_ROOT_PARAMETER_TYPE_SRV && both_use_sys_srv(slot) {
                                let param = match shared_sys_srvs.iter().find(|&&(s, _)| s == slot) {
                                    Some(&(_, p)) => p,
                                    None => {
                                        let p = params.len() as u32;
                                        shared_sys_srvs.push((slot, p));
                                        params.push(D3D12_ROOT_PARAMETER1 {
                                            ParameterType: kind,
                                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                                    ShaderRegister: u32::from(slot),
                                                    RegisterSpace: ROOT_CBV_SPACE,
                                                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                                                },
                                            },
                                            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
                                        });
                                        p
                                    }
                                };
                                out.push((slot, param));
                            } else {
                                out.push((slot, params.len() as u32));
                                let desc_flags = if kind == D3D12_ROOT_PARAMETER_TYPE_SRV
                                    && larp_shader::emit::sites::is_rtas_slot(slot)
                                {
                                    D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE
                                } else {
                                    D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE
                                };
                                params.push(D3D12_ROOT_PARAMETER1 {
                                    ParameterType: kind,
                                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                        Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                            ShaderRegister: u32::from(slot),
                                            RegisterSpace: ROOT_CBV_SPACE,
                                            Flags: desc_flags,
                                        },
                                    },
                                    ShaderVisibility: visibility,
                                });
                            }
                        }
                    }
                    for &(slot, _) in &t.flat_tables {
                        stage.flat_tables.push((slot, params.len() as u32));
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                    ShaderRegister: u32::from(slot),
                                    RegisterSpace: larp_shader::emit::FLAT_TABLE_SPACE,
                                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                    }
                    let stage_cap = larp_shader::emit::stage_max_promo(t.stage);
                    for &cbv in &t.promo_cbvs {
                        if usize::from(cbv.reg) >= stage_cap {
                            return refuse("promo CBV register exceeds stage cap", shaders);
                        }
                        stage.promo_cbvs.push((cbv, params.len() as u32));
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                    ShaderRegister: u32::from(cbv.reg),
                                    RegisterSpace: larp_shader::emit::PROMO_CBV_SPACE,
                                    // Must stay DATA_VOLATILE (parity with cs_canon.rs): direct promo CBVs
                                    // can bind into shadow.buffer refreshed in place across unchanged VAs.
                                    Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                    }
                    let (registers, declared_desc) = super::cs_canon::declared_static_samplers(t, aniso16);
                    places.extend(super::samplers::places(&host.device, &declared_desc));
                    for (register, s) in registers.into_iter().zip(declared_desc) {
                        samplers.push(D3D12_STATIC_SAMPLER_DESC {
                            Filter: D3D12_FILTER(s.filter as i32),
                            AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                            AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                            AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                            MipLODBias: s.mip_lod_bias,
                            MaxAnisotropy: s.max_anisotropy,
                            ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                            BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                            MinLOD: s.min_lod,
                            MaxLOD: s.max_lod,
                            ShaderRegister: register,
                            RegisterSpace: SAMPLER_SPACE,
                            ShaderVisibility: visibility,
                        });
                    }
                    bound.push(stage);
                }
                let preserve_ps_flat = w42_ps_uldc_preserve();
                let dwords = root_signature_dwords(&params);
                let Some(retry) = RootBudgetRetry::next(&params, dwords, previous_retry, preserve_ps_flat) else {
                    break;
                };
                previous_retry = Some(retry);
                match retry {
                    RootBudgetRetry::DropPromo => {
                        crate::host::PROMO_CBV_STATS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tracing::info!(?shaders, dwords, "promo-cbv ULDC: root signature > 64 DWORDs; retrying without promo CBVs");
                    }
                    RootBudgetRetry::DropNonPixelFlat => {
                        tracing::info!(?shaders, dwords, "flat-table ULDC: root signature > 64 DWORDs; retrying with pixel flat tables only");
                    }
                    RootBudgetRetry::DropAllFlat => {
                        tracing::info!(?shaders, dwords, "flat-table ULDC: root signature > 64 DWORDs; falling back to t252");
                    }
                }
                for (i, &(shader, visibility, q)) in stages.iter().enumerate() {
                    let t = &resolve_stage(&stages, &specialized_stages, i, fallback)?.host;
                    if retry.retranslate(
                        visibility,
                        !t.flat_tables.is_empty(),
                        !t.promo_cbvs.is_empty(),
                    ) {
                        let translated = if retry == RootBudgetRetry::DropPromo {
                            if preserve_ps_flat {
                                shader
                                    .translated_without_uldc(q, false, true, true)
                                    .or_else(|| shader.translated_without_uldc(q, true, true, true))
                            } else {
                                shader.translated_without_uldc(q, false, true, false)
                            }
                        } else {
                            shader.translated_without_uldc(q, true, true, preserve_ps_flat)
                        };
                        specialized_stages[i] = Some(translated?);
                    }
                }
            }
            // (`LARP_HDR_JOIN=1`.)
            if has_layer_constants && crate::hdr::join_asked() {
                let dwords = root_signature_dwords(&params);
                if dwords > MAX_ROOT_SIGNATURE_DWORDS {
                    if can_fallback && !fallback {
                        return Self::build(shaders, g, quad, dynamic, true, try_gfx_canon);
                    }
                    tracing::warn!(?shaders, dwords, "HDR root signature exceeds the DWORD limit");
                    return None;
                }
            }
            let has_pixel = stages.iter().any(|&(_, vis, _)| vis == D3D12_SHADER_VISIBILITY_PIXEL);
            let has_inputs = compute.is_none() && mesh.is_none() && g.is_some_and(|g| !g.inputs.is_empty());
            let flags = root_flags(compute.is_some(), mesh.is_some(), has_pixel, has_inputs, host.mesh_shaders());
            match root_signature(&host.device, &params, &samplers, flags) {
                Ok(root) => root,
                Err(e) if can_fallback => {
                    tracing::warn!(error = %e, ?shaders, "host root signature: refused with a shader replacement, retrying with the translation");
                    return Self::build(shaders, g, quad, dynamic, true, try_gfx_canon);
                }
                Err(e) => {
                    tracing::warn!(error = %e, ?shaders, "host root signature: refused");
                    return None;
                }
            }
        };
        // Only names the cached blobs from here on.
        let root_blob: std::borrow::Cow<'_, [u8]> = if places.is_empty() {
            std::borrow::Cow::Borrowed(&root_blob)
        } else {
            let mut blob = Vec::with_capacity(root_blob.len() + places.len());
            blob.extend_from_slice(&root_blob);
            blob.extend(places);
            std::borrow::Cow::Owned(blob)
        };
        // Lease all present stages through descriptor hashing and the final
        // driver call. Only an absent optional stage gets a null descriptor.
        let mut bytecode = Vec::with_capacity(stages.len());
        for i in 0..stages.len() {
            let stage = resolve_stage(&stages, &specialized_stages, i, fallback)?;
            let Some(bytes) = stage.dxil_bytes(stages[i].0).filter(|bytes| !bytes.is_empty()) else {
                tracing::warn!(?shaders, stage = stages[i].0.stage, "host pipeline: translated DXIL unavailable");
                if can_fallback {
                    return Self::build(shaders, g, quad, dynamic, true, try_gfx_canon);
                }
                return None;
            };
            bytecode.push(bytes);
        }
        let code = |i: usize| {
            bytecode.get(i).map_or(D3D12_SHADER_BYTECODE::default(), |bytes| {
                D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bytes.as_ptr().cast(),
                    BytecodeLength: bytes.len(),
                }
            })
        };
        if compute.is_some() {
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                // SAFETY: a borrowed pointer the description never releases.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                CS: code(0),
                ..Default::default()
            };
            let hdr_layer = has_layer_constants && (crate::hdr::join_asked() || crate::tonemap::wanted());
            let name = super::blobs::name_with_hdr_mode("compute", &root_blob, &[code_bytes(&code(0))], "", hdr_layer, hdr_mode);
            // Before the host compiles it: a crash in the driver's compiler
            // leaves this line without the "made" line after it.
            tracing::trace!(?shaders, "host pipeline: creating");
            // (`LARP_RESIDENT_PSO`: compute pipelines of the same name share one driver pipeline as graphics ones
            // do, `shadow_pipeline`. Off, `shadow_pipeline` only calls this.)
            let made = shadow_pipeline(&name, false, || {
                super::blobs::pipeline(
                    &name,
                    "compute",
                    // SAFETY: the description points at live data; the cached
                    // blob outlives the call.
                    |cached| unsafe {
                        host.device.CreateComputePipelineState(&*with_cached(&desc, cached, |d, c| d.CachedPSO = c))
                    },
                )
            });
            let (pso, shared) = match made {
                Ok(pso) => pso,
                Err(_) if super::blobs::passed_over() => return None,
                Err(e) if can_fallback => {
                    tracing::warn!(error = %e, ?shaders, "host pipeline: refused with a shader replacement, retrying with the translation");
                    host.log_messages();
                    return Self::build(shaders, g, quad, dynamic, true, try_gfx_canon);
                }
                Err(e) => {
                    tracing::warn!(error = %e, ?shaders, "host pipeline: refused");
                    host.log_messages();
                    return None;
                }
            };
            tracing::trace!(?shaders, "host pipeline: made");
            crate::host::name(&pso, || format!("{shaders:?}"));
            let group_base = bound.first().and_then(|stage| {
                let (param, _) = stage.user_data?;
                let base = larp_shader::native::RootType::Other(larp_shader::emit::USER_GROUP_BASE);
                let word = stage.translated().host.user_data.iter().find(|u| u.root == base)?;
                Some((param, word.index))
            });
            let indirect_split = group_base.filter(|_| {
                bound
                    .first()
                    .and_then(|stage| crate::indirect::bounded(stage.shader.hash.as_str()))
                    .is_none()
            });
            let fast_bind_const_only = bound.iter().all(|s| {
                !s.plan.memory
                    && !s.plan.structures
                    && !s.heap_structures
                    && s.layer_constants.is_none()
                    && !s.walks_listed
                    && s.flat_tables.is_empty()
                    && s.promo_cbvs.is_empty()
                    && s.canon_unused_cbvs.is_empty()
                    && s.plan.tables.iter().all(|tp| tp.indexed.is_empty())
            });
            let uber = bound.first().and_then(|stage| super::dual::load_compute(stage, &bytecode[0], &host.device, &root));
            return Some(HostPipeline {
                uber,
                gfx_canon: false,
                t4_shader_facts: Default::default(),
                depth_bias: None,
                _shared_shadow: shared,
                compute: true,
                mesh: false,
                pso,
                root,
                stages: bound,
                name: std::sync::Arc::from(format!("{shaders:?}")),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
                samples: 1,
                sample_mask: u32::MAX,
                group_base,
                indirect_split,
                fast_bind_const_only,
                quad_stage: false,
                exposure_wait: shaders.iter().any(|s| s.hash == "214cae4f6e1ef745"),
                card_name: std::sync::OnceLock::new(),
                order_free: false,
                held_free: std::sync::OnceLock::new(),
            });
        }
        let Some(g) = g else {
            return refuse("graphics state not kept (plain description)", shaders);
        };
        let depth_bounds = if g.depth_bounds {
            if host.depth_bounds() {
                true
            } else {
                static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    tracing::warn!(
                        "depth bounds test: a pipeline enables it and the host GPU does not support it, its draws pass \
                         at every depth"
                    );
                }
                false
            }
        } else {
            false
        };
        // The variant's sample mask: all enabled, the quad mask in its place.
        let sample_mask = if quad { u32::MAX } else { g.sample_mask };
        let (raster, depth_bias) = g.host_raster(dynamic);
        let mut state = g.describe_raster(raster);
        if quad {
            state.push_str(" quad mask");
        }
        let flags = if depth_bias.is_some() {
            state.push_str(" dynamic depth bias");
            D3D12_PIPELINE_STATE_FLAG_DYNAMIC_DEPTH_BIAS
        } else {
            D3D12_PIPELINE_STATE_FLAG_NONE
        };
        let hdr_layer = has_layer_constants && (crate::hdr::join_asked() || crate::tonemap::wanted());
        if mesh.is_some() {
            // "triangles": the stream names its topology (`mesh_pipeline`).
            let name = super::blobs::name_with_hdr_mode(
                "mesh triangles",
                &root_blob,
                &[code_bytes(&code(0)), code_bytes(&code(1))],
                &state,
                hdr_layer,
                hdr_mode,
            );
            // Before the host compiles it: a crash in the driver's compiler
            // leaves this line without the "made" line after it.
            tracing::trace!(?shaders, "host pipeline: creating");
            let made = shadow_pipeline(&name, depth_bias.is_some(), || {
                mesh_pipeline(
                    &host.device,
                    &root,
                    code(0),
                    code(1),
                    g,
                    raster,
                    flags,
                    sample_mask,
                    depth_bounds,
                    &name,
                )
            });
            let (pso, shared) = match made {
                Ok(pso) => pso,
                // Its blob is on disk: not made now (`super::blobs::unless_on_disk`).
                Err(_) if super::blobs::passed_over() => return None,
                Err(_) if gfx_canon => return Self::build(shaders, Some(g), quad, dynamic, fallback, false),
                Err(e) if can_fallback => {
                    let transient = is_transient_pso_error(e.code().0);
                    tracing::warn!(error = %e, transient, ?shaders, "host mesh pipeline: refused with a shader replacement, retrying with the translation");
                    host.log_messages();
                    let retried = Self::build(shaders, Some(g), quad, dynamic, true, try_gfx_canon);
                    if retried.is_some()
                        && !transient
                        && let Some(key) = mesh_key.or_else(|| mesh_fallback_key(mesh, pixel, quad, dynamic))
                        && record_mesh_replacement_refused(key)
                    {
                        tracing::info!(
                            ?shaders,
                            "host mesh pipeline: cached refused replacement pair for direct translation fallback"
                        );
                    }
                    return retried;
                }
                Err(e) => {
                    tracing::warn!(error = %e, ?shaders, "host mesh pipeline: refused");
                    host.log_messages();
                    return None;
                }
            };
            tracing::trace!(?shaders, "host mesh pipeline: made");
            crate::host::name(&pso, || format!("{shaders:?}"));
            let fast_bind_const_only = bound.iter().all(|s| {
                !s.plan.memory
                    && !s.plan.structures
                    && !s.heap_structures
                    && s.layer_constants.is_none()
                    && !s.walks_listed
                    && s.flat_tables.is_empty()
                    && s.promo_cbvs.is_empty()
                    && s.canon_unused_cbvs.is_empty()
                    && s.plan.tables.iter().all(|tp| tp.indexed.is_empty())
            });
            return Some(HostPipeline {
                uber: None,
                gfx_canon,
                t4_shader_facts: Default::default(),
                depth_bias,
                _shared_shadow: shared,
                compute: false,
                mesh: true,
                pso,
                root,
                stages: bound,
                name: std::sync::Arc::from(format!("{shaders:?}")),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                state: String::new(),
                samples: g.samples.Count.max(1),
                sample_mask: g.sample_mask,
                group_base: None,
                indirect_split: None,
                fast_bind_const_only,
                quad_stage: quad_stage.is_some(),
                exposure_wait: false,
                card_name: std::sync::OnceLock::new(),
                order_free: g.order_free(),
                held_free: std::sync::OnceLock::new(),
            });
        }

        // A pipeline the title makes for rectangles gets a geometry stage
        // that completes each one from the three vertices the vertex
        // shader made. Without it (refused here or by the host) the draws
        // fall back on what `draw` does for rectangles.
        let mut rect_gs = None;
        if g.topology.0 == RECTANGLES {
            match larp_shader::emit::rect_list_gs(&bytecode[0], bytecode.get(1).map(AsRef::as_ref)) {
                Ok(gs) => rect_gs = Some(gs),
                Err(e) => tracing::warn!(error = %e, ?shaders, "rectangle geometry stage: not made, the draws fall back"),
            }
        }
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: code(0),
            PS: code(1),
            GS: rect_gs.as_ref().map_or(D3D12_SHADER_BYTECODE::default(), |gs| {
                D3D12_SHADER_BYTECODE {
                    pShaderBytecode: gs.as_ptr().cast(),
                    BytecodeLength: gs.len(),
                }
            }),
            BlendState: host_blend(&g.blend, &g.targets),
            SampleMask: sample_mask,
            RasterizerState: raster,
            Flags: flags,
            DepthStencilState: g.depth,
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: g.inputs.as_ptr(),
                NumElements: g.inputs.len() as u32,
            },
            IBStripCutValue: g.strip_cut,
            // The console's rectangle and quad types draw as triangles on
            // the host (see `draw`).
            PrimitiveTopologyType: match g.topology.0 {
                RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                _ => g.topology,
            },
            NumRenderTargets: g.targets.NumRenderTargets,
            RTVFormats: g.targets.RTFormats,
            DSVFormat: g.depth_format,
            SampleDesc: g.samples,
            ..Default::default()
        };
        // A pipeline with the geometry stage has a name of its own on
        // disk; the others keep theirs.
        let name = |gs: Option<&Vec<u8>>| match gs {
            Some(gs) => super::blobs::name_with_hdr_mode(
                "graphics rectangles",
                &root_blob,
                &[code_bytes(&code(0)), code_bytes(&code(1)), &gs[..]],
                &state,
                hdr_layer,
                hdr_mode,
            ),
            None => super::blobs::name_with_hdr_mode(
                "graphics",
                &root_blob,
                &[code_bytes(&code(0)), code_bytes(&code(1))],
                &state,
                hdr_layer,
                hdr_mode,
            ),
        };
        let make = |desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC, name: &str| {
            shadow_pipeline(name, depth_bias.is_some(), || {
                if depth_bounds {
                    return graphics_depth_bounds_pipeline(&host.device, &root, desc, g.depth1(), name);
                }
                super::blobs::pipeline(
                    name,
                    "graphics",
                    // SAFETY: the description points at live data; the cached
                    // blob outlives the call.
                    |cached| unsafe {
                        host.device.CreateGraphicsPipelineState(&*with_cached(desc, cached, |d, c| d.CachedPSO = c))
                    },
                )
            })
        };
        // Before the host compiles it: a crash in the driver's compiler
        // leaves this line without the "made" line after it.
        tracing::trace!(?shaders, "host pipeline: creating");
        let mut made = make(&desc, &name(rect_gs.as_ref()));
        if made.is_err() && super::blobs::passed_over() {
            // Its blob is on disk: not made now (`super::blobs::unless_on_disk`).
            return None;
        }
        if made.is_err() && rect_gs.is_some() {
            // The host refused the geometry stage: once more without it.
            tracing::warn!(?shaders, "host pipeline: refused with the rectangle geometry stage, made again without it");
            host.log_messages();
            desc.GS = D3D12_SHADER_BYTECODE::default();
            rect_gs = None;
            made = make(&desc, &name(None));
        }
        let (pso, shared) = match made {
            Ok(pso) => pso,
            Err(_) if gfx_canon => return Self::build(shaders, Some(g), quad, dynamic, fallback, false),
            Err(e) if can_fallback => {
                tracing::warn!(error = %e, ?shaders, "host pipeline: refused with a shader replacement, retrying with the translation");
                host.log_messages();
                return Self::build(shaders, Some(g), quad, dynamic, true, try_gfx_canon);
            }
            Err(e) => {
                tracing::warn!(error = %e, ?shaders, "host pipeline: refused");
                host.log_messages();
                return None;
            }
        };
        tracing::trace!(?shaders, "host pipeline: made");
        crate::host::name(&pso, || format!("{shaders:?}"));
        tracing::trace!(
            ?shaders,
            depth = ?g.depth,
            depth_bounds,
            dsv = g.depth_format.0,
            targets = ?&g.targets.RTFormats[..g.targets.NumRenderTargets.min(8) as usize],
            blend = ?g.blend.RenderTarget[0],
            cull = g.rasterizer.CullMode.0,
            "host pipeline: graphics state"
        );
        let fast_bind_const_only = bound.iter().all(|s| {
            !s.plan.memory
                && !s.plan.structures
                && !s.heap_structures
                && s.layer_constants.is_none()
                && !s.walks_listed
                && s.flat_tables.is_empty()
                && s.promo_cbvs.is_empty()
                && s.canon_unused_cbvs.is_empty()
                && s.plan.tables.iter().all(|tp| tp.indexed.is_empty())
        });
        let uber = bound.iter().enumerate().rev().find_map(|(i, stage)| {
            super::dual::load(stage, &bytecode[i]).and_then(|candidate| {
                // SAFETY: every pointer in the D3D12 description borrows
                // state that outlives both PSO creations.
                let mut twin_desc = unsafe { std::ptr::read(&desc) };
                if i == 0 {
                    twin_desc.VS = candidate.bytecode();
                } else {
                    twin_desc.PS = candidate.bytecode();
                }
                let key = candidate.pso_key(&name(rect_gs.as_ref()));
                let (pso, _) = make(&twin_desc, &key).ok()?;
                Some(candidate.finish(pso))
            })
        });
        Some(HostPipeline {
            uber,
            gfx_canon,
            t4_shader_facts: Default::default(),
            depth_bias,
            _shared_shadow: shared,
            compute: false,
            mesh: false,
            pso,
            root,
            stages: bound,
            name: std::sync::Arc::from(format!("{shaders:?}")),
            slots: g.slots(),
            inputs: g.elements(),
            rects: rect_gs.is_some(),
            samples: g.samples.Count.max(1),
            sample_mask: g.sample_mask,
            group_base: None,
            indirect_split: None,
            fast_bind_const_only,
            quad_stage: quad_stage.is_some(),
            exposure_wait: false,
            card_name: std::sync::OnceLock::new(),
            order_free: g.order_free(),
            held_free: std::sync::OnceLock::new(),
            state: {
                let (d, r, b) = (&g.depth, &g.rasterizer, &g.blend.RenderTarget[0]);
                let face = |f: &D3D12_DEPTH_STENCILOP_DESC| {
                    format!(
                        "fail {} depth-fail {} pass {} func {}",
                        f.StencilFailOp.0, f.StencilDepthFailOp.0, f.StencilPassOp.0, f.StencilFunc.0
                    )
                };
                let bounds = if depth_bounds { " bounds true" } else { "" };
                format!(
                    "depth {} write {} func {}{bounds}; stencil {} read {:#x} write {:#x} front [{}] back [{}]; cull {} front-ccw {}; blend {} src {} dst {} op {} mask {:#x}",
                    d.DepthEnable.as_bool(),
                    d.DepthWriteMask.0,
                    d.DepthFunc.0,
                    d.StencilEnable.as_bool(),
                    d.StencilReadMask,
                    d.StencilWriteMask,
                    face(&d.FrontFace),
                    face(&d.BackFace),
                    r.CullMode.0,
                    r.FrontCounterClockwise.as_bool(),
                    b.BlendEnable.as_bool(),
                    b.SrcBlend.0,
                    b.DestBlend.0,
                    b.BlendOp.0,
                    b.RenderTargetWriteMask
                )
            },
        })
    }
}

/// The host's cached pipeline in `cached` (none: an empty one), as a
/// description or a stream gives it at creation (`pipeline::blobs`).
fn cached_pso(cached: Option<&[u8]>) -> D3D12_CACHED_PIPELINE_STATE {
    cached.map_or(D3D12_CACHED_PIPELINE_STATE::default(), |bytes| D3D12_CACHED_PIPELINE_STATE {
        pCachedBlob: bytes.as_ptr().cast(),
        CachedBlobSizeInBytes: bytes.len(),
    })
}

/// A copy of `desc` with `cached` set in it by `set` (`pipeline::blobs`).
/// Bit for bit, and never dropped: the description's root signature is a
/// borrowed pointer that neither copy releases.
fn with_cached<D>(
    desc: &D,
    cached: Option<&[u8]>,
    set: impl FnOnce(&mut D, D3D12_CACHED_PIPELINE_STATE),
) -> std::mem::ManuallyDrop<D> {
    // SAFETY: a plain description; the copy is never dropped (above).
    let mut copy = std::mem::ManuallyDrop::new(unsafe { std::ptr::read(desc) });
    set(&mut copy, cached_pso(cached));
    copy
}

/// A stream subobject: its type, then its description, pointer-aligned.
#[repr(C, align(8))]
struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

fn stream_pipeline<S>(
    device: &ID3D12Device,
    stream: &mut S,
    name: &str,
    kind: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    /// The stream with a cached pipeline after its subobjects
    /// (`pipeline::blobs`).
    #[repr(C)]
    struct Cached<S> {
        stream: std::mem::ManuallyDrop<S>,
        cached: Sub<D3D12_CACHED_PIPELINE_STATE>,
    }
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<S>(),
        pPipelineStateSubobjectStream: std::ptr::from_mut(stream).cast(),
    };
    let device = device.cast::<ID3D12Device2>()?;
    super::blobs::pipeline(
        name,
        kind,
        |cached| match cached {
            // SAFETY: the stream holds whole subobjects pointing at live data.
            None => unsafe { device.CreatePipelineState(&desc) },
            Some(_) => {
                let mut with = Cached {
                    // SAFETY: subobjects of plain data and borrowed
                    // pointers, copied bit for bit and never dropped.
                    stream: std::mem::ManuallyDrop::new(unsafe { std::ptr::read(&*stream) }),
                    cached: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_CACHED_PSO, cached_pso(cached)),
                };
                let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
                    SizeInBytes: size_of::<Cached<S>>(),
                    pPipelineStateSubobjectStream: std::ptr::from_mut(&mut with).cast(),
                };
                // SAFETY: as above; the cached blob outlives the call.
                unsafe { device.CreatePipelineState(&desc) }
            }
        },
    )
}

/// A graphics pipeline enabling the depth bounds test: `D3D12_GRAPHICS_PIPELINE_STATE_DESC`
/// has no field for `DepthBoundsTestEnable`, so it is created and loaded as a
/// pipeline-state stream with `DEPTH_STENCIL1`.
fn graphics_depth_bounds_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC1,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream {
        flags: Sub<D3D12_PIPELINE_STATE_FLAGS>,
        root: Sub<*mut std::ffi::c_void>,
        vs: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D3D12_DEPTH_STENCIL_DESC1>,
        input: Sub<D3D12_INPUT_LAYOUT_DESC>,
        strip_cut: Sub<D3D12_INDEX_BUFFER_STRIP_CUT_VALUE>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
    }
    #[repr(C)]
    struct StreamGs {
        base: Stream,
        gs: Sub<D3D12_SHADER_BYTECODE>,
    }
    let targets = D3D12_RT_FORMAT_ARRAY {
        RTFormats: d.RTVFormats,
        NumRenderTargets: d.NumRenderTargets,
    };
    let base = Stream {
        flags: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS, d.Flags),
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        vs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, d.VS),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, d.PS),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, d.BlendState),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, d.SampleMask),
        raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, d.RasterizerState),
        depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, depth),
        input: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT, d.InputLayout),
        strip_cut: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE, d.IBStripCutValue),
        topology: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, d.PrimitiveTopologyType),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, d.DSVFormat),
        samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, d.SampleDesc),
    };
    if d.GS.pShaderBytecode.is_null() {
        let mut stream = base;
        stream_pipeline(device, &mut stream, name, "graphics")
    } else {
        let mut stream = StreamGs {
            base,
            gs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS, d.GS),
        };
        stream_pipeline(device, &mut stream, name, "graphics")
    }
}

/// A mesh pipeline from the title's graphics state: the pipeline-state
/// stream form (no input layout).
///
/// The stream names a triangle topology, which D3D12 does not need for a
/// mesh shader but the debug layer wants to agree with the shader (1323).
/// The translation makes triangle mesh shaders only (`mesh_prologue`
/// refuses others).
#[allow(clippy::too_many_arguments)]
fn mesh_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    ms: D3D12_SHADER_BYTECODE,
    ps: D3D12_SHADER_BYTECODE,
    g: &GraphicsState,
    raster: D3D12_RASTERIZER_DESC,
    flags: D3D12_PIPELINE_STATE_FLAGS,
    sample_mask: u32,
    depth_bounds: bool,
    name: &str,
) -> windows::core::Result<ID3D12PipelineState> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream<D> {
        flags: Sub<D3D12_PIPELINE_STATE_FLAGS>,
        root: Sub<*mut std::ffi::c_void>,
        ms: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
    }
    let build = |depth: Sub<_>| {
        let mut stream = Stream {
            flags: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS, flags),
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster),
            depth,
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name, "mesh")
    };
    if depth_bounds {
        let mut stream = Stream {
            flags: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_FLAGS, flags),
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, raster),
            depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, g.depth1()),
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name, "mesh")
    } else {
        build(Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, g.depth))
    }
}

/// The bytes of shader code (none for an absent stage).
fn code_bytes<'a>(code: &'a D3D12_SHADER_BYTECODE) -> &'a [u8] {
    if code.pShaderBytecode.is_null() {
        return &[];
    }
    // SAFETY: a translation's own bytes, alive while its shader is.
    unsafe { std::slice::from_raw_parts(code.pShaderBytecode.cast::<u8>(), code.BytecodeLength) }
}

/// Root signature flags tailored to the active stages of the pipeline.
/// Denying unused stages lets the driver omit per-stage root-argument
/// state updates and avoid IA setup on mesh or input-less vertex draws.
fn root_flags(
    compute: bool,
    mesh: bool,
    has_pixel: bool,
    has_inputs: bool,
    mesh_shaders: bool,
) -> D3D12_ROOT_SIGNATURE_FLAGS {
    let mut flags = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
    if compute {
        return flags;
    }
    flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS
        | D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS
        | D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS;
    if mesh {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS
            | D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS;
    } else {
        if has_inputs {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
        }
        if mesh_shaders {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS
                | D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS;
        }
    }
    if !has_pixel {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS;
    }
    flags
}

#[derive(Hash, PartialEq, Eq)]
enum RootParamKey {
    Constants { reg: u32, space: u32, count: u32, vis: i32 },
    Descriptor { kind: i32, reg: u32, space: u32, flags: i32, vis: i32 },
    Table1 { range_type: i32, reg: u32, space: u32, flags: i32, vis: i32 },
}

#[derive(Hash, PartialEq, Eq)]
struct StaticSamplerKey {
    filter: i32,
    address: [i32; 3],
    mip_lod_bias: u32,
    max_anisotropy: u32,
    comparison: i32,
    border: i32,
    min_lod: u32,
    max_lod: u32,
    reg: u32,
    space: u32,
    vis: i32,
}

#[derive(Hash, PartialEq, Eq)]
struct RootKey {
    device: usize,
    flags: i32,
    params: Vec<RootParamKey>,
    samplers: Vec<StaticSamplerKey>,
}

struct CachedRoot(ID3D12RootSignature, Arc<[u8]>);
// SAFETY: D3D12 root signatures are immutable, free-threaded COM objects.
unsafe impl Send for CachedRoot {}
// SAFETY: as above.
unsafe impl Sync for CachedRoot {}

static ROOT_CACHE: RwLock<Option<HashMap<RootKey, CachedRoot>>> = RwLock::new(None);

fn root_key(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
) -> RootKey {
    let params = params
        .iter()
        .map(|p| {
            // SAFETY: union arm matches `p.ParameterType`; single-range tables
            // point to live `D3D12_DESCRIPTOR_RANGE1` owned by our caller.
            unsafe {
                match p.ParameterType {
                    D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => {
                        let c = p.Anonymous.Constants;
                        RootParamKey::Constants {
                            reg: c.ShaderRegister,
                            space: c.RegisterSpace,
                            count: c.Num32BitValues,
                            vis: p.ShaderVisibility.0,
                        }
                    }
                    D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => {
                        let t = p.Anonymous.DescriptorTable;
                        let r = *t.pDescriptorRanges;
                        RootParamKey::Table1 {
                            range_type: r.RangeType.0,
                            reg: r.BaseShaderRegister,
                            space: r.RegisterSpace,
                            flags: r.Flags.0,
                            vis: p.ShaderVisibility.0,
                        }
                    }
                    kind => {
                        let d = p.Anonymous.Descriptor;
                        RootParamKey::Descriptor {
                            kind: kind.0,
                            reg: d.ShaderRegister,
                            space: d.RegisterSpace,
                            flags: d.Flags.0,
                            vis: p.ShaderVisibility.0,
                        }
                    }
                }
            }
        })
        .collect();
    let samplers = samplers
        .iter()
        .map(|s| StaticSamplerKey {
            filter: s.Filter.0,
            address: [s.AddressU.0, s.AddressV.0, s.AddressW.0],
            mip_lod_bias: s.MipLODBias.to_bits(),
            max_anisotropy: s.MaxAnisotropy,
            comparison: s.ComparisonFunc.0,
            border: s.BorderColor.0,
            min_lod: s.MinLOD.to_bits(),
            max_lod: s.MaxLOD.to_bits(),
            reg: s.ShaderRegister,
            space: s.RegisterSpace,
            vis: s.ShaderVisibility.0,
        })
        .collect();
    RootKey { device: device.as_raw() as usize, flags: flags.0, params, samplers }
}

fn root_signature(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
) -> windows::core::Result<(ID3D12RootSignature, Arc<[u8]>)> {
    let key = root_key(device, params, samplers, flags);
    if let Some(cached) = ROOT_CACHE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|map| map.get(&key))
    {
        return Ok((cached.0.clone(), cached.1.clone()));
    }
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: windows::Win32::Graphics::Direct3D12::D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: flags,
            },
        },
    };
    // SAFETY: the description points at live arrays; the blob is read in
    // full before it is released.
    let (root, bytes) = unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            if let Some(error) = error {
                let text = std::slice::from_raw_parts(
                    error.GetBufferPointer().cast::<u8>(),
                    error.GetBufferSize(),
                );
                tracing::warn!("host root signature: not serialized: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        // The run's one object for it, made in the same order in every run
        // (`super::roots`: the driver's shader cache has a pipeline by them).
        (super::roots::get(device, bytes)?, Arc::<[u8]>::from(bytes))
    };
    let mut cache = ROOT_CACHE.write().unwrap_or_else(|e| e.into_inner());
    let entry = cache
        .get_or_insert_with(HashMap::new)
        .entry(key)
        .or_insert_with(|| CachedRoot(root, bytes));
    Ok((entry.0.clone(), entry.1.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_budget_preserves_pixel_flat_tables_when_pre_raster_fallback_fits() {
        fn flat_table(visibility: D3D12_SHADER_VISIBILITY) -> D3D12_ROOT_PARAMETER1 {
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        RegisterSpace: larp_shader::emit::FLAT_TABLE_SPACE,
                        ..Default::default()
                    },
                },
                ShaderVisibility: visibility,
            }
        }
        for pre_raster in [D3D12_SHADER_VISIBILITY_VERTEX, D3D12_SHADER_VISIBILITY_MESH] {
            let mut params = [
                D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            Num32BitValues: 61,
                            ..Default::default()
                        },
                    },
                    ..Default::default()
                },
                flat_table(pre_raster),
                flat_table(D3D12_SHADER_VISIBILITY_PIXEL),
            ];
            let dwords = root_signature_dwords(&params);
            assert_eq!(dwords, 65);
            let mut promoted = flat_table(D3D12_SHADER_VISIBILITY_PIXEL);
            promoted.Anonymous.Descriptor = D3D12_ROOT_DESCRIPTOR1 {
                RegisterSpace: larp_shader::emit::PROMO_CBV_SPACE,
                ..Default::default()
            };
            let mut with_promo = params.to_vec();
            with_promo.push(promoted);
            let preserve_on = crate::perf_flags::with_forced("LARP_W42_PS_ULDC_PRESERVE", true, w42_ps_uldc_preserve);
            assert!(preserve_on);
            assert_eq!(
                RootBudgetRetry::next(&with_promo, root_signature_dwords(&with_promo), None, preserve_on),
                Some(RootBudgetRetry::DropPromo)
            );
            let retry = RootBudgetRetry::next(&params, dwords, Some(RootBudgetRetry::DropPromo), preserve_on).unwrap();
            assert_eq!(retry, RootBudgetRetry::DropNonPixelFlat);
            // A cached or otherwise unchanged pre-raster variant must advance to the final retry.
            assert_eq!(
                RootBudgetRetry::next(&params, dwords, Some(retry), preserve_on),
                Some(RootBudgetRetry::DropAllFlat)
            );
            assert_eq!(RootBudgetRetry::next(&params, dwords, Some(RootBudgetRetry::DropAllFlat), preserve_on), None);
            let fallback_stages: Vec<_> = params[1..]
                .iter()
                .filter(|p| retry.retranslate(p.ShaderVisibility, true, false))
                .map(|p| p.ShaderVisibility)
                .collect();
            assert_eq!(fallback_stages, [pre_raster]);

            // Moving the pre-raster accesses back to t252 can introduce a table.
            let range = D3D12_DESCRIPTOR_RANGE1 {
                RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                BaseShaderRegister: u32::from(larp_shader::emit::SLOT_TABLES),
                RegisterSpace: ROOT_CBV_SPACE,
                NumDescriptors: 1,
                ..Default::default()
            };
            params[1] = D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                        NumDescriptorRanges: 1,
                        pDescriptorRanges: &range,
                    },
                },
                ShaderVisibility: pre_raster,
            };
            let dwords = root_signature_dwords(&params);
            assert_eq!(dwords, 64);
            assert_eq!(RootBudgetRetry::next(&params, dwords, Some(retry), preserve_on), None);
            let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
                Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
                Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                    Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                        NumParameters: params.len() as u32,
                        pParameters: params.as_ptr(),
                        Flags: root_flags(false, pre_raster == D3D12_SHADER_VISIBILITY_MESH, true, false, true),
                        ..Default::default()
                    },
                },
            };
            let mut blob: Option<ID3DBlob> = None;
            // SAFETY: The root parameters and descriptor range live through serialization.
            unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, None) }
                .expect("the PIXEL flat table fits with the pre-raster t252 binding");
            params[0].Anonymous.Constants = D3D12_ROOT_CONSTANTS {
                Num32BitValues: 62,
                ..Default::default()
            };
            let dwords = root_signature_dwords(&params);
            assert_eq!(dwords, 65);
            let retry = RootBudgetRetry::next(&params, dwords, Some(retry), preserve_on).unwrap();
            assert_eq!(retry, RootBudgetRetry::DropAllFlat);
            assert!(retry.retranslate(D3D12_SHADER_VISIBILITY_PIXEL, true, false));
        }
    }

    #[test]
    fn root_budget_default_off_falls_back_to_all_flat_directly() {
        fn flat_table(visibility: D3D12_SHADER_VISIBILITY) -> D3D12_ROOT_PARAMETER1 {
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        RegisterSpace: larp_shader::emit::FLAT_TABLE_SPACE,
                        ..Default::default()
                    },
                },
                ShaderVisibility: visibility,
            }
        }
        let preserve_off = crate::perf_flags::with_forced("LARP_W42_PS_ULDC_PRESERVE", false, w42_ps_uldc_preserve);
        assert!(!preserve_off);
        for pre_raster in [D3D12_SHADER_VISIBILITY_VERTEX, D3D12_SHADER_VISIBILITY_MESH] {
            let params = [
                D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            Num32BitValues: 61,
                            ..Default::default()
                        },
                    },
                    ..Default::default()
                },
                flat_table(pre_raster),
                flat_table(D3D12_SHADER_VISIBILITY_PIXEL),
            ];
            let dwords = root_signature_dwords(&params);
            assert_eq!(dwords, 65);
            let mut promoted = flat_table(D3D12_SHADER_VISIBILITY_PIXEL);
            promoted.Anonymous.Descriptor = D3D12_ROOT_DESCRIPTOR1 {
                RegisterSpace: larp_shader::emit::PROMO_CBV_SPACE,
                ..Default::default()
            };
            let mut with_promo = params.to_vec();
            with_promo.push(promoted);
            assert_eq!(
                RootBudgetRetry::next(&with_promo, root_signature_dwords(&with_promo), None, preserve_off),
                Some(RootBudgetRetry::DropPromo)
            );
            assert_eq!(
                RootBudgetRetry::next(&params, dwords, None, preserve_off),
                Some(RootBudgetRetry::DropAllFlat)
            );
            assert_eq!(
                RootBudgetRetry::next(&params, dwords, Some(RootBudgetRetry::DropPromo), preserve_off),
                Some(RootBudgetRetry::DropAllFlat)
            );
            assert_eq!(
                RootBudgetRetry::next(&params, dwords, Some(RootBudgetRetry::DropAllFlat), preserve_off),
                None
            );
        }
        // Cache keys for OFF vs ON specialization modes must remain disjoint.
        let k_off = super::super::Shader::translated_without_uldc_cache_key("abc", false, false, true, false);
        let k_on = super::super::Shader::translated_without_uldc_cache_key("abc", false, false, true, true);
        assert_ne!(k_off, k_on);
    }

    #[test]
    fn root_flags_deny_unused_stages() {
        let cs = root_flags(true, false, false, false, true);
        assert_eq!(
            cs,
            D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED
        );

        let ms_ps = root_flags(false, true, true, false, true);
        assert_eq!(ms_ps & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, D3D12_ROOT_SIGNATURE_FLAG_NONE);
        assert_ne!(ms_ps & D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS, D3D12_ROOT_SIGNATURE_FLAG_NONE);
        assert_ne!(ms_ps & D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS, D3D12_ROOT_SIGNATURE_FLAG_NONE);
        assert_eq!(ms_ps & D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS, D3D12_ROOT_SIGNATURE_FLAG_NONE);
        assert_eq!(ms_ps & D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS, D3D12_ROOT_SIGNATURE_FLAG_NONE);

        let vs_only = root_flags(false, false, false, false, true);
        assert_eq!(vs_only & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, D3D12_ROOT_SIGNATURE_FLAG_NONE);
        assert_ne!(vs_only & D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS, D3D12_ROOT_SIGNATURE_FLAG_NONE);
        assert_ne!(vs_only & D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS, D3D12_ROOT_SIGNATURE_FLAG_NONE);

        let vs_ia = root_flags(false, false, true, true, true);
        assert_ne!(vs_ia & D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT, D3D12_ROOT_SIGNATURE_FLAG_NONE);
        assert_eq!(vs_ia & D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS, D3D12_ROOT_SIGNATURE_FLAG_NONE);
        assert_ne!(vs_ia & D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS, D3D12_ROOT_SIGNATURE_FLAG_NONE);
    }

    #[test]
    fn serialize_mesh_and_shared_sys_srv_root_signature() {
        let range = D3D12_DESCRIPTOR_RANGE1 {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            BaseShaderRegister: u32::from(larp_shader::emit::SLOT_TABLES),
            RegisterSpace: ROOT_CBV_SPACE,
            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
            OffsetInDescriptorsFromTableStart: 0,
        };
        let params = [
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: USER_DATA_SPACE,
                        Num32BitValues: 8,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_MESH,
            },
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                        NumDescriptorRanges: 1,
                        pDescriptorRanges: &range,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_MESH,
            },
            D3D12_ROOT_PARAMETER1 {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER1_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                        ShaderRegister: u32::from(larp_shader::emit::SLOT_SHIFTS),
                        RegisterSpace: ROOT_CBV_SPACE,
                        Flags: D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let flags = root_flags(false, true, true, false, true);
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: params.len() as u32,
                    pParameters: params.as_ptr(),
                    NumStaticSamplers: 0,
                    pStaticSamplers: std::ptr::null(),
                    Flags: flags,
                },
            },
        };
        let mut blob: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        // SAFETY: live stack description with valid pointers.
        let res = unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) };
        assert!(res.is_ok(), "root signature serialization failed: {res:?}");
        assert!(blob.is_some());
    }
}

#[cfg(test)]
mod mesh_fallback_cache_tests {
    use super::*;

    #[test]
    fn negative_mesh_fallback_cache_records_and_isolates_pairs() {
        let k1: MeshFallbackKey = ("deadbeef00000001".to_owned(), Some("cafebabe00000002".to_owned()), false, false);
        let k2: MeshFallbackKey = ("deadbeef00000001".to_owned(), Some("cafebabe00000002".to_owned()), true, false);
        let k3: MeshFallbackKey = ("deadbeef00000001".to_owned(), None, false, false);
        let k4: MeshFallbackKey = ("deadbeef00000001".to_owned(), Some("cafebabe00000002".to_owned()), false, true);

        assert!(!is_mesh_replacement_refused(&k1));
        assert!(!is_mesh_replacement_refused(&k2));
        assert!(!is_mesh_replacement_refused(&k3));
        assert!(!is_mesh_replacement_refused(&k4));

        assert!(record_mesh_replacement_refused(k1.clone()));
        assert!(!record_mesh_replacement_refused(k1.clone()));
        assert!(is_mesh_replacement_refused(&k1));
        assert!(!is_mesh_replacement_refused(&k2));
        assert!(!is_mesh_replacement_refused(&k3));
        assert!(!is_mesh_replacement_refused(&k4));

        assert!(record_mesh_replacement_refused(k3.clone()));
        assert!(is_mesh_replacement_refused(&k3));

        assert!(is_transient_pso_error(0x8007_000Eu32 as i32));
        assert!(is_transient_pso_error(0x887A_0005u32 as i32));
        assert!(!is_transient_pso_error(0x8007_0057u32 as i32));
    }
}

#[cfg(test)]
impl HostPipeline {
    pub(crate) fn test_indirect_split_compute(
        shader: Arc<Shader>,
        plan: Plan,
        group_base: (u32, u32),
    ) -> Self {
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D::ID3DBlob;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::s;

        let device = &crate::host::host().expect("D3D12 host device").device;
        let hlsl = "cbuffer B : register(b0) { uint4 g; }; StructuredBuffer<uint> t : register(t0); [numthreads(1,1,1)] void main() {}";
        let mut code: Option<ID3DBlob> = None;
        let mut errors: Option<ID3DBlob> = None;
        // SAFETY: static strings live through the call; out blobs owned.
        unsafe {
            D3DCompile(
                hlsl.as_ptr().cast(),
                hlsl.len(),
                s!("test_split_cs"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                Some(&mut errors),
            )
            .expect("compile test compute shader");
        }
        let code = code.expect("compiled shader blob");
        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                        Num32BitValues: 4,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR {
                        ShaderRegister: 0,
                        RegisterSpace: 0,
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            ..Default::default()
        };
        let mut blob: Option<ID3DBlob> = None;
        // SAFETY: valid root signature descriptor and compiled bytecode.
        let (root, pso) = unsafe {
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None)
                .expect("serialize root sig");
            let blob = blob.expect("serialized root sig");
            let root_bytes = std::slice::from_raw_parts(
                blob.GetBufferPointer().cast::<u8>(),
                blob.GetBufferSize(),
            );
            let root: ID3D12RootSignature = device
                .CreateRootSignature(0, root_bytes)
                .expect("create root sig");
            let cs_bytes = std::slice::from_raw_parts(
                code.GetBufferPointer().cast::<u8>(),
                code.GetBufferSize(),
            );
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: cs_bytes.as_ptr().cast(),
                        BytecodeLength: cs_bytes.len(),
                    },
                    ..Default::default()
                })
                .expect("create compute PSO");
            (root, pso)
        };
        let stage = Stage {
            shader: shader.clone(),
            user_data: Some((group_base.0, 4)),
            const_user_data: Vec::new(),
            root_cbvs: Vec::new(),
            flat_tables: Vec::new(),
            promo_cbvs: Vec::new(),
            promo_window: false,
            canon_unused_cbvs: Vec::new(),
            root_srvs: vec![(larp_shader::emit::SLOT_TABLES, 1)],
            root_uavs: Vec::new(),
            walks_listed: false,
            heap_structures: false,
            quad: false,
            layer_constants: None,
            fallback: false,
            specialized: None,
            plan,
            steps: std::sync::OnceLock::new(),
        };
        HostPipeline {
            uber: None,
            gfx_canon: false,
            t4_shader_facts: Default::default(),
            depth_bias: None,
            _shared_shadow: None,
            compute: true,
            mesh: false,
            pso,
            root,
            stages: vec![stage],
            name: std::sync::Arc::from(format!("test-{}", shader.hash)),
            slots: 0,
            inputs: Vec::new(),
            rects: false,
            state: String::new(),
            samples: 1,
            sample_mask: u32::MAX,
            group_base: Some(group_base),
            indirect_split: Some(group_base),
            fast_bind_const_only: true,
            quad_stage: false,
            exposure_wait: false,
            card_name: std::sync::OnceLock::new(),
            order_free: false,
            held_free: std::sync::OnceLock::new(),
        }
    }
}
