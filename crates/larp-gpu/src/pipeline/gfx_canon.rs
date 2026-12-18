use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use larp_shader::emit::{
    FLAT_TABLE_SPACE, HostShader, PROMO_CBV_SPACE, PromoCbv, ROOT_CBV_SPACE, SLOT_SHIFTS,
    SLOT_STRIDES, SLOT_TABLES, USER_DATA_SPACE,
};
use windows::Win32::Graphics::Direct3D12::*;

use super::host::{
    MAX_ROOT_SIGNATURE_DWORDS, RootDataStatic, descriptor_range_flags, root_descriptor_flags,
    root_signature_dwords,
};

pub(crate) const GFX_UNIFIED_ROOT_ENV: &str = "LARP_GFX_UNIFIED_ROOT";

// Canonical graphics roots of 4 / 8 / 8 user-data dwords (mesh /
// vertex / pixel) and 4 for the S23 pixel stage, since the translator
// can pack user data densely.
// Behind LARP_GFX_SMALL_ROOT=1 (off by default), and only while dense user
// data is on: a smaller root is less root data per draw for the card.
pub(crate) const GFX_SMALL_ROOT_ENV: &str = "LARP_GFX_SMALL_ROOT";
pub(crate) const MS_USER_DATA_SMALL: u32 = 4;
pub(crate) const VS_USER_DATA_SMALL: u32 = 8;
pub(crate) const PS_USER_DATA_SMALL: u32 = 8;
pub(crate) const PS_S23_USER_DATA_SMALL: u32 = 4;

pub(crate) fn small_root() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var(GFX_SMALL_ROOT_ENV).is_ok_and(|v| v.trim() == "1")
            && larp_shader::emit::dense_user_data();
        if on {
            tracing::info!("perf: smaller canonical graphics roots (LARP_GFX_SMALL_ROOT): user data 4 / 8 / 8 dwords");
        }
        on
    })
}

pub(crate) const MS_USER_DATA_MAX: u32 = 20;
pub(crate) const VS_USER_DATA_MAX: u32 = 24;
pub(crate) const PS_USER_DATA_MAX: u32 = 28;

pub(crate) const PARAM_UP_USER_DATA: u32 = 0;
pub(crate) const PARAM_PS_USER_DATA: u32 = 1;
pub(crate) const PARAM_UP_TABLES: u32 = 2;
pub(crate) const PARAM_PS_TABLES: u32 = 3;
pub(crate) const PARAM_SHIFTS: u32 = 4;
pub(crate) const PARAM_STRIDES: u32 = 5;
pub(crate) const PARAM_UP_VIEWS: u32 = 6;

pub(crate) const MS_TITLE_VIEWS: [u8; 2] = [2, 3];
pub(crate) const VS_TITLE_VIEWS: [u8; 3] = [0, 2, 3];

const ROOT_VIEW_DWORDS: u32 = 2;
const TABLE_DWORDS: u32 = 1;

pub(crate) const MS_DWORDS: u32 = MS_USER_DATA_MAX
    + PS_USER_DATA_MAX
    + 2 * TABLE_DWORDS
    + 2 * ROOT_VIEW_DWORDS
    + MS_TITLE_VIEWS.len() as u32 * ROOT_VIEW_DWORDS;
pub(crate) const VS_DWORDS: u32 = VS_USER_DATA_MAX
    + PS_USER_DATA_MAX
    + 2 * TABLE_DWORDS
    + 2 * ROOT_VIEW_DWORDS
    + VS_TITLE_VIEWS.len() as u32 * ROOT_VIEW_DWORDS;
pub(crate) const MS_PARAMS: u32 = PARAM_UP_VIEWS + MS_TITLE_VIEWS.len() as u32;
pub(crate) const VS_PARAMS: u32 = PARAM_UP_VIEWS + VS_TITLE_VIEWS.len() as u32;

