//! One P78 build flight bounded by the DIRECT submission that produced its inputs.

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

pub(crate) fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    crate::perf_flags::env_bool_default_off(
        &ON,
        "LARP_T4_P78_BUILDS",
        "P78 builds on dedicated compute",
    )
}

/// Exact P78 preparation shaders from the P78 capture cohort. The four
/// tail shaders always stay on DIRECT and cannot identify a build prefix.
pub(crate) fn preparation(hash: &str) -> bool {
    matches!(
        hash,
        "90a0692af4320129"
            | "3cf39f4495b908d0"
            | "8f9eb68d0c6dd5cf"
            | "dd24ff46af3ae6ee"
            | "e06a21f3cea46973"
            | "75bd00da58a1615c"
            | "4518151afe8c6c09"
            | "f16876929fa64f9f"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Join {
    Consumer,
    UnknownPick,
    SharedResource,
    Barrier,
    Signal,
    SubmissionEnd,
}

pub(crate) fn first_join(rt: bool, unknown: bool, shared: bool, barrier: bool) -> Option<Join> {
    if rt {
        Some(Join::Consumer)
    } else if unknown {
        Some(Join::UnknownPick)
    } else if shared {
        Some(Join::SharedResource)
    } else if barrier {
        Some(Join::Barrier)
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reject {
    Unidentified,
    QueryOrSplit,
    BuildEffects,
    Allocation,
    ComputeQueue,
    Repeated,
    EmptyWindow,
    NotDirect,
    GateWait,
    Compaction,
    ScratchCap,
    Snapshot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) packet: usize,
    pub(crate) join: usize,
}

impl Window {
    pub(crate) fn limit(packet: usize, runs_end: usize, ends: &[usize]) -> (usize, Join) {
        match ends.iter().copied().find(|&end| end > packet && end <= runs_end) {
            Some(end) => (end, Join::Signal),
            None => (runs_end, Join::SubmissionEnd),
        }
    }

    pub(crate) fn new(packet: usize, join: usize) -> Option<Self> {
        (join > packet + 1).then_some(Self { packet, join })
    }

    pub(crate) fn shifted(self, prefix: usize) -> Self {
        Self { packet: self.packet + prefix, join: self.join + prefix }
    }

    pub(crate) fn ends(self, all: &[usize]) -> (&[usize], Vec<usize>) {
        let first = all.partition_point(|&end| end <= self.packet);
        (&all[..first], all[first..].iter().map(|end| end - self.join).collect())
    }
}

static WINDOWS: AtomicU64 = AtomicU64::new(0);
static DIRECT_BESIDE: AtomicU64 = AtomicU64::new(0);
static RING_CHECKED: AtomicU64 = AtomicU64::new(0);
static RING_MISMATCHES: AtomicU64 = AtomicU64::new(0);
static REJECTS: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];
static JOINS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub(crate) fn rejected(why: Reject) {
    REJECTS[why as usize].fetch_add(1, Relaxed);
}

pub(crate) fn window(reason: Join, beside: usize) {
    WINDOWS.fetch_add(1, Relaxed);
    DIRECT_BESIDE.fetch_add(beside as u64, Relaxed);
    JOINS[reason as usize].fetch_add(1, Relaxed);
}

pub(crate) fn report() {
    if !enabled() {
        return;
    }
    tracing::info!(
        t4_windows = WINDOWS.load(Relaxed),
        t4_direct_beside = DIRECT_BESIDE.load(Relaxed),
        t4_first_join_reason = ?JOINS.each_ref().map(|v| v.load(Relaxed)),
        t4_ring_checked = RING_CHECKED.load(Relaxed),
        t4_ring_check_kind = "private resource provenance and range",
        t4_ring_mismatches = RING_MISMATCHES.load(Relaxed),
        t4_rejected_reasons = ?REJECTS.each_ref().map(|v| v.load(Relaxed)),
        "P78 build flight counters"
    );
}

pub(crate) struct Queue {
    pub(crate) queue: ID3D12CommandQueue,
    pub(crate) fence: ID3D12Fence,
}

impl Queue {
    pub(crate) fn new(device: &ID3D12Device) -> windows::core::Result<Self> {
        // SAFETY: ordinary D3D12 queue and fence creation.
        unsafe {
            let queue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: crate::queues::T4_COMPUTE_TYPE,
                ..Default::default()
            })?;
            crate::host::name(&queue, || "T4 P78 compute queue".to_owned());
            let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            Ok(Self { queue, fence })
        }
    }
}

/// A DIRECT-produced, private post-remap TLAS instance allocation, still
/// held by the producing list. Both packet variants read these exact
/// bytes, after the remap and its UAV-to-SRV transition on DIRECT.
#[derive(Clone)]
pub(crate) struct Snapshot {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) len: u64,
}

