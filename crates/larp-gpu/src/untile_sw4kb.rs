// (`LARP_GPU_UNTILE_SW4KB=1`, off by default.)
//! Host-only streamed texture utility. This shader does not enter guest translation or the PSO catalog.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use larp_formats::texture::{Layout, Sw4KbAddress};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::core::Result;

use crate::host::{PooledUpload, transition};

const MIN_BYTES: u64 = 256 << 10;
const GROUP_WIDTH: u32 = 64;

static GPU_MIPS: AtomicU64 = AtomicU64::new(0);
static GPU_BYTES: AtomicU64 = AtomicU64::new(0);
static CPU_MIPS: AtomicU64 = AtomicU64::new(0);

#[inline(never)]
pub(crate) fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let on = std::env::var("LARP_GPU_UNTILE_SW4KB").as_deref() == Ok("1");
        if on {
            tracing::info!("streamed mips: SW_4KB_S mips untiled on the card (LARP_GPU_UNTILE_SW4KB)");
        }
        on
    })
}

pub(crate) fn cpu_mips(count: u64) {
    CPU_MIPS.fetch_add(count, Relaxed);
}

#[inline(never)]
pub(crate) fn log_counts() {
    let gpu_untiled_mips = GPU_MIPS.load(Relaxed);
    let gpu_untiled_bytes = GPU_BYTES.load(Relaxed);
    let cpu_fallback_mips = CPU_MIPS.load(Relaxed);
    if gpu_untiled_mips != 0 || cpu_fallback_mips != 0 {
        tracing::info!(
            gpu_untiled_mips,
            gpu_untiled_bytes,
            cpu_fallback_mips,
            "streamed mip untile"
        );
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Constants {
    width: u32,
    height: u32,
    pitch_blocks: u32,
    element_bytes: u32,
    row_pitch: u32,
    x_shift: u32,
    y_shift: u32,
    x_mask: u32,
    y_mask: u32,
    tail_x: u32,
    tail_y: u32,
}

pub(crate) struct Mip {
    pub(crate) subresource: u32,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    pub(crate) source: std::ops::Range<usize>,
    constants: Constants,
    staged_offset: u64,
}

impl Mip {
    #[allow(clippy::too_many_arguments)]
    #[inline(never)]
    pub(crate) fn new(
        layout: &Layout,
        level: u32,
        slice: u32,
        read_offset: u64,
        read_len: usize,
        subresource: u32,
        footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        rows: u32,
        row_bytes: u64,
    ) -> Option<Self> {
        if row_bytes.checked_mul(u64::from(rows))? < MIN_BYTES {
            return None;
        }
        Self::plan(
            layout,
            level,
            slice,
            read_offset,
            read_len,
            subresource,
            footprint,
            rows,
            row_bytes,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan(
        layout: &Layout,
        level: u32,
        slice: u32,
        read_offset: u64,
        read_len: usize,
        subresource: u32,
        footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        rows: u32,
        row_bytes: u64,
    ) -> Option<Self> {
        let Sw4KbAddress {
            offset,
            size,
            pitch_blocks,
            x_shift,
            y_shift,
            x_mask,
            y_mask,
            tail_x,
            tail_y,
        } = layout.sw4kb_address(level, slice)?;
        let mip = layout.mips.get(level as usize)?;
        let element_bytes = layout.desc.element_bytes;
        let row_pitch = footprint.Footprint.RowPitch;
        if rows != mip.height
            || footprint.Footprint.Depth != 1
            || row_bytes != u64::from(mip.width) * u64::from(element_bytes)
            || row_bytes > u64::from(row_pitch)
            || !row_pitch.is_multiple_of(16)
            || rows.checked_mul(row_pitch).is_none()
            || size > u64::from(u32::MAX)
        {
            return None;
        }
        let start = usize::try_from(offset.checked_sub(read_offset)?).ok()?;
        let end = start.checked_add(usize::try_from(size).ok()?)?;
        if end > read_len {
            return None;
        }
        Some(Self {
            subresource,
            footprint,
            source: start..end,
            staged_offset: 0,
            constants: Constants {
                width: mip.width,
                height: mip.height,
                pitch_blocks,
                element_bytes,
                row_pitch,
                x_shift,
                y_shift,
                x_mask,
                y_mask,
                tail_x,
                tail_y,
            },
        })
    }

    fn output_len(&self) -> u64 {
        u64::from(self.constants.height) * u64::from(self.constants.row_pitch)
    }

    fn texel_bytes(&self) -> u64 {
        u64::from(self.constants.width)
            * u64::from(self.constants.height)
            * u64::from(self.constants.element_bytes)
    }
}

struct Pipeline {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

impl Pipeline {
    fn new(device: &ID3D12Device) -> Result<Self> {
        let cs = crate::host::compile(
            include_str!("untile_sw4kb.hlsl"),
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
        )?;
        let constants = D3D12_ROOT_PARAMETER {
            ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Constants: D3D12_ROOT_CONSTANTS {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                    Num32BitValues: (size_of::<Constants>() / 4) as u32,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let descriptor = |kind| D3D12_ROOT_PARAMETER {
            ParameterType: kind,
            Anonymous: D3D12_ROOT_PARAMETER_0 {
                Descriptor: D3D12_ROOT_DESCRIPTOR {
                    ShaderRegister: 0,
                    RegisterSpace: 0,
                },
            },
            ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
        };
        let params = [
            constants,
            descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV),
            descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV),
        ];
        let root = crate::host::root_signature_from_params(device, &params)?;
        // SAFETY: the pipeline description borrows the live signature and bytecode.
        unsafe {
            let pso = device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: cs.as_ptr().cast(),
                    BytecodeLength: cs.len(),
                },
                ..Default::default()
            })?;
            Ok(Self { root, pso })
        }
    }

    unsafe fn dispatch(
        &self,
        list: &ID3D12GraphicsCommandList,
        constants: &Constants,
        source: u64,
        output: u64,
    ) {
        // SAFETY: source and output are live buffers in SRV and UAV states,
        // and the plan bounds every shader access to these bindings.
        unsafe {
            list.SetComputeRoot32BitConstants(
                0,
                (size_of::<Constants>() / 4) as u32,
                std::ptr::from_ref(constants).cast(),
                0,
            );
            list.SetComputeRootShaderResourceView(1, source);
            list.SetComputeRootUnorderedAccessView(2, output);
            list.Dispatch(
                (constants.row_pitch / 16).div_ceil(GROUP_WIDTH),
                constants.height,
                1,
            );
        }
    }

    /// Records the same dispatch and barriers for the runtime and readback test.
    unsafe fn record(
        &self,
        list: &ID3D12GraphicsCommandList,
        staged: &ID3D12Resource,
        output: &ID3D12Resource,
        mips: &[Mip],
    ) {
        // SAFETY: buffers are live, their initial states match the transitions,
        // and all mip plans refer to disjoint output footprints.
        unsafe {
            list.ResourceBarrier(&[transition(
                staged,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
            list.SetComputeRootSignature(&self.root);
            list.SetPipelineState(&self.pso);
            let source_address = staged.GetGPUVirtualAddress();
            let output_address = output.GetGPUVirtualAddress();
            for mip in mips {
                self.dispatch(
                    list,
                    &mip.constants,
                    source_address + mip.staged_offset,
                    output_address + mip.footprint.Offset,
                );
            }
            // The transition orders the disjoint footprints' UAV writes before copy.
            list.ResourceBarrier(&[transition(
                output,
                D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
        }
    }
}

struct PackedMips {
    upload_len: u64,
    output_len: u64,
    mips: Vec<Mip>,
}

impl PackedMips {
    fn new(mut mips: Vec<Mip>) -> Option<Self> {
        if mips.is_empty() {
            return None;
        }
        let (mut upload_len, mut output_len) = (0u64, 0u64);
        for mip in &mut mips {
            mip.staged_offset = upload_len;
            // Each source is a complete set of 4 KiB tiles.
            upload_len += mip.source.len() as u64;
            mip.footprint.Offset =
                output_len.next_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT));
            output_len = mip.footprint.Offset + mip.output_len();
        }
        Some(Self {
            upload_len,
            output_len,
            mips,
        })
    }

    /// The mapped destination has at least upload_len writable bytes.
    unsafe fn fill_upload(&self, at: *mut u8, bytes: &[u8]) {
        for mip in &self.mips {
            let src = &bytes[mip.source.clone()];
            // SAFETY: offsets pack disjoint mip ranges into the allocated upload region.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    src.as_ptr(),
                    at.add(mip.staged_offset as usize),
                    src.len(),
                )
            };
        }
    }

    /// Records the upload-to-scratch copy and dispatches used by both the
    /// runtime and hardware proof. Buffers must survive queue completion.
    unsafe fn record(
        &self,
        pipeline: &Pipeline,
        list: &ID3D12GraphicsCommandList,
        upload: (&ID3D12Resource, u64),
        scratch: (&ID3D12Resource, &ID3D12Resource),
    ) {
        let (upload, upload_offset) = upload;
        let (staged, output) = scratch;
        // SAFETY: the caller holds the packed upload and both scratch buffers.
        unsafe {
            list.CopyBufferRegion(staged, 0, upload, upload_offset, self.upload_len);
            pipeline.record(list, staged, output, &self.mips);
        }
    }
}

pub(crate) struct Batch {
    pipeline: &'static Pipeline,
    pub(crate) upload: std::sync::Arc<PooledUpload>,
    upload_offset: u64,
    pub(crate) staged: ID3D12Resource,
    pub(crate) output: ID3D12Resource,
    packed: PackedMips,
}

impl Batch {
    #[inline(never)]
    pub(crate) fn prepare(bytes: &[u8], mips: Vec<Mip>) -> Option<Self> {
        let packed = PackedMips::new(mips)?;
        let host = crate::host::host()?;
        static PIPELINE: OnceLock<Option<Pipeline>> = OnceLock::new();
        let pipeline = PIPELINE
            .get_or_init(|| match Pipeline::new(&host.device) {
                Ok(pipeline) => Some(pipeline),
                Err(error) => {
                    tracing::info!(%error, "streamed mip GPU untile unavailable");
                    None
                }
            })
            .as_ref()?;

        let staged = scratch(
            host,
            packed.upload_len,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_FLAG_NONE,
        )?;
        let output = scratch(
            host,
            packed.output_len,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        )?;
        let (upload, upload_offset, at) = crate::texevents::upload_memory(packed.upload_len)?;
        // SAFETY: upload_memory reserved upload_len writable bytes for us.
        unsafe { packed.fill_upload(at, bytes) };
        Some(Self {
            pipeline,
            upload,
            upload_offset,
            staged,
            output,
            packed,
        })
    }

    pub(crate) fn copies(
        &self,
    ) -> impl Iterator<Item = (u32, D3D12_PLACED_SUBRESOURCE_FOOTPRINT)> + '_ {
        self.packed
            .mips
            .iter()
            .map(|m| (m.subresource, m.footprint))
    }

    /// Records the copy and dispatch on the direct-list that owns the subsequent texture copies.
    #[inline(never)]
    pub(crate) unsafe fn record(&self, list: &ID3D12GraphicsCommandList) {
        // SAFETY: the list is recording and all buffers remain alive through its fence.
        unsafe {
            self.packed.record(
                self.pipeline,
                list,
                (self.upload.resource(), self.upload_offset),
                (&self.staged, &self.output),
            );
        }
        GPU_MIPS.fetch_add(self.packed.mips.len() as u64, Relaxed);
        GPU_BYTES.fetch_add(self.packed.mips.iter().map(Mip::texel_bytes).sum(), Relaxed);
    }
}

fn scratch(
    host: &crate::host::Host,
    size: u64,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Option<ID3D12Resource> {
    let pool = crate::hostmem::Pool::Upload;
    crate::heaps::buffer(
        &host.device,
        crate::heaps::Kind::Card,
        pool,
        size,
        state,
        flags,
    )
    .or_else(|| {
        let (heap, resource) =
            committed_buffer(&host.device, size, D3D12_HEAP_TYPE_DEFAULT, state, flags).ok()?;
        crate::hostmem::committed(pool, &heap, &resource);
        Some(resource)
    })
}

fn committed_buffer(
    device: &ID3D12Device,
    size: u64,
    kind: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
    flags: D3D12_RESOURCE_FLAGS,
) -> Result<(D3D12_HEAP_PROPERTIES, ID3D12Resource)> {
    let heap = D3D12_HEAP_PROPERTIES {
        Type: kind,
        ..Default::default()
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut resource = None;
    // SAFETY: the resource description is a buffer and the output pointer is live.
    unsafe {
        device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut resource,
        )
    }?;
    Ok((heap, resource.ok_or_else(windows::core::Error::empty)?))
}

#[cfg(test)]
mod tests;