const _: () = assert!(MS_DWORDS == 58 && MS_DWORDS <= MAX_ROOT_SIGNATURE_DWORDS);
const _: () = assert!(VS_DWORDS == 64 && VS_DWORDS <= MAX_ROOT_SIGNATURE_DWORDS);
const _: () = assert!(MS_PARAMS == 8 && VS_PARAMS == 9);

pub(crate) const PS_S23_USER_DATA_MAX: u32 = 20;
pub(crate) const PS_S23_PROMO_SLOTS: u32 = 2;
pub(crate) const MS_S23_FLAT_SLOTS: u32 = 3;
pub(crate) const VS_S23_FLAT_SLOTS: u32 = 2;

pub(crate) const MS_S23_DWORDS: u32 = MS_USER_DATA_MAX
    + PS_S23_USER_DATA_MAX
    + 2 * TABLE_DWORDS
    + 2 * ROOT_VIEW_DWORDS
    + MS_TITLE_VIEWS.len() as u32 * ROOT_VIEW_DWORDS
    + (MS_S23_FLAT_SLOTS + PS_S23_PROMO_SLOTS) * ROOT_VIEW_DWORDS;
pub(crate) const VS_S23_DWORDS: u32 = VS_USER_DATA_MAX
    + PS_S23_USER_DATA_MAX
    + 2 * TABLE_DWORDS
    + 2 * ROOT_VIEW_DWORDS
    + VS_TITLE_VIEWS.len() as u32 * ROOT_VIEW_DWORDS
    + (VS_S23_FLAT_SLOTS + PS_S23_PROMO_SLOTS) * ROOT_VIEW_DWORDS;
pub(crate) const MS_S23_PARAMS: u32 = MS_PARAMS + MS_S23_FLAT_SLOTS + PS_S23_PROMO_SLOTS;
pub(crate) const VS_S23_PARAMS: u32 = VS_PARAMS + VS_S23_FLAT_SLOTS + PS_S23_PROMO_SLOTS;

const _: () = assert!(MS_S23_DWORDS == 60 && MS_S23_DWORDS <= MAX_ROOT_SIGNATURE_DWORDS);
const _: () = assert!(VS_S23_DWORDS == 64 && VS_S23_DWORDS <= MAX_ROOT_SIGNATURE_DWORDS);
const _: () = assert!(MS_S23_PARAMS == 13 && VS_S23_PARAMS == 13);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum GfxCanonKind {
    Mesh,
    Vertex,
    MeshS23,
    VertexS23,
}

impl GfxCanonKind {
    pub(crate) const fn mesh(self) -> bool {
        match self {
            GfxCanonKind::Mesh | GfxCanonKind::MeshS23 => true,
            GfxCanonKind::Vertex | GfxCanonKind::VertexS23 => false,
        }
    }

    pub(crate) const fn s23(self) -> bool {
        match self {
            GfxCanonKind::MeshS23 | GfxCanonKind::VertexS23 => true,
            GfxCanonKind::Mesh | GfxCanonKind::Vertex => false,
        }
    }

    pub(crate) const fn with_ps_s23(self, ps_s23_active: bool) -> Self {
        match (self.mesh(), ps_s23_active) {
            (true, false) => GfxCanonKind::Mesh,
            (false, false) => GfxCanonKind::Vertex,
            (true, true) => GfxCanonKind::MeshS23,
            (false, true) => GfxCanonKind::VertexS23,
        }
    }

    const fn upstream(self) -> D3D12_SHADER_VISIBILITY {
        if self.mesh() {
            D3D12_SHADER_VISIBILITY_MESH
        } else {
            D3D12_SHADER_VISIBILITY_VERTEX
        }
    }

    pub(crate) fn user_data_max(self) -> u32 {
        match (self.mesh(), small_root()) {
            (true, false) => MS_USER_DATA_MAX,
            (false, false) => VS_USER_DATA_MAX,
            (true, true) => MS_USER_DATA_SMALL,
            (false, true) => VS_USER_DATA_SMALL,
        }
    }