impl Snapshot {
    fn verifies(&self, gpu: u64, count: u32) -> bool {
        // SAFETY: this is the held private buffer that DIRECT filled.
        let (base, width) = unsafe { (self.buffer.GetGPUVirtualAddress(), self.buffer.GetDesc().Width) };
        verifies_snapshot(base, width, self.len, gpu, count)
    }
}

fn verifies_snapshot(base: u64, width: u64, len: u64, gpu: u64, count: u32) -> bool {
    gpu != 0 && gpu == base && u64::from(count) * 64 == len && len <= width
}

pub(crate) struct Build<'a> {
    pub(crate) desc: &'a D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC,
    pub(crate) scratch_bytes: u64,
    pub(crate) result_bytes: u64,
    pub(crate) snapshot: Option<&'a Snapshot>,
}

struct Recording {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList4,
}

impl Recording {
    fn new(device: &ID3D12Device, kind: D3D12_COMMAND_LIST_TYPE, label: &'static str) -> windows::core::Result<Self> {
        // SAFETY: allocator and list use the same type.
        unsafe {
            let allocator = device.CreateCommandAllocator(kind)?;
            let list: ID3D12GraphicsCommandList4 = device.CreateCommandList(0, kind, &allocator, None)?;
            crate::host::name(&list, || label.to_owned());
            list.Close()?;
            Ok(Self { allocator, list })
        }
    }

    fn record(&self, builds: &[Build<'_>], scratch: &ID3D12Resource, offsets: &[u64]) -> windows::core::Result<ID3D12CommandList> {
        let mut batch = crate::rt::BuildBatch::default();
        // SAFETY: this pair only returns to the pool when the producer's
        // joined fence has retired. The producer also holds every build input.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            let gpu = scratch.GetGPUVirtualAddress();
            let common = D3D12_RESOURCE_STATE_COMMON;
            let uav = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
            self.list.ResourceBarrier(&[crate::host::transition(scratch, common, uav)]);
            for (build, &offset) in builds.iter().zip(offsets) {
                let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    ScratchAccelerationStructureData: gpu + offset,
                    ..*build.desc
                };
                let top = desc.Inputs.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL;
                if batch.push(top, desc.DestAccelerationStructureData, build.result_bytes,
                    desc.ScratchAccelerationStructureData, build.scratch_bytes)
                {
                    crate::barriers::t4_order_builds(&self.list);
                }
                self.list.BuildRaytracingAccelerationStructure(&desc, None);
            }
            crate::barriers::t4_order_builds(&self.list);
            self.list.ResourceBarrier(&[crate::host::transition(scratch, uav, common)]);
            self.list.Close()?;
            self.list.cast()
        }
    }
}

struct PacketMemory {
    direct: Recording,
    compute: Recording,
    scratch: ID3D12Resource,
    cap: u64,
}

// The host device is process-wide. Pool at most 64 MiB of retired packets.
static SPARES: Mutex<Vec<PacketMemory>> = Mutex::new(Vec::new());

pub(crate) struct Packet {
    pub(crate) direct: ID3D12CommandList,
    pub(crate) compute: ID3D12CommandList,
    memory: Option<PacketMemory>,
}

impl Drop for Packet {
    fn drop(&mut self) {
        let mut spares = SPARES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(memory) = self.memory.take()
            && spares.len() < 4
            && memory.cap + spares.iter().map(|p| p.cap).sum::<u64>() <= 64 << 20
        {
            spares.push(memory);
        }
    }
}

