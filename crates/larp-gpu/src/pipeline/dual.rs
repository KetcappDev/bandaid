//! Optional constant-specialized twins in the currently bound PSO bank.

use std::path::PathBuf;
use windows::Win32::Graphics::Direct3D12::*;

use crate::uber_guard::{self, ConstAssumptions};
use super::host::Stage;

pub(crate) struct Twin {
    pub(crate) pso: ID3D12PipelineState,
    pub(crate) assumptions: ConstAssumptions,
}

pub(crate) struct Candidate {
    code: Vec<u8>,
    assumptions: ConstAssumptions,
}

impl Candidate {
    pub(crate) fn bytecode(&self) -> D3D12_SHADER_BYTECODE {
        D3D12_SHADER_BYTECODE { pShaderBytecode: self.code.as_ptr().cast(), BytecodeLength: self.code.len() }
    }

    pub(crate) fn pso_key(&self, base: &str) -> String {
        let assumptions = blake3::Hash::from_bytes(self.assumptions.cache_key());
        let code = blake3::hash(&self.code);
        format!("{base}-w11-{assumptions}-{code}")
    }

    pub(crate) fn finish(self, pso: ID3D12PipelineState) -> Twin {
        Twin { pso, assumptions: self.assumptions }
    }
}

/// Runtime overrides are paired to the exact base bytecode, the guest hash
/// and the sorted assumptions. They never enter the base shader cache.
pub(crate) fn load(stage: &Stage, bytecode: &[u8]) -> Option<Candidate> {
    if !uber_guard::enabled() || stage.translated().replaced || stage.quad {
        return None;
    }
    let assumptions = crate::uber_spec::profile()?.assumptions(&stage.shader.hash)?.clone();
    let base = &stage.translated().host;
    let code = precompiled(stage, bytecode, &assumptions)
        .or_else(|| specialize(stage, base, bytecode, &assumptions))?;
    Some(Candidate { code, assumptions })
}

fn precompiled(stage: &Stage, bytecode: &[u8], assumptions: &ConstAssumptions) -> Option<Vec<u8>> {
    let dir = PathBuf::from(std::env::var_os("LARP_UBER_PRECOMPILED_DIR")?);
    let base = blake3::hash(bytecode);
    let spec = blake3::Hash::from_bytes(assumptions.cache_key());
    let path = dir.join(format!("{}.{base}.{spec}.dxil", stage.shader.hash));
    let code = std::fs::read(path).ok()?;
    larp_shader::Container::parse(&code).ok()?.part(larp_shader::FourCC::DXIL)?;
    Some(code)
}

fn specialize(stage: &Stage, base: &larp_shader::emit::HostShader, bytecode: &[u8], assumptions: &ConstAssumptions) -> Option<Vec<u8>> {
    use larp_shader::emit::{self, ConstAssumption, ConstKind};
    let input = &stage.shader.container;
    // Variants made under different translator overrides require their own
    // assumptions and exact bytecode pair. Refuse to specialize such a base.
    if emit::translate(input).ok()?.dxil != bytecode {
        return None;
    }
    let assumptions = emit::ConstAssumptions::new(assumptions.as_slice().iter().map(|word| ConstAssumption {
        kind: match word.kind {
            uber_guard::ConstKind::Ud => ConstKind::Ud,
            uber_guard::ConstKind::Cbv => ConstKind::Cbv,
        },
        table_slot: word.table_slot,
        ud_index: word.ud_index,
        entry_idx: word.entry_idx,
        byte_off: word.byte_off,
        value: word.value,
    }).collect());
    let (candidate, hits) = emit::translate_with_const_assumptions(input, &assumptions);
    let candidate = candidate.ok()?;
    if hits == 0 || candidate.dxil == bytecode || !abi_matches(base, &candidate) {
        return None;
    }
    Some(candidate.dxil)
}

fn abi_matches(a: &larp_shader::emit::HostShader, b: &larp_shader::emit::HostShader) -> bool {
    a.stage == b.stage
        && a.user_data == b.user_data
        && a.static_samplers == b.static_samplers
        && a.global_sampler_regs == b.global_sampler_regs
        && a.root_cbvs == b.root_cbvs
        && a.root_srvs == b.root_srvs
        && a.root_uavs == b.root_uavs
        && a.flat_tables == b.flat_tables
        && a.promo_cbvs == b.promo_cbvs
        && a.root_indexed_views == b.root_indexed_views
        && a.half_views == b.half_views
        && a.slot_views == b.slot_views
}

pub(crate) fn load_compute(stage: &Stage, bytecode: &[u8], device: &ID3D12Device, root: &ID3D12RootSignature) -> Option<Twin> {
    let candidate = load(stage, bytecode)?;
    let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
        // SAFETY: the copied raw pointer remains owned by the pipeline; the
        // descriptor uses a borrowed pointer and never releases it.
        pRootSignature: unsafe { std::mem::transmute_copy(root) },
        CS: candidate.bytecode(),
        ..Default::default()
    };
    // SAFETY: both the root signature and bytecode outlive PSO creation.
    let pso = unsafe { device.CreateComputePipelineState(&desc) }.ok()?;
    Some(candidate.finish(pso))
}