    pub(crate) fn ps_user_data_max(self) -> u32 {
        match (self.s23(), small_root()) {
            (true, false) => PS_S23_USER_DATA_MAX,
            (false, false) => PS_USER_DATA_MAX,
            (true, true) => PS_S23_USER_DATA_SMALL,
            (false, true) => PS_USER_DATA_SMALL,
        }
    }

    pub(crate) const fn title_views(self) -> &'static [u8] {
        if self.mesh() {
            &MS_TITLE_VIEWS
        } else {
            &VS_TITLE_VIEWS
        }
    }

    pub(crate) const fn ps_flat_slots(self) -> u32 {
        match self {
            GfxCanonKind::MeshS23 => MS_S23_FLAT_SLOTS,
            GfxCanonKind::VertexS23 => VS_S23_FLAT_SLOTS,
            GfxCanonKind::Mesh | GfxCanonKind::Vertex => 0,
        }
    }

    pub(crate) const fn ps_promo_slots(self) -> u32 {
        if self.s23() {
            PS_S23_PROMO_SLOTS
        } else {
            0
        }
    }

    pub(crate) const fn ps_flat_base(self) -> u32 {
        PARAM_UP_VIEWS + self.title_views().len() as u32
    }

    pub(crate) const fn ps_promo_base(self) -> u32 {
        self.ps_flat_base() + self.ps_flat_slots()
    }

    pub(crate) const fn ps_cbv_params(self) -> std::ops::Range<u32> {
        self.ps_flat_base()..self.ps_promo_base() + self.ps_promo_slots()
    }

    pub(crate) const fn params(self) -> u32 {
        self.ps_promo_base() + self.ps_promo_slots()
    }

    pub(crate) fn dwords(self) -> u32 {
        let full = match self {
            GfxCanonKind::Mesh => MS_DWORDS,
            GfxCanonKind::Vertex => VS_DWORDS,
            GfxCanonKind::MeshS23 => MS_S23_DWORDS,
            GfxCanonKind::VertexS23 => VS_S23_DWORDS,
        };
        if small_root() {
            let full_ud = if self.mesh() { MS_USER_DATA_MAX } else { VS_USER_DATA_MAX }
                + if self.s23() { PS_S23_USER_DATA_MAX } else { PS_USER_DATA_MAX };
            full - full_ud + self.user_data_max() + self.ps_user_data_max()
        } else {
            full
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum GfxCanonRefusal {
    Stages,
    LocalSamplers,
    RootCbv,
    FlatCbv,
    PromoCbv,
    RootUav,
    UserData,
    RootSrv,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MappedStage {
    pub(crate) user_data: Option<(u32, u32)>,
    pub(crate) root_srvs: Vec<(u8, u32)>,
    pub(crate) flat_tables: Vec<(u8, u32)>,
    pub(crate) promo_cbvs: Vec<(PromoCbv, u32)>,
    pub(crate) unused_cbv_params: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MappedGfxCanon {
    pub(crate) kind: GfxCanonKind,
    pub(crate) stages: Vec<MappedStage>,
}

pub(crate) fn unified_root() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let on = unified_root_from(std::env::var(GFX_UNIFIED_ROOT_ENV).ok().as_deref());
        tracing::info!(on, "perf: canonical graphics root ({GFX_UNIFIED_ROOT_ENV})");
        on
    })
}

fn unified_root_from(raw: Option<&str>) -> bool {
    !raw.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

fn stats() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool_default_off(&ENABLED, "LARP_GFX_ROOT_STATS", "graphics root argument counters")
}

static COUNTERS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub(crate) fn root_set(previous: usize, heaps_reset: bool, canonical: bool) {
    if stats() {
        let reason = if heaps_reset { 0 } else if previous == 0 { 1 } else { 2 };
        COUNTERS[reason].fetch_add(1, Relaxed);
        if canonical {
            COUNTERS[3].fetch_add(1, Relaxed);
        }
    }
}

pub(crate) fn cbv_sent() {
    if stats() {
        COUNTERS[4].fetch_add(1, Relaxed);
    }
}

pub(crate) fn unused_skipped(count: usize) {
    if stats() {
        COUNTERS[5].fetch_add(count as u64, Relaxed);
    }
}

pub(crate) fn report() {
    if stats() {
        let [heaps_reset, first, transitions, canonical, cbv_sends, unused_skips] =
            COUNTERS.each_ref().map(|c| c.swap(0, Relaxed));
        tracing::info!(heaps_reset, first, transitions, canonical, cbv_sends, unused_skips, "graphics root argument edges");
    }
}

fn kind_of(stages: &[(&HostShader, D3D12_SHADER_VISIBILITY, bool)]) -> Option<GfxCanonKind> {
    let kind = match stages.first()?.1 {
        D3D12_SHADER_VISIBILITY_MESH => GfxCanonKind::Mesh,
        D3D12_SHADER_VISIBILITY_VERTEX => GfxCanonKind::Vertex,
        _ => return None,
    };
    match stages {
        [_] => Some(kind),
        [_, (_, D3D12_SHADER_VISIBILITY_PIXEL, _)] => Some(kind),
        _ => None,
    }
}

pub(crate) fn try_map(
    stages: &[(&HostShader, D3D12_SHADER_VISIBILITY, bool)],
    ps_s23_active: bool,
) -> Result<MappedGfxCanon, GfxCanonRefusal> {
    let kind = kind_of(stages)
        .ok_or(GfxCanonRefusal::Stages)?
        .with_ps_s23(ps_s23_active);
    let mut mapped = stages
        .iter()
        .map(|&(t, visibility, replaced)| map_stage(kind, visibility, t, replaced))
        .collect::<Result<Vec<_>, _>>()?;
    let unused = unused_cbv_params(kind, &mapped);
    if let Some(last) = mapped.last_mut() {
        last.unused_cbv_params = unused;
    }
    Ok(MappedGfxCanon {
        kind,
        stages: mapped,
    })
}

fn unused_cbv_params(kind: GfxCanonKind, stages: &[MappedStage]) -> Vec<u32> {
    kind.ps_cbv_params()
        .filter(|&param| {
            !stages.iter().any(|s| {
                s.flat_tables.iter().any(|&(_, p)| p == param)
                    || s.promo_cbvs.iter().any(|&(_, p)| p == param)
            })
        })
        .collect()
}

fn map_stage(
    kind: GfxCanonKind,
    visibility: D3D12_SHADER_VISIBILITY,
    t: &HostShader,
    replaced: bool,
) -> Result<MappedStage, GfxCanonRefusal> {
    let pixel = visibility == D3D12_SHADER_VISIBILITY_PIXEL;
    if !super::cs_canon::global_title_eligible(t, replaced) {
        return Err(GfxCanonRefusal::LocalSamplers);
    }
    if !t.root_cbvs.is_empty() {
        return Err(GfxCanonRefusal::RootCbv);
    }
    let (flat_slots, promo_slots) = if pixel {
        (kind.ps_flat_slots(), kind.ps_promo_slots())
    } else {
        (0, 0)
    };
    if t
        .flat_tables
        .iter()
        .any(|&(slot, _)| u32::from(slot) >= flat_slots)
    {
        return Err(GfxCanonRefusal::FlatCbv);
    }
    if t.promo_cbvs.len() > promo_slots as usize
        || t.promo_cbvs.iter().any(|c| u32::from(c.reg) >= promo_slots)
    {
        return Err(GfxCanonRefusal::PromoCbv);
    }
    if !t.root_uavs.is_empty() {
        return Err(GfxCanonRefusal::RootUav);
    }
    let dwords = t.user_data_dwords();
    let dwords_max = if pixel {
        kind.ps_user_data_max()
    } else {
        kind.user_data_max()
    };
    if dwords > dwords_max {
        return Err(GfxCanonRefusal::UserData);
    }
    let root_srvs = t
        .root_srvs
        .iter()
        .map(|&slot| {
            srv_param(kind, pixel, slot)
                .map(|param| (slot, param))
                .ok_or(GfxCanonRefusal::RootSrv)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let user_data = (dwords > 0).then_some((
        if pixel {
            PARAM_PS_USER_DATA
        } else {
            PARAM_UP_USER_DATA
        },
        dwords,
    ));
    let flat_tables = t
        .flat_tables
        .iter()
        .map(|&(slot, _)| (slot, kind.ps_flat_base() + u32::from(slot)))
        .collect();
    let promo_cbvs = t
        .promo_cbvs
        .iter()
        .map(|&cbv| (cbv, kind.ps_promo_base() + u32::from(cbv.reg)))
        .collect();
    Ok(MappedStage {
        user_data,
        root_srvs,
        flat_tables,
        promo_cbvs,
        unused_cbv_params: Vec::new(),
    })
}

fn srv_param(kind: GfxCanonKind, pixel: bool, slot: u8) -> Option<u32> {
    match slot {
        SLOT_TABLES if pixel => Some(PARAM_PS_TABLES),
        SLOT_TABLES => Some(PARAM_UP_TABLES),
        SLOT_SHIFTS => Some(PARAM_SHIFTS),
        SLOT_STRIDES => Some(PARAM_STRIDES),
        _ if pixel => None,
        _ => kind
            .title_views()
            .iter()
            .position(|&s| s == slot)
            .map(|n| PARAM_UP_VIEWS + n as u32),
    }
}

fn push_constants(
    params: &mut Vec<D3D12_ROOT_PARAMETER1>,
    dwords: u32,
    visibility: D3D12_SHADER_VISIBILITY,
) {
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

fn push_tables(
    params: &mut Vec<D3D12_ROOT_PARAMETER1>,
    ranges: &mut Vec<Box<D3D12_DESCRIPTOR_RANGE1>>,
    visibility: D3D12_SHADER_VISIBILITY,
    root_mode: RootDataStatic,
) {
    ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
        RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
        NumDescriptors: 1,
        BaseShaderRegister: u32::from(SLOT_TABLES),
        RegisterSpace: ROOT_CBV_SPACE,
        Flags: descriptor_range_flags(false, SLOT_TABLES, root_mode),
        OffsetInDescriptorsFromTableStart: 0,
    }));
    let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last().expect("just pushed");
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
}

fn push_root_srv(
    params: &mut Vec<D3D12_ROOT_PARAMETER1>,
    slot: u8,
    visibility: D3D12_SHADER_VISIBILITY,
    root_mode: RootDataStatic,
) {
    params.push(D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_SRV,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                ShaderRegister: u32::from(slot),
                RegisterSpace: ROOT_CBV_SPACE,
                Flags: root_descriptor_flags(D3D12_ROOT_PARAMETER_TYPE_SRV, slot, root_mode),
            },
        },
        ShaderVisibility: visibility,
    });
}