impl Packet {
    pub(crate) fn record(host: &crate::host::Host, builds: &[Build<'_>]) -> Result<Self, Reject> {
        let mut scratch_bytes = 0u64;
        let mut offsets = Vec::with_capacity(builds.len());
        for build in builds {
            offsets.push(scratch_bytes);
            let size = build.scratch_bytes.max(256).checked_next_multiple_of(256).ok_or(Reject::ScratchCap)?;
            scratch_bytes = scratch_bytes.checked_add(size).filter(|&size| size <= 64 << 20).ok_or(Reject::ScratchCap)?;
            let input = &build.desc.Inputs;
            if input.Type == D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL && input.NumDescs > 0 {
                // SAFETY: the union contains InstanceDescs for a top-level build.
                let gpu = unsafe { input.Anonymous.InstanceDescs };
                RING_CHECKED.fetch_add(1, Relaxed);
                if !build.snapshot.is_some_and(|snapshot| snapshot.verifies(gpu, input.NumDescs)) {
                    RING_MISMATCHES.fetch_add(1, Relaxed);
                    return Err(Reject::Snapshot);
                }
            }
        }
        let cap = scratch_bytes.max(256).next_power_of_two();
        let reusable = {
            let mut spares = SPARES.lock().unwrap_or_else(|e| e.into_inner());
            spares.iter().enumerate().filter(|(_, p)| p.cap >= cap)
                .min_by_key(|(_, p)| p.cap).map(|(i, _)| i)
                .map(|i| spares.swap_remove(i))
        };
        let memory = match reusable {
            Some(memory) => memory,
            None => PacketMemory {
                scratch: host.uav_buffer(crate::hostmem::Pool::Bind, cap).ok_or(Reject::Allocation)?,
                direct: Recording::new(&host.device, D3D12_COMMAND_LIST_TYPE_DIRECT, "T4 P78 DIRECT fallback")
                    .map_err(|_| Reject::Allocation)?,
                compute: Recording::new(&host.device, crate::queues::T4_COMPUTE_TYPE, "T4 P78 RTAS builds")
                    .map_err(|_| Reject::Allocation)?,
                cap,
            },
        };
        let direct = memory.direct.record(builds, &memory.scratch, &offsets).map_err(|_| Reject::Allocation)?;
        let compute = memory.compute.record(builds, &memory.scratch, &offsets).map_err(|_| Reject::Allocation)?;
        Ok(Self { direct, compute, memory: Some(memory) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p78_admission_excludes_the_tail_and_partial_ids() {
        assert!(preparation("90a0692af4320129"));
        assert!(!preparation("90a0692a"));
        assert!(!preparation("72f552f4553fb5f9"));
    }

    #[test]
    fn unknown_picks_and_conservative_barriers_join() {
        assert_eq!(
            first_join(false, true, false, false),
            Some(Join::UnknownPick)
        );
        assert_eq!(first_join(false, false, false, true), Some(Join::Barrier));
        assert_eq!(first_join(true, true, true, true), Some(Join::Consumer));
        assert_eq!(
            first_join(false, false, true, false),
            Some(Join::SharedResource)
        );
        assert_eq!(first_join(false, false, false, false), None);
    }

    #[test]
    fn windows_require_beside_work_and_preserve_the_join_group() {
        assert_eq!(Window::new(4, 5), None);
        assert_eq!(Window::limit(4, 7, &[2, 7, 9]), (7, Join::Signal));
        assert_eq!(Window::limit(4, 7, &[2, 9]), (7, Join::SubmissionEnd));
        let window = Window::new(4, 7).unwrap().shifted(2);
        assert_eq!(window, Window { packet: 6, join: 9 });
        assert_eq!(window.ends(&[4, 9, 11]), (&[4][..], vec![0, 2]));
    }

    #[test]
    fn compute_packet_records_and_executes_with_its_own_allocator_and_scratch() {
        use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R32G32B32_FLOAT, DXGI_SAMPLE_DESC};
        use crate::hostmem::Pool;

        const CHILD: &str = "LARP_TEST_T4_DXR_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args(["--exact", "t4::tests::compute_packet_records_and_executes_with_its_own_allocator_and_scratch",
                    "--test-threads=1", "--nocapture"])
                .env(CHILD, "1")
                .env("LARP_T4_P78_BUILDS", "1")
                .status().expect("DXR test child");
            assert!(status.success());
            return;
        }
        let require = std::env::var("LARP_TEST_REQUIRE_DXR").as_deref() == Ok("1");
        let Some(host) = crate::host::host() else {
            assert!(!require, "no D3D12 adapter");
            eprintln!("skip: no D3D12 adapter available");
            return;
        };
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
        // SAFETY: the device writes the structure passed by address.
        let rt = unsafe {
            host.device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5,
                (&raw mut options).cast(), size_of_val(&options) as u32)
        };
        if rt.is_err() || options.RaytracingTier == D3D12_RAYTRACING_TIER_NOT_SUPPORTED {
            assert!(!require, "no DXR device");
            eprintln!("skip: no DXR device available");
            return;
        }
        let device: ID3D12Device5 = host.device.cast().expect("DXR device");
        let make_result = |inputs: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS| {
            let mut sizes = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
            // SAFETY: geometry desc pointers remain live through the query.
            unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(&inputs, &mut sizes) };
            assert!(sizes.ResultDataMaxSizeInBytes > 0);
            let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
            let buffer = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: sizes.ResultDataMaxSizeInBytes,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                ..Default::default()
            };
            let mut dest: Option<ID3D12Resource> = None;
            unsafe {
                device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer,
                    D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE, None, &mut dest)
            }.expect("create RTAS buffer");
            let dest = dest.expect("RTAS buffer");
            let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                DestAccelerationStructureData: unsafe { dest.GetGPUVirtualAddress() },
                Inputs: inputs,
                ..Default::default()
            };
            (dest, desc, sizes)
        };
        let (vertices, data) = host.upload_buffer(Pool::Bind, 36).expect("triangle");
        let xyz = [0f32, 0., 0., 1., 0., 0., 0., 1., 0.];
        unsafe { std::ptr::copy_nonoverlapping(xyz.as_ptr().cast::<u8>(), data, 36) };
        let geometry = D3D12_RAYTRACING_GEOMETRY_DESC {
            Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
            Flags: D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE,
            Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                    VertexCount: 3,
                    VertexFormat: DXGI_FORMAT_R32G32B32_FLOAT,
                    VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE {
                        StartAddress: unsafe { vertices.GetGPUVirtualAddress() },
                        StrideInBytes: 12,
                    },
                    ..Default::default()
                },
            },
        };
        let (_blas, blas, blas_sizes) = make_result(D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
            NumDescs: 1,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: &geometry },
            ..Default::default()
        });
        let (source, words) = host.upload_buffer(Pool::Bind, 64).expect("instance source");
        let placed = host.uav_buffer(Pool::Bind, 64).expect("private instance buffer");
        let mut instance = [0u32; 16];
        instance[0] = 1.0f32.to_bits();
        instance[5] = 1.0f32.to_bits();
        instance[10] = 1.0f32.to_bits();
        instance[12] = 0xff << 24;
        instance[14] = blas.DestAccelerationStructureData as u32;
        instance[15] = (blas.DestAccelerationStructureData >> 32) as u32;
        let prep = host.new_list().expect("DIRECT producer");
        prep.mark_work();
        prep.note_rt_write();
        unsafe {
            std::ptr::copy_nonoverlapping(instance.as_ptr().cast::<u8>(), words, 64);
            let common = D3D12_RESOURCE_STATE_COMMON;
            let dst = D3D12_RESOURCE_STATE_COPY_DEST;
            let readable = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
            prep.list.ResourceBarrier(&[crate::host::transition(&placed, common, dst)]);
            prep.list.CopyBufferRegion(&placed, 0, &source, 0, 64);
            prep.list.ResourceBarrier(&[crate::host::transition(&placed, dst, readable)]);
        }
        let gpu = unsafe { placed.GetGPUVirtualAddress() };
        let snapshot = Snapshot { buffer: placed, len: 64 };
        let (_tlas, tlas, tlas_sizes) = make_result(D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
            Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
            NumDescs: 1,
            DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
            Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { InstanceDescs: gpu },
            ..Default::default()
        });
        let packet = Packet::record(host, &[
            Build { desc: &blas, scratch_bytes: blas_sizes.ScratchDataSizeInBytes, result_bytes: blas_sizes.ResultDataMaxSizeInBytes, snapshot: None },
            Build { desc: &tlas, scratch_bytes: tlas_sizes.ScratchDataSizeInBytes, result_bytes: tlas_sizes.ResultDataMaxSizeInBytes, snapshot: Some(&snapshot) },
        ]).expect("record paired BLAS/TLAS packet");
        unsafe {
            assert_eq!(packet.direct.GetType(), D3D12_COMMAND_LIST_TYPE_DIRECT);
            assert_eq!(packet.compute.GetType(), D3D12_COMMAND_LIST_TYPE_COMPUTE);
        }
        prep.set_t4_packet(packet);
        prep.close();
        let peer = host.new_list().expect("independent DIRECT list");
        let (copy, value) = host.upload_buffer(Pool::Bind, 8).expect("independent copy source");
        let (observed, mapped) = host.shared_buffer(Pool::Bind, 8).expect("independent copy destination");
        peer.mark_work();
        unsafe {
            value.cast::<u64>().write_volatile(0x71e);
            peer.list.CopyBufferRegion(&observed, 0, &copy, 0, 8);
        }
        peer.close();
        host.wait_for_t4_test(&[&prep, &peer]);
        assert_eq!(unsafe { mapped.cast::<u64>().read_volatile() }, 0x71e);
        assert_eq!(WINDOWS.load(Relaxed), 1);
        assert_eq!(DIRECT_BESIDE.load(Relaxed), 1);

        peer.t4_continuation();
        assert!(peer.t4_split_candidate());
        peer.t4_note_split_barrier();
        assert!(!peer.t4_split_candidate());
        host.wait_for_t4_test(&[&prep, &peer]);
        assert_eq!(WINDOWS.load(Relaxed), 1);
        assert_eq!(REJECTS[Reject::EmptyWindow as usize].load(Relaxed), 1);
        eprintln!("joined one triangle BLAS and one nonempty TLAS on dedicated COMPUTE after an independent DIRECT list; conservative join used DIRECT fallback");
    }

    #[test]
    fn instance_snapshot_matches_the_exact_remapped_extent() {
        assert!(verifies_snapshot(4096, 256, 128, 4096, 2));
        assert!(!verifies_snapshot(4096, 256, 128, 4096, 3));
        assert!(!verifies_snapshot(4096, 256, 128, 4096 + 64, 2));
        assert!(!verifies_snapshot(4096, 64, 128, 4096, 2));
    }
}