pub(crate) fn desc(
    kind: GfxCanonKind,
    root_mode: RootDataStatic,
) -> (
    Vec<D3D12_ROOT_PARAMETER1>,
    Vec<Box<D3D12_DESCRIPTOR_RANGE1>>,
) {
    let (mut params, mut ranges) = (Vec::new(), Vec::new());
    push_constants(&mut params, kind.user_data_max(), kind.upstream());
    push_constants(
        &mut params,
        kind.ps_user_data_max(),
        D3D12_SHADER_VISIBILITY_PIXEL,
    );
    push_tables(&mut params, &mut ranges, kind.upstream(), root_mode);
    push_tables(
        &mut params,
        &mut ranges,
        D3D12_SHADER_VISIBILITY_PIXEL,
        root_mode,
    );
    push_root_srv(
        &mut params,
        SLOT_SHIFTS,
        D3D12_SHADER_VISIBILITY_ALL,
        root_mode,
    );
    push_root_srv(
        &mut params,
        SLOT_STRIDES,
        D3D12_SHADER_VISIBILITY_ALL,
        root_mode,
    );
    for &slot in kind.title_views() {
        push_root_srv(&mut params, slot, kind.upstream(), root_mode);
    }
    for slot in 0..kind.ps_flat_slots() {
        push_root_cbv(
            &mut params,
            slot,
            FLAT_TABLE_SPACE,
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE,
        );
    }
    for reg in 0..kind.ps_promo_slots() {
        push_root_cbv(
            &mut params,
            reg,
            PROMO_CBV_SPACE,
            D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE,
        );
    }
    debug_assert_eq!(params.len() as u32, kind.params());
    debug_assert_eq!(root_signature_dwords(&params), kind.dwords());
    (params, ranges)
}

fn push_root_cbv(
    params: &mut Vec<D3D12_ROOT_PARAMETER1>,
    register: u32,
    space: u32,
    flags: D3D12_ROOT_DESCRIPTOR_FLAGS,
) {
    params.push(D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_CBV,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                ShaderRegister: register,
                RegisterSpace: space,
                Flags: flags,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_PIXEL,
    });
}

pub(crate) fn shared_samplers(aniso16: bool) -> Vec<D3D12_STATIC_SAMPLER_DESC> {
    super::cs_canon::title_static_samplers(aniso16)
        .into_iter()
        .enumerate()
        .map(|(register, s)| D3D12_STATIC_SAMPLER_DESC {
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
            ShaderRegister: register as u32,
            RegisterSpace: larp_shader::emit::SAMPLER_SPACE,
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_root_is_on_unless_turned_off() {
        for on in [None, Some(""), Some("1"), Some("on"), Some("yes")] {
            assert!(unified_root_from(on), "{on:?}");
        }
        for off in ["0", "off", "OFF", " false ", "No"] {
            assert!(!unified_root_from(Some(off)), "{off:?}");
        }
    }

    #[test]
    fn both_shapes_serialize_with_the_shared_title_samplers() {
        for kind in [GfxCanonKind::MeshS23, GfxCanonKind::VertexS23] {
            let (params, ranges) = desc(kind, RootDataStatic::Off);
            let samplers = shared_samplers(false);
            let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
                Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
                Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                    Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                        NumParameters: params.len() as u32,
                        pParameters: params.as_ptr(),
                        NumStaticSamplers: samplers.len() as u32,
                        pStaticSamplers: samplers.as_ptr(),
                        Flags: D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
                            | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED,
                    },
                },
            };
            let mut blob = None;
            // SAFETY: all descriptor arrays outlive serialization.
            unsafe { D3D12SerializeVersionedRootSignature(&desc, &mut blob, None) }.expect("canonical root serializes");
            assert!(blob.is_some());
            assert_eq!(ranges.len(), 2);
        }
    }

    #[test]
    fn canonical_s23_roots_fit_the_budget_with_one_shared_sampler_array() {
        for (kind, max, unused) in [(GfxCanonKind::MeshS23, 60, 5), (GfxCanonKind::VertexS23, 64, 4)] {
            let (params, ranges) = desc(kind, RootDataStatic::Off);
            assert_eq!(root_signature_dwords(&params), max);
            assert_eq!(ranges.len(), 2);
            let samplers = shared_samplers(false);
            assert_eq!(samplers.len(), larp_shader::emit::TITLE_SAMPLERS.len());
            assert!(samplers.iter().enumerate().all(|(i, s)| s.ShaderRegister == i as u32 && s.ShaderVisibility == D3D12_SHADER_VISIBILITY_ALL));
            let promoted = shared_samplers(true);
            for idx in [10, 14, 16, 17, 18] {
                assert_eq!(promoted[idx].MaxAnisotropy, 16);
                assert!(samplers[idx].MaxAnisotropy < 16);
            }
            assert_eq!(unused_cbv_params(kind, &[]).len(), unused);
        }
    }
}
