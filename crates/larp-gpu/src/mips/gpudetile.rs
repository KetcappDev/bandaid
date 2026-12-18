//! Streamed mip reads detiled on the card (`LARP_GPU_DETILE`, off by default).
//!
//! Off, nothing here runs and the mip handles' path is as before: the
//! storage workers write a read's bytes into heap memory, the landing
//! thread detiles them on the processor (`Layout::detile`) into upload
//! memory, and `Host::mips_send` copies the upload into the texture.
//!
//! On (`1`), a read whose texture's layout this shader addresses (2D,
//! thin, single-sampled, linear or the six non-XOR `S`/`D` modes of 256 B,
//! 4 KiB and 64 KiB blocks, elements of 1, 2, 4, 8 or 16 bytes: every
//! uncompressed and BC format) is given memory in one card-visible arena
//! (a custom heap: write-back, in the PC's memory, [`ARENA_BYTES`]) in place
//! of heap memory. The storage workers write it as before; at landing the
//! processor only describes each subresource (a 64-byte job) and queues it
//! ([`super::Op::Detile`]). Any other read, a read that finds no room in the
//! arena, and a subresource a job cannot describe keep the processor path
//! (counted). `check`: as on, and a sample of the card's subresources is
//! also detiled on the processor and compared with what the card wrote
//! (counted, the first differences said).
//!
//! **The batch.** At each submission's mip send ([`record`]) every job
//! queued since the last one goes into one table: the table is copied to
//! the head of one card scratch buffer, one barrier (copy destination to
//! unordered access), one dispatch over all the jobs' threads (a thread
//! finds its job by a binary search of the table), one barrier (unordered
//! access to copy source); then the waves of the send copy each
//! subresource from the scratch buffer (card memory) into its texture with
//! `CopyTextureRegion`, in queue order, where the processor path copied
//! from upload memory over the bus. Two timestamps bracket the batch, a
//! third follows the send's copies; every 5 s a line says the card time per
//! frame, the textures, subresources and bytes, and the reads left on the
//! processor path.
//!
//! **Where the card's time goes.** The batch reads the tiled bytes over the
//! bus, which the processor path's copies did (out of upload memory); its
//! copies then read card memory. So the batch's time is mostly the bus
//! crossing moved out of the copies, and what the card pays on top is the
//! difference. A whole-block level is read in the source's own order (a
//! thread per source dword, bus reads in sequence: [`TILED_BY_SOURCE`]),
//! as a plain copy reads; a mip tail and a linear level a thread per output
//! dword. Measured in a standalone run of this shader
//! and the same commands (160 subresources, 6.4 MB of texels): the batch
//! is far cheaper than the same bytes copied over the bus (whole
//! reads, padding with it), and reading the tiles
//! a thread per output dword over the bus instead was slower still.
//!
//! The arena's bytes are kept (the read's `Memory` is held by its op, then
//! by the batch, which is retired with its submission) until the card has
//! read them. The arena is not zeroed: a request writing fewer bytes than
//! its destination zeroes the rest (`larp_hle` dstorage
//! `into_destination`, [`super::Hold::unzeroed`]), so the bytes detiled are
//! the processor path's.

// Storage reads land directly in mapped, card-visible host memory (custom
// heap, write-back, L0), converted on the graphics queue in submission
// order before CopyTextureRegion, so the processor never passes over the
// bytes a second time. This stands on LARP_GPU_DETILE
// alone.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use larp_formats::texture::{Desc, Dimension, Layout, Swizzle};
use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host;
use crate::hostmem::Pool;

/// What `LARP_GPU_DETILE` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Off,
    On,
    Check,
}

/// `LARP_GPU_DETILE`: unset or an off word, off; `check`, on with the
/// comparison; any on word, on. Read once.
pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let raw = std::env::var_os("LARP_GPU_DETILE");
        let check = raw.as_deref().is_some_and(|v| v.to_string_lossy().trim().eq_ignore_ascii_case("check"));
        let mode = if check {
            Mode::Check
        } else if larp_core::switch::on("LARP_GPU_DETILE") {
            Mode::On
        } else {
            Mode::Off
        };
        if mode != Mode::Off {
            tracing::info!(
                ?mode,
                arena_mb = ARENA_BYTES >> 20,
                "LARP_GPU_DETILE: streamed mip reads of 2D linear and S/D-tiled layouts are detiled on the card, one \
                 batched dispatch per submission; other layouts stay on the processor"
            );
        }
        mode
    })
}

pub(crate) fn on() -> bool {
    mode() != Mode::Off
}

/// The arena's size: the card-visible memory reads land in.
const ARENA_BYTES: u64 = 64 << 20;
/// Its allocation grain.
const GRAIN: u64 = 4 << 10;
/// The largest read put in it: one level set does not take it all.
const LARGEST: u64 = ARENA_BYTES / 4;

// ---------------------------------------------------------------------------
// The card side: arena, pipeline, clock.

struct Arena {
    /// Held for the run: the mapping and the address are its.
    _resource: ID3D12Resource,
    at: usize,
    va: u64,
    free: Ranges,
}

/// Free ranges of the arena, start to length, by [`GRAIN`].
struct Ranges(Mutex<BTreeMap<u64, u64>>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(Mutex::new(BTreeMap::from([(0, size)])))
    }

    fn take(&self, len: u64) -> Option<u64> {
        let need = len.max(1).next_multiple_of(GRAIN);
        let mut free = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (&start, &size) = free.iter().find(|&(_, &size)| size >= need)?;
        free.remove(&start);
        if size > need {
            free.insert(start + need, size - need);
        }
        Some(start)
    }

    fn give(&self, start: u64, len: u64) {
        let (mut start, mut size) = (start, len.max(1).next_multiple_of(GRAIN));
        let mut free = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((&a, &n)) = free.range(..start).next_back()
            && a + n == start
        {
            free.remove(&a);
            start = a;
            size += n;
        }
        if let Some(n) = free.remove(&(start + size)) {
            size += n;
        }
        free.insert(start, size);
    }
}

struct Pipe {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

impl Pipe {
    fn new(h: &host::Host) -> Option<Pipe> {
        let code = host::compile(SHADER, s!("main"), s!("cs_5_1"))
            .inspect_err(|e| tracing::warn!(error = %e, "LARP_GPU_DETILE: the detiling shader did not compile"))
            .ok()?;
        let root = host::root_signature_from_params(
            &h.device,
            &[
                host::root_param_constants(0, 4),
                host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_SRV, 0),
                host::root_param_descriptor(D3D12_ROOT_PARAMETER_TYPE_UAV, 0),
            ],
        )
        .ok()?;
        // SAFETY: the root signature and the code live through the call.
        let pso = unsafe {
            h.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            })
        }
        .inspect_err(|e| tracing::warn!(error = %e, "LARP_GPU_DETILE: no pipeline for the detiling shader"))
        .ok()?;
        Some(Pipe { root, pso })
    }
}

/// Submissions whose batch time can be in flight at once.
const SLOTS: u32 = 64;

/// Three timestamps per batch: before it, after it, after the send's copies.
struct Clock {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    values: usize,
    next: AtomicU64,
}

impl Clock {
    fn new(h: &host::Host) -> Option<Clock> {
        let mut heap: Option<ID3D12QueryHeap> = None;
        // SAFETY: plain object creation.
        unsafe {
            h.device
                .CreateQueryHeap(
                    &D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: SLOTS * 3, NodeMask: 0 },
                    &mut heap,
                )
                .ok()?;
        }
        let back = h.read_back_buffer(Pool::Diagnostics, u64::from(SLOTS) * 24)?;
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer, mapped for the run; read only for
        // slots whose submission finished.
        unsafe { back.Map(0, None, Some(&mut data)) }.ok()?;
        Some(Clock { heap: heap?, back, values: data as usize, next: AtomicU64::new(0) })
    }

    fn stamp(&self, list: &ID3D12GraphicsCommandList, slot: u32, which: u32) {
        // SAFETY: an open list; an index inside the heap.
        unsafe { list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, slot * 3 + which) };
    }

    fn resolve(&self, list: &ID3D12GraphicsCommandList, slot: u32) {
        // SAFETY: an open list; the slot's three stamps were ended in it;
        // the read-back buffer is in its copy-destination state.
        unsafe {
            list.ResolveQueryData(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, slot * 3, 3, &self.back, u64::from(slot) * 24)
        };
    }

    fn read(&self, slot: u32) -> [u64; 3] {
        // SAFETY: the mapped read-back buffer; the slot's submission finished.
        unsafe { std::ptr::read_volatile((self.values as *const [u64; 3]).add(slot as usize)) }
    }
}

struct Card {
    arena: Arena,
    pipe: Pipe,
    clock: Option<Clock>,
}

// SAFETY: D3D12 objects are free-threaded; the mappings are plain memory
// written and read by ranges the module hands out.
unsafe impl Send for Card {}
unsafe impl Sync for Card {}

static CARD: OnceLock<Option<Card>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);

fn card() -> Option<&'static Card> {
    if !on() {
        return None;
    }
    if let Some(card) = CARD.get() {
        return card.as_ref();
    }
    start();
    None
}

/// The arena, pipeline and clock are made once, on a thread of their own
/// (the shader's compile and a 64 MiB allocation stay off the title's
/// stream thread). Reads take the processor path until they are there.
fn start() {
    if STARTED.swap(true, Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new().name("larp gpu detile setup".into()).spawn(|| {
        let made = make();
        tracing::info!(ready = made.is_some(), arena_mb = ARENA_BYTES >> 20, "LARP_GPU_DETILE: card detiling set up");
        let _ = CARD.set(made);
    });
    if spawned.is_err() {
        STARTED.store(false, Relaxed);
    }
}

fn make() -> Option<Card> {
    let h = host::host()?;
    let pipe = Pipe::new(h)?;
    let (resource, at) = h.shared_buffer(Pool::Upload, ARENA_BYTES)?;
    if at.is_null() {
        return None;
    }
    host::name(&resource, || "gpu detile: streamed mip reads".to_owned());
    // SAFETY: a live buffer.
    let va = unsafe { resource.GetGPUVirtualAddress() };
    let clock = Clock::new(h);
    Some(Card {
        arena: Arena { _resource: resource, at: at as usize, va, free: Ranges::new(ARENA_BYTES) },
        pipe,
        clock,
    })
}

/// A range of the arena: given back when dropped (the read's `Memory`,
/// held until the card has read it).
pub(crate) struct Piece {
    offset: u64,
    len: u64,
}

impl Piece {
    /// Its byte offset in the arena.
    pub(crate) fn offset(&self) -> u64 {
        self.offset
    }
}

impl Drop for Piece {
    fn drop(&mut self) {
        if let Some(card) = CARD.get().and_then(Option::as_ref) {
            card.arena.free.give(self.offset, self.len);
        }
    }
}

/// `len` bytes of the arena for a read, not zeroed; none while it is not
/// set up, for a read past [`LARGEST`], or with no room.
pub(crate) fn take(len: usize) -> Option<(Piece, *mut u8)> {
    let card = card()?;
    let len = len as u64;
    if len == 0 || len > LARGEST {
        return None;
    }
    let offset = card.arena.free.take(len)?;
    Some((Piece { offset, len }, (card.arena.at + offset as usize) as *mut u8))
}

// ---------------------------------------------------------------------------
// Counts.

const READS_CARD: usize = 0;
const READS_LAYOUT: usize = 1;
const READS_NO_ROOM: usize = 2;
const PIECES_CARD: usize = 3;
const BYTES_CARD: usize = 4;
const PIECES_CPU: usize = 5;
const BYTES_CPU: usize = 6;
const TEXTURES_CARD: usize = 7;
const BATCHES: usize = 8;
const FALLBACKS: usize = 9;
const TICKS_BATCH: usize = 10;
const TICKS_COPIES: usize = 11;
const TIMED: usize = 12;
const CHECKED: usize = 13;
const DIFFERENT: usize = 14;
const BATCH_JOBS: usize = 15;
const COUNTS: usize = 16;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// A read of a mip handle's change with the switch on: put in the arena,
/// or left on the processor path because its layout is not one the shader
/// addresses (or the title reads it on the processor), or for want of
/// room.
pub(crate) fn read(supported: bool, placed: bool) {
    add(
        if placed {
            READS_CARD
        } else if supported {
            READS_NO_ROOM
        } else {
            READS_LAYOUT
        },
        1,
    );
}

/// A subresource of a read in the arena: detiled on the card, or on the
/// processor (no job describes it); its linear bytes.
pub(crate) fn piece(card: bool, bytes: u64) {
    if card {
        add(PIECES_CARD, 1);
        add(BYTES_CARD, bytes);
    } else {
        add(PIECES_CPU, 1);
        add(BYTES_CPU, bytes);
    }
}

/// Check mode: whether the next card job is also detiled on the processor.
pub(crate) fn sample() -> bool {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    mode() == Mode::Check
        && NEXT.fetch_add(1, Relaxed).is_multiple_of(4)
        && CHECKS_PENDING.load(Relaxed) < 64 << 20
}

static CHECKS_PENDING: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// Jobs.

/// Words of a job in the table.
const WORDS: usize = 16;
const FIRST: usize = 0;
const DPR: usize = 1;
const SRC: usize = 2;
const DST: usize = 3;
const PITCH: usize = 4;
const WIDTH: usize = 5;
const HEIGHT: usize = 6;
const ELOG2: usize = 7;
const MODE: usize = 8;
const STEP: usize = 9;
const SHIFTS: usize = 10;
const XMAP: usize = 11;
const YMAP: usize = 12;
const TAIL: usize = 13;
/// The job's threads.
const THREADS: usize = 14;
/// Source order: blocks a row covers.
const BX: usize = 15;
/// Job modes: linear rows; tiled, a thread per output dword (mip tails);
/// tiled, a thread per source dword of the blocks the mip covers, so the
/// reads over the bus are in the order the bytes lie.
const LINEAR: u32 = 0;
const TILED_BY_OUTPUT: u32 = 1;
const TILED_BY_SOURCE: u32 = 2;

/// A tiled mode's block in address bits: log2 of the block's width and
/// height in elements, and for each coordinate bit inside the block the
/// address bit it lands on (four bits each, low first).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bits {
    bw: u32,
    bh: u32,
    xmap: u32,
    ymap: u32,
}

fn spread(v: u32, map: u32, n: u32) -> u32 {
    (0..n).fold(0, |r, i| r | (((v >> i) & 1) << ((map >> (4 * i)) & 15)))
}

/// The inverse: the coordinate whose bits `map` puts in address `a`.
fn gather(a: u32, map: u32, n: u32) -> u32 {
    (0..n).fold(0, |r, i| r | (((a >> ((map >> (4 * i)) & 15)) & 1) << i))
}

/// The thin non-XOR tiled modes.
const TILED: [Swizzle; 6] =
    [Swizzle::SW_256B_S, Swizzle::SW_256B_D, Swizzle::SW_4KB_S, Swizzle::SW_4KB_D, Swizzle::SW_64KB_S, Swizzle::SW_64KB_D];

/// The bits of `swizzle` for elements of `unit` bytes, as the layout
/// library addresses them (`Layout::offset` of a probe texture), each
/// checked against every coordinate of a block. Made once.
fn bits(swizzle: Swizzle, unit: u32) -> Option<Bits> {
    static TABLE: OnceLock<Vec<((u32, u32), Option<Bits>)>> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        TILED
            .iter()
            .flat_map(|&s| [1u32, 2, 4, 8, 16].map(move |u| (s, u)))
            .map(|(s, u)| ((s.0, u), derive(s, u)))
            .collect()
    });
    table.iter().find(|(k, _)| *k == (swizzle.0, unit)).and_then(|(_, b)| *b)
}

fn derive(swizzle: Swizzle, unit: u32) -> Option<Bits> {
    let probe = |width: u32, height: u32| {
        Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width,
            height,
            depth: 1,
            mips: 1,
            element_bytes: unit,
            block: 1,
            samples: 1,
            swizzle,
        })
        .ok()
    };
    let [bw, bh, _] = probe(256, 256)?.block;
    if !bw.is_power_of_two() || !bh.is_power_of_two() || bw > 256 || bh > 256 {
        return None;
    }
    // Whole blocks, none in a tail: the offsets inside one block.
    let l = probe(bw * 4, bh * 4)?;
    if l.mips.first()?.tail.is_some() || l.block[..2] != [bw, bh] {
        return None;
    }
    let at = |x: u32, y: u32| l.offset(0, x, y, 0).ok();
    let origin = at(0, 0)?;
    let ax: Vec<u32> = (0..bw).map(|x| at(x, 0).map(|v| (v - origin) as u32)).collect::<Option<_>>()?;
    let ay: Vec<u32> = (0..bh).map(|y| at(0, y).map(|v| (v - origin) as u32)).collect::<Option<_>>()?;
    let map = |axis: &[u32]| -> Option<u32> {
        let n = axis.len().trailing_zeros();
        let mut map = 0;
        for i in 0..n {
            let v = axis[1 << i];
            if !v.is_power_of_two() || v.trailing_zeros() > 15 {
                return None;
            }
            map |= v.trailing_zeros() << (4 * i);
        }
        Some(map)
    };
    let b = Bits { bw: bw.trailing_zeros(), bh: bh.trailing_zeros(), xmap: map(&ax)?, ymap: map(&ay)? };
    let exact = (0..bw).all(|x| spread(x, b.xmap, b.bw) == ax[x as usize])
        && (0..bh).all(|y| spread(y, b.ymap, b.bh) == ay[y as usize]);
    exact.then_some(b)
}

/// Whether the shader addresses `layout`: 2D, thin, one sample, linear
/// or a thin non-XOR tiled mode, elements of 1 to 16 bytes.
pub(crate) fn supported(layout: &Layout) -> bool {
    let d = &layout.desc;
    d.dimension == Dimension::Tex2d
        && !layout.thick
        && d.samples == 1
        && layout.addressable()
        && matches!(d.element_bytes, 1 | 2 | 4 | 8 | 16)
        && (d.swizzle == Swizzle::LINEAR || (TILED.contains(&d.swizzle) && bits(d.swizzle, d.element_bytes).is_some()))
}

/// The words of the job that detiles level `mip` of `layout` whose slice
/// starts `src` bytes into a read of `len` bytes held `base` bytes into
/// the arena, into rows `pitch` bytes apart (`rows` of them, depth
/// `depth`): none where the job cannot hold it exactly (then the
/// processor detiles it).
#[allow(clippy::too_many_arguments)]
pub(crate) fn describe(
    layout: &Layout,
    mip: u32,
    src: u64,
    len: u64,
    pitch: u32,
    rows: u32,
    depth: u32,
    base: u64,
) -> Option<[u32; WORDS]> {
    let d = &layout.desc;
    if !supported(layout) || depth != 1 {
        return None;
    }
    let m = layout.mips.get(mip as usize)?;
    let unit = d.element_bytes;
    let row_bytes = u64::from(m.width) * u64::from(unit);
    if m.width == 0 || m.height == 0 || m.height > rows || row_bytes > u64::from(pitch) || !pitch.is_multiple_of(4) {
        return None;
    }
    // Elements are whole inside a word: 2-byte ones from an even place
    // (one that straddles two words is the processor's).
    if !(base + src).is_multiple_of(u64::from(unit.min(4))) {
        return None;
    }
    let mut w = [0u32; WORDS];
    w[DPR] = u32::try_from(row_bytes.div_ceil(4)).ok()?;
    w[PITCH] = pitch;
    w[WIDTH] = m.width;
    w[HEIGHT] = m.height;
    w[ELOG2] = unit.trailing_zeros();
    // One past the last byte the job reads, from `src`.
    let extent = if d.swizzle == Swizzle::LINEAR {
        if m.tail.is_some() || m.pitch < m.width {
            return None;
        }
        let step = u64::from(m.pitch) * u64::from(unit);
        w[MODE] = LINEAR;
        w[STEP] = u32::try_from(step).ok()?;
        w[THREADS] = w[DPR].checked_mul(m.height)?;
        u64::from(m.height - 1) * step + row_bytes
    } else {
        let b = bits(d.swizzle, unit)?;
        let [bw, bh, _] = layout.block;
        let blk = layout.alignment.trailing_zeros();
        if bw != 1 << b.bw
            || bh != 1 << b.bh
            || layout.alignment != 1 << blk
            || u64::from(bw) * u64::from(bh) * u64::from(unit) != layout.alignment
        {
            return None;
        }
        let (tx, ty) = match m.tail {
            Some(t) if t.z != 0 => return None,
            Some(t) => (t.x, t.y),
            None => (0, 0),
        };
        if tx > 0xFFFF || ty > 0xFFFF {
            return None;
        }
        let per_row = m.pitch >> b.bw;
        let last_x = (tx + m.width - 1) >> b.bw;
        let last_y = (ty + m.height - 1) >> b.bh;
        // A tail lies in one block; a mip's columns in its pitch.
        if (m.tail.is_some() && (last_x != 0 || last_y != 0)) || (m.tail.is_none() && last_x >= per_row) {
            return None;
        }
        w[STEP] = per_row;
        w[SHIFTS] = b.bw | b.bh << 8 | blk << 16;
        w[XMAP] = b.xmap;
        w[YMAP] = b.ymap;
        w[TAIL] = tx | ty << 16;
        // Source order where a dword of the source is whole elements of one
        // row, side by side (the address bits under 4 bytes are x's lowest:
        // every mode here), from a dword-aligned place; not in a tail, whose
        // block holds other levels too.
        let el = unit.trailing_zeros();
        let side_by_side = (0..2u32.saturating_sub(el)).all(|i| (b.xmap >> (4 * i)) & 15 == el + i);
        if m.tail.is_none() && side_by_side && (base + src).is_multiple_of(4) && blk >= 8 {
            w[MODE] = TILED_BY_SOURCE;
            w[BX] = last_x + 1;
            w[THREADS] = ((last_y + 1) * (last_x + 1)).checked_mul(1 << (blk - 2))?;
        } else {
            w[MODE] = TILED_BY_OUTPUT;
            w[THREADS] = w[DPR].checked_mul(m.height)?;
        }
        ((u64::from(last_y) * u64::from(per_row) + u64::from(last_x)) << blk) + layout.alignment
    };
    if src.checked_add(extent)? > len {
        return None;
    }
    w[SRC] = u32::try_from(base + src).ok()?;
    Some(w)
}

/// What the processor's detiling of a sampled job wrote (check mode).
pub(crate) struct Expected {
    bytes: Vec<u8>,
    what: String,
}

/// One subresource for the card: its texture's subresource, its rows'
/// footprint (the offset from its op's span), and its words.
pub(crate) struct Job {
    pub(crate) sub: u32,
    pub(crate) footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    words: [u32; WORDS],
    expected: Option<Arc<Expected>>,
}

impl Job {
    pub(crate) fn new(
        sub: u32,
        footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
        words: [u32; WORDS],
        expected: Option<(Vec<u8>, String)>,
    ) -> Job {
        let expected = expected.map(|(bytes, what)| {
            CHECKS_PENDING.fetch_add(bytes.len() as u64, Relaxed);
            Arc::new(Expected { bytes, what })
        });
        Job { sub, footprint, words, expected }
    }

    /// The bytes its rows take in the span: the last row unpadded.
    fn extent(&self) -> u64 {
        u64::from(self.words[HEIGHT] - 1) * u64::from(self.words[PITCH]) + u64::from(self.words[DPR]) * 4
    }
}

impl Drop for Expected {
    fn drop(&mut self) {
        CHECKS_PENDING.fetch_sub(self.bytes.len() as u64, Relaxed);
    }
}

fn row_at(w: &[u32; WORDS], row: u32) -> u32 {
    if w[MODE] == LINEAR {
        return w[SRC] + row * w[STEP];
    }
    let (bh, blk) = ((w[SHIFTS] >> 8) & 255, (w[SHIFTS] >> 16) & 255);
    let y = row + (w[TAIL] >> 16);
    w[SRC] + (((y >> bh) * w[STEP]) << blk) + spread(y & ((1 << bh) - 1), w[YMAP], bh)
}

fn column_at(w: &[u32; WORDS], x: u32) -> u32 {
    if w[MODE] == LINEAR {
        return x << w[ELOG2];
    }
    let (bw, blk) = (w[SHIFTS] & 255, (w[SHIFTS] >> 16) & 255);
    let x = x + (w[TAIL] & 0xFFFF);
    ((x >> bw) << blk) + spread(x & ((1 << bw) - 1), w[XMAP], bw)
}

/// The shader's work for one job on the processor: `src` the arena (or
/// what stands for it), `out` the span its DST is from. For the send's
/// fallback (no scratch buffer) and the tests, which hold it to
/// `Layout::detile`.
fn run_on_cpu(w: &[u32; WORDS], src: &[u8], out: &mut [u8]) -> Option<()> {
    let el = w[ELOG2];
    let load = |at: u32| -> Option<u32> {
        let at = at as usize;
        Some(u32::from_le_bytes(src.get(at..at + 4)?.try_into().ok()?))
    };
    if w[MODE] == TILED_BY_SOURCE {
        let (bw, bh, blk) = (w[SHIFTS] & 255, (w[SHIFTS] >> 8) & 255, (w[SHIFTS] >> 16) & 255);
        let shift = blk - 2;
        for n in 0..w[THREADS] {
            let block = n >> shift;
            let within = (n & ((1 << shift) - 1)) * 4;
            let by = block / w[BX];
            let bx = block - by * w[BX];
            let x = (bx << bw) + gather(within, w[XMAP], bw);
            let y = (by << bh) + gather(within, w[YMAP], bh);
            if x < w[WIDTH] && y < w[HEIGHT] {
                let k = if el >= 2 { within & ((1 << el) - 1) } else { 0 };
                let value = load(w[SRC] + ((by * w[STEP] + bx) << blk) + within)?;
                let at = (w[DST] + y * w[PITCH] + (x << el) + k) as usize;
                out.get_mut(at..at + 4)?.copy_from_slice(&value.to_le_bytes());
            }
        }
        return Some(());
    }
    for row in 0..w[HEIGHT] {
        let row_src = row_at(w, row);
        for col in 0..w[DPR] {
            let byte = col * 4;
            let value = if el >= 2 {
                let x = byte >> el;
                load(row_src + column_at(w, x) + (byte & ((1 << el) - 1)))?
            } else {
                let bits = 8 << el;
                let mut v = 0u32;
                for j in 0..(4 >> el) {
                    let x = (byte >> el) + j;
                    if x < w[WIDTH] {
                        let at = row_src + column_at(w, x);
                        let word = load(at & !3).or_else(|| {
                            // The last bytes of the source: no whole word past them.
                            let i = (at & !3) as usize;
                            let mut b = [0u8; 4];
                            for (k, d) in b.iter_mut().enumerate() {
                                *d = src.get(i + k).copied().unwrap_or(0);
                            }
                            Some(u32::from_le_bytes(b))
                        })?;
                        v |= ((word >> ((at & 3) * 8)) & ((1 << bits) - 1)) << (j * bits);
                    }
                }
                v
            };
            let at = (w[DST] + row * w[PITCH] + byte) as usize;
            out.get_mut(at..at + 4)?.copy_from_slice(&value.to_le_bytes());
        }
    }
    Some(())
}

// ---------------------------------------------------------------------------
// The batch.

/// Card scratch buffers: the table at the head, the spans after it.
struct Scratch {
    resource: Option<ID3D12Resource>,
    va: u64,
    cap: u64,
}

static SPARE: Mutex<Vec<(ID3D12Resource, u64, u64)>> = Mutex::new(Vec::new());
/// Spares kept for the next submissions (one is in use per submission in
/// flight); one past [`SPARE_MOST`] bytes (a loading burst's) is let go.
const SPARES: usize = 3;
const SPARE_MOST: u64 = 32 << 20;

impl Scratch {
    fn take(need: u64) -> Option<Scratch> {
        {
            let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(i) = spare.iter().enumerate().filter(|(_, s)| s.1 >= need).min_by_key(|(_, s)| s.1).map(|(i, _)| i)
            {
                let (resource, cap, va) = spare.swap_remove(i);
                return Some(Scratch { resource: Some(resource), va, cap });
            }
        }
        let cap = need.next_power_of_two().max(4 << 20);
        let resource = host::host()?.uav_buffer(Pool::Bind, cap)?;
        host::name(&resource, || format!("gpu detile: scratch of {} MiB", cap >> 20));
        // SAFETY: a live buffer.
        let va = unsafe { resource.GetGPUVirtualAddress() };
        Some(Scratch { resource: Some(resource), va, cap })
    }

    fn resource(&self) -> &ID3D12Resource {
        self.resource.as_ref().expect("scratch live until dropped")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let Some(resource) = self.resource.take() else { return };
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < SPARES && self.cap <= SPARE_MOST {
            spare.push((resource, self.cap, self.va));
        }
    }
}

/// One submission's card detiling: where each detile op's rows are, and
/// what must live until the submission has finished (retired with it).
pub(crate) struct Batch {
    sources: Vec<Option<(ID3D12Resource, u64)>>,
    scratch: Option<Scratch>,
    _keep: Vec<Arc<dyn std::any::Any + Send + Sync>>,
    _uploads: Vec<Arc<host::PooledUpload>>,
    slot: Option<u32>,
}

impl Batch {
    /// The buffer op `op`'s footprints are in, and their base in it.
    pub(crate) fn source(&self, op: usize) -> Option<(&ID3D12Resource, u64)> {
        self.sources.get(op)?.as_ref().map(|(r, at)| (r, *at))
    }

    /// At the end of the send's list, after its copies: the last
    /// timestamp and the resolve.
    pub(crate) fn finish(&self, list: &ID3D12GraphicsCommandList) {
        if let (Some(slot), Some(clock)) = (self.slot, CARD.get().and_then(Option::as_ref).and_then(|c| c.clock.as_ref())) {
            clock.stamp(list, slot, 2);
            clock.resolve(list, slot);
        }
    }
}

struct Timed {
    number: u64,
    slot: u32,
}

struct CheckRun {
    number: u64,
    back: ID3D12Resource,
    items: Vec<(u64, u32, u32, u32, Arc<Expected>)>,
}

static TIMED_RUNS: Mutex<VecDeque<Timed>> = Mutex::new(VecDeque::new());
static CHECK_RUNS: Mutex<VecDeque<CheckRun>> = Mutex::new(VecDeque::new());
static FREQUENCY: OnceLock<u64> = OnceLock::new();

/// Records the table copy, the barriers and the dispatch for `jobs`
/// words (with FIRST and DST set) whose threads number `threads`, into
/// `list`: `source` the arena's address, `scratch` holds the table at its
/// head from `table` (`table_at`, `table_len` bytes) on.
#[allow(clippy::too_many_arguments)]
fn encode(
    list: &ID3D12GraphicsCommandList,
    pipe: &Pipe,
    source: u64,
    scratch: &ID3D12Resource,
    scratch_va: u64,
    table: &ID3D12Resource,
    table_at: u64,
    table_len: u64,
    jobs: u32,
    threads: u32,
) {
    let groups = threads.div_ceil(64).max(1);
    let gx = groups.min(65535);
    let gy = groups.div_ceil(gx);
    let constants = [jobs, gx, threads, 0];
    // SAFETY: an open direct list; live buffers; the scratch buffer is in
    // the common state (a buffer decays there when its submission finished)
    // and promoted to copy destination by the copy.
    unsafe {
        list.CopyBufferRegion(scratch, 0, table, table_at, table_len);
        list.ResourceBarrier(&[host::transition(
            scratch,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )]);
        list.SetComputeRootSignature(&pipe.root);
        list.SetPipelineState(&pipe.pso);
        list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
        list.SetComputeRootShaderResourceView(1, source);
        list.SetComputeRootUnorderedAccessView(2, scratch_va);
        list.Dispatch(gx, gy, 1);
        list.ResourceBarrier(&[host::transition(
            scratch,
            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
    }
}

/// The table of `jobs` (op base, job) with FIRST and DST set: its words and
/// the threads.
fn table<'a>(jobs: impl Iterator<Item = (u64, &'a Job)>) -> Option<(Vec<u32>, u32)> {
    let mut words = Vec::new();
    let mut threads = 0u64;
    for (base, j) in jobs {
        let mut w = j.words;
        w[FIRST] = u32::try_from(threads).ok()?;
        w[DST] = u32::try_from(base + j.footprint.Offset).ok()?;
        threads += u64::from(w[THREADS]);
        words.extend_from_slice(&w);
    }
    Some((words, u32::try_from(threads).ok()?))
}

/// Submission `number`'s mip send, its list open: every detile op of
/// `ops` in one batch, ahead of the copies. None with no detile op.
pub(crate) fn record(
    list: &ID3D12GraphicsCommandList,
    ops: &[super::Op],
    number: u64,
    frequency: impl FnOnce() -> u64,
) -> Option<Batch> {
    use super::Op;
    if !on() {
        return None;
    }
    let detiles: Vec<usize> =
        ops.iter().enumerate().filter(|(_, op)| matches!(op, Op::Detile { .. })).map(|(i, _)| i).collect();
    if detiles.is_empty() {
        return None;
    }
    let _zone = larp_tracy::zone!("mips: card detile batch");
    let card = CARD.get().and_then(Option::as_ref)?;
    let mut batch = Batch { sources: vec![None; ops.len()], scratch: None, _keep: Vec::new(), _uploads: Vec::new(), slot: None };
    let jobs: usize = detiles.iter().map(|&i| if let Op::Detile { jobs, .. } = &ops[i] { jobs.len() } else { 0 }).sum();
    let table_len = (jobs * WORDS * 4) as u64;
    let mut bases = Vec::with_capacity(detiles.len());
    let mut total = table_len.next_multiple_of(512);
    for &i in &detiles {
        if let Op::Detile { span, keep, .. } = &ops[i] {
            bases.push(total);
            total = (total + span).next_multiple_of(512);
            batch._keep.push(keep.clone());
        }
    }
    let all = || {
        detiles.iter().zip(&bases).flat_map(|(&i, &base)| match &ops[i] {
            Op::Detile { jobs, .. } => jobs.iter().map(move |j| (base, j)).collect::<Vec<_>>(),
            _ => Vec::new(),
        })
    };
    let made = (|| {
        let (words, threads) = table(all())?;
        let scratch = Scratch::take(total)?;
        let (upload, at, data) = crate::texevents::upload_memory(table_len)?;
        // SAFETY: upload memory of `table_len` bytes, ours.
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), data.cast::<u32>(), words.len()) };
        Some((threads, scratch, upload, at))
    })();
    let Some((threads, scratch, upload, at)) = made else {
        // No scratch buffer or upload memory: the processor does the
        // jobs now, into upload memory, by the shader's own arithmetic.
        add(FALLBACKS, detiles.len() as u64);
        // SAFETY: the arena's mapping, whole; its bytes these ops name
        // are settled (held by the ops).
        let arena = unsafe { std::slice::from_raw_parts(card.arena.at as *const u8, ARENA_BYTES as usize) };
        for &i in &detiles {
            let Op::Detile { jobs, span, .. } = &ops[i] else { continue };
            let Some((upload, at, data)) = crate::texevents::upload_memory(*span) else { continue };
            // SAFETY: upload memory of `span` bytes, ours.
            let out = unsafe { std::slice::from_raw_parts_mut(data, *span as usize) };
            let ok = jobs.iter().all(|j| {
                let mut w = j.words;
                w[DST] = j.footprint.Offset as u32;
                run_on_cpu(&w, arena, out).is_some()
            });
            if ok {
                batch.sources[i] = Some((upload.resource().clone(), at));
            }
            batch._uploads.push(upload);
        }
        return Some(batch);
    };
    let _ = FREQUENCY.get_or_init(frequency);
    let slot = card.clock.as_ref().and_then(|clock| {
        let pending = TIMED_RUNS.lock().unwrap_or_else(|e| e.into_inner()).len();
        (pending < SLOTS as usize).then(|| (clock.next.fetch_add(1, Relaxed) % u64::from(SLOTS)) as u32)
    });
    if let (Some(slot), Some(clock)) = (slot, &card.clock) {
        clock.stamp(list, slot, 0);
    }
    encode(
        list,
        &card.pipe,
        card.arena.va,
        scratch.resource(),
        scratch.va,
        upload.resource(),
        at,
        table_len,
        jobs as u32,
        threads,
    );
    if let (Some(slot), Some(clock)) = (slot, &card.clock) {
        clock.stamp(list, slot, 1);
        TIMED_RUNS.lock().unwrap_or_else(|e| e.into_inner()).push_back(Timed { number, slot });
        batch.slot = Some(slot);
    }
    // Check mode: the sampled jobs' rows, read back behind the batch.
    let sampled: Vec<(u64, &Job)> = all().filter(|(_, j)| j.expected.is_some()).collect();
    if !sampled.is_empty() {
        let sizes: u64 = sampled.iter().map(|(_, j)| j.extent().next_multiple_of(256)).sum();
        if let Some(back) = host::host().and_then(|h| h.read_back_buffer(Pool::ReadBack, sizes)) {
            let mut items = Vec::with_capacity(sampled.len());
            let mut at_back = 0u64;
            for (base, j) in sampled {
                let n = j.extent();
                // SAFETY: an open list; the scratch buffer in the copy-source
                // state, the read-back buffer in copy destination.
                unsafe { list.CopyBufferRegion(&back, at_back, scratch.resource(), base + j.footprint.Offset, n) };
                let e = j.expected.clone().expect("sampled");
                items.push((at_back, j.words[HEIGHT], j.words[PITCH], j.words[WIDTH] << j.words[ELOG2], e));
                at_back += n.next_multiple_of(256);
            }
            CHECK_RUNS.lock().unwrap_or_else(|e| e.into_inner()).push_back(CheckRun { number, back, items });
        }
    }
    for (k, &i) in detiles.iter().enumerate() {
        batch.sources[i] = Some((scratch.resource().clone(), bases[k]));
    }
    batch.scratch = Some(scratch);
    batch._uploads.push(upload);
    add(BATCHES, 1);
    add(BATCH_JOBS, jobs as u64);
    add(TEXTURES_CARD, detiles.len() as u64);
    Some(batch)
}

/// Once a submission (`super::submission`): the times and checks of
/// finished submissions, and the line every 5 s.
pub(crate) fn tick() {
    if !on() {
        return;
    }
    let finished = host::finished();
    if let Some(clock) = CARD.get().and_then(Option::as_ref).and_then(|c| c.clock.as_ref()) {
        let mut runs = TIMED_RUNS.lock().unwrap_or_else(|e| e.into_inner());
        while runs.front().is_some_and(|r| r.number <= finished) {
            let Some(r) = runs.pop_front() else { break };
            let [a, b, c] = clock.read(r.slot);
            if a <= b && b <= c && c - a < 1 << 40 {
                add(TICKS_BATCH, b - a);
                add(TICKS_COPIES, c - b);
                add(TIMED, 1);
            }
        }
    }
    land_checks(finished);
    static LAST: Mutex<Option<(u64, u64, [u64; COUNTS])>> = Mutex::new(None);
    let now = host::now_ms();
    let frame = crate::frame::current();
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let counts: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].load(Relaxed));
    let Some((at, frame0, before)) = *last else {
        *last = Some((now, frame, counts));
        return;
    };
    if now.saturating_sub(at) < 5000 {
        return;
    }
    *last = Some((now, frame, counts));
    drop(last);
    let d: [u64; COUNTS] = std::array::from_fn(|i| counts[i].saturating_sub(before[i]));
    let frames = frame.saturating_sub(frame0).max(1) as f64;
    let ms = |ticks: u64| ticks as f64 * 1e3 / *FREQUENCY.get().unwrap_or(&1).max(&1) as f64 / frames;
    let cpu_reads = d[READS_LAYOUT] + d[READS_NO_ROOM];
    tracing::info!(
        frames = frames as u64,
        batch_ms_per_frame = format_args!("{:.4}", ms(d[TICKS_BATCH])),
        copies_after_ms_per_frame = format_args!("{:.4}", ms(d[TICKS_COPIES])),
        batches = d[BATCHES],
        timed = d[TIMED],
        textures_per_frame = format_args!("{:.2}", d[TEXTURES_CARD] as f64 / frames),
        subresources_per_frame = format_args!("{:.2}", d[PIECES_CARD] as f64 / frames),
        mb_per_frame = format_args!("{:.3}", d[BYTES_CARD] as f64 / frames / 1048576.0),
        jobs_per_batch = format_args!("{:.1}", d[BATCH_JOBS] as f64 / d[BATCHES].max(1) as f64),
        processor_reads_per_frame = format_args!("{:.2}", cpu_reads as f64 / frames),
        processor_reads_layout = d[READS_LAYOUT],
        processor_reads_no_room = d[READS_NO_ROOM],
        processor_subresources_in_arena = d[PIECES_CPU],
        processor_mb_in_arena = format_args!("{:.3}", d[BYTES_CPU] as f64 / 1048576.0),
        send_fallbacks = d[FALLBACKS],
        checked = d[CHECKED],
        different = d[DIFFERENT],
        checked_total = counts[CHECKED],
        different_total = counts[DIFFERENT],
        "LARP_GPU_DETILE: card detiling (per frame over the last 5 s)"
    );
}

const DIFFERENCES_SAID: u64 = 8;

fn land_checks(finished: u64) {
    let mut runs = CHECK_RUNS.lock().unwrap_or_else(|e| e.into_inner());
    while runs.front().is_some_and(|r| r.number <= finished) {
        let Some(run) = runs.pop_front() else { break };
        let mut data = std::ptr::null_mut();
        // SAFETY: a read-back buffer whose submission finished.
        if unsafe { run.back.Map(0, None, Some(&mut data)) }.is_err() {
            continue;
        }
        for (at, rows, pitch, row_bytes, e) in &run.items {
            add(CHECKED, 1);
            let mut first = None;
            for row in 0..*rows as usize {
                let (p, n) = (*pitch as usize, *row_bytes as usize);
                // SAFETY: the read-back buffer holds this item's rows.
                let got = unsafe { std::slice::from_raw_parts(data.cast::<u8>().add(*at as usize + row * p), n) };
                let want = &e.bytes[row * p..row * p + n];
                if let Some(col) = got.iter().zip(want).position(|(a, b)| a != b) {
                    first = Some((row, col, got[col], want[col]));
                    break;
                }
            }
            if let Some((row, col, got, want)) = first {
                let n = COUNT[DIFFERENT].fetch_add(1, Relaxed);
                if n < DIFFERENCES_SAID {
                    tracing::warn!(
                        what = %e.what,
                        row,
                        byte = col,
                        card = got,
                        processor = want,
                        "LARP_GPU_DETILE check: the card's detiling differs from the processor's"
                    );
                }
            }
        }
        // SAFETY: mapped above.
        unsafe { run.back.Unmap(0, Some(&D3D12_RANGE::default())) };
    }
}

/// The jobs' threads in turn (a thread finds its job by a binary search of
/// the table, 16 words a job by first thread, at the head of the output
/// buffer): mode 2 a thread per source dword (bus reads in order), modes 0
/// and 1 a thread per output dword, a job's rows `DPR` dwords wide.
const SHADER: &str = r#"
cbuffer Batch : register(b0) { uint Jobs; uint GroupsX; uint Threads; uint Unused; };
ByteAddressBuffer Source : register(t0);
RWByteAddressBuffer Output : register(u0);

uint Spread(uint v, uint map, uint bits) {
    uint r = 0u;
    [loop] for (uint i = 0u; i < bits; i++) {
        r |= ((v >> i) & 1u) << ((map >> (4u * i)) & 15u);
    }
    return r;
}

uint Gather(uint a, uint map, uint bits) {
    uint r = 0u;
    [loop] for (uint i = 0u; i < bits; i++) {
        r |= ((a >> ((map >> (4u * i)) & 15u)) & 1u) << i;
    }
    return r;
}

uint Column(uint4 b, uint4 c, uint4 d, uint x) {
    if (c.x == 0u) return x << b.w;
    uint bw = c.z & 255u;
    uint blk = (c.z >> 16) & 255u;
    x += d.y & 65535u;
    return ((x >> bw) << blk) + Spread(x & ((1u << bw) - 1u), c.w, bw);
}

[numthreads(64, 1, 1)]
void main(uint3 group : SV_GroupID, uint index : SV_GroupIndex) {
    uint t = (group.y * GroupsX + group.x) * 64u + index;
    if (t >= Threads) return;
    uint lo = 0u;
    uint hi = Jobs - 1u;
    [loop] while (lo < hi) {
        uint mid = (lo + hi + 1u) >> 1;
        if (Output.Load(mid * 64u) <= t) lo = mid; else hi = mid - 1u;
    }
    // a: first thread, dwords a row, source, destination
    // b: destination pitch, width, height, log2 element bytes
    // c: mode, step, shifts, x map; d: y map, tail, threads, blocks a row
    uint4 a = Output.Load4(lo * 64u);
    uint4 b = Output.Load4(lo * 64u + 16u);
    uint4 c = Output.Load4(lo * 64u + 32u);
    uint4 d = Output.Load4(lo * 64u + 48u);
    uint n = t - a.x;
    uint el = b.w;
    if (c.x == 2u) {
        // Source order: dword n of the blocks the mip covers.
        uint bw = c.z & 255u;
        uint bhs = (c.z >> 8) & 255u;
        uint blks = (c.z >> 16) & 255u;
        uint shift = blks - 2u;
        uint block = n >> shift;
        uint within = (n & ((1u << shift) - 1u)) * 4u;
        uint by = block / d.w;
        uint bx = block - by * d.w;
        uint x = (bx << bw) + Gather(within, c.w, bw);
        uint y = (by << bhs) + Gather(within, d.x, bhs);
        if (x < b.y && y < b.z) {
            uint k = (el >= 2u) ? (within & ((1u << el) - 1u)) : 0u;
            Output.Store(a.w + y * b.x + (x << el) + k, Source.Load(a.z + ((by * c.y + bx) << blks) + within));
        }
        return;
    }
    uint row = n / a.y;
    uint byte = (n - row * a.y) * 4u;
    uint rowAt;
    if (c.x == 0u) {
        rowAt = a.z + row * c.y;
    } else {
        uint bh = (c.z >> 8) & 255u;
        uint blk = (c.z >> 16) & 255u;
        uint y = row + (d.y >> 16);
        rowAt = a.z + (((y >> bh) * c.y) << blk) + Spread(y & ((1u << bh) - 1u), d.x, bh);
    }
    uint value = 0u;
    if (el >= 2u) {
        value = Source.Load(rowAt + Column(b, c, d, byte >> el) + (byte & ((1u << el) - 1u)));
    } else {
        uint per = 4u >> el;
        uint bits = 8u << el;
        [unroll] for (uint j = 0u; j < 4u; j++) {
            uint x = (byte >> el) + j;
            if (j < per && x < b.y) {
                uint s = rowAt + Column(b, c, d, x);
                uint w = Source.Load(s & ~3u);
                value |= ((w >> ((s & 3u) * 8u)) & ((1u << bits) - 1u)) << (j * bits);
            }
        }
    }
    Output.Store(a.w + row * b.x + byte, value);
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// (width, height, levels, unit, block, depth)
    const SHAPES: [(u32, u32, u32, u32, u32, u32); 9] = [
        (440, 257, 9, 4, 1, 1),
        (385, 259, 7, 1, 1, 1),
        (513, 384, 10, 2, 1, 1),
        (1024, 768, 11, 8, 4, 1),
        (1024, 1024, 11, 16, 4, 1),
        (985, 751, 8, 16, 4, 2),
        (64, 64, 7, 4, 1, 3),
        (17, 9, 5, 8, 1, 1),
        (2048, 512, 12, 1, 1, 1),
    ];

    const MODES: [Swizzle; 7] = [
        Swizzle::LINEAR,
        Swizzle::SW_256B_S,
        Swizzle::SW_256B_D,
        Swizzle::SW_4KB_S,
        Swizzle::SW_4KB_D,
        Swizzle::SW_64KB_S,
        Swizzle::SW_64KB_D,
    ];

    fn layout(shape: (u32, u32, u32, u32, u32, u32), swizzle: Swizzle) -> Option<Layout> {
        let (width, height, mips, element_bytes, block, depth) = shape;
        Layout::new(&Desc {
            dimension: Dimension::Tex2d,
            width,
            height,
            depth,
            mips,
            element_bytes,
            block,
            samples: 1,
            swizzle,
        })
        .ok()
    }

    fn tiled(n: usize, seed: usize) -> Vec<u8> {
        (0..n).map(|i| ((i * 31 + i / 29 + i / 527 + seed * 7) % 251) as u8).collect()
    }

    /// Every (mip, slice): its job (source from `base`) and the processor's
    /// detiling into rows of the job's pitch.
    fn pieces(l: &Layout, bytes: &[u8], base: u64) -> Vec<([u32; WORDS], Vec<u8>)> {
        let mut out = Vec::new();
        for slice in 0..l.slices {
            for (mip, m) in l.mips.iter().enumerate() {
                let pitch = (m.width * l.desc.element_bytes).next_multiple_of(256);
                let n = pitch as usize * m.height as usize;
                let mut want = vec![0u8; n];
                l.detile(bytes, mip as u32, slice, &mut want, pitch as usize, n).unwrap();
                let src = u64::from(slice) * l.slice_size + m.offset;
                let w = describe(l, mip as u32, src, l.size, pitch, m.height, 1, base)
                    .unwrap_or_else(|| panic!("{:?} mip {mip} slice {slice}: no job", l.desc));
                out.push((w, want));
            }
        }
        out
    }

    fn rows_equal(w: &[u32; WORDS], got: &[u8], want: &[u8]) -> Option<(u32, usize)> {
        let (pitch, n) = (w[PITCH] as usize, (w[WIDTH] << w[ELOG2]) as usize);
        (0..w[HEIGHT]).find_map(|row| {
            let r = row as usize * pitch;
            got[r..r + n].iter().zip(&want[r..r + n]).position(|(a, b)| a != b).map(|c| (row, c))
        })
    }

    #[test]
    fn every_mode_and_size_has_its_bits() {
        for s in TILED {
            for u in [1, 2, 4, 8, 16] {
                assert!(bits(s, u).is_some(), "{s:?} {u}");
            }
        }
        assert!(bits(Swizzle::SW_64KB_S_X, 4).is_none());
    }

    /// The job's arithmetic (as the shader does it) against
    /// `Layout::detile`, every mode, element size, shape, level and slice.
    #[test]
    fn jobs_match_layout_detile_on_the_processor() {
        let mut jobs = 0;
        for shape in SHAPES {
            for mode in MODES {
                let Some(l) = layout(shape, mode) else { continue };
                assert!(supported(&l), "{:?}", l.desc);
                let bytes = tiled(l.size as usize, jobs);
                for (w, want) in pieces(&l, &bytes, 0) {
                    let mut got = vec![0u8; want.len()];
                    run_on_cpu(&w, &bytes, &mut got).unwrap();
                    assert_eq!(rows_equal(&w, &got, &want), None, "{:?}", l.desc);
                    jobs += 1;
                }
            }
        }
        assert!(jobs > 500, "{jobs}");
    }

    #[test]
    fn unsupported_layouts_and_short_reads_have_no_job() {
        let l = layout((256, 256, 1, 4, 1, 1), Swizzle::SW_64KB_S).unwrap();
        assert!(describe(&l, 0, 0, l.size - 1, 1024, 256, 1, 0).is_none());
        assert!(describe(&l, 0, 0, l.size, 1020, 256, 1, 0).is_none());
        assert!(describe(&l, 0, 0, l.size, 1024, 255, 1, 0).is_none());
        assert!(describe(&l, 0, 0, l.size, 1024, 256, 1, 2).is_none());
        assert!(describe(&l, 0, 0, l.size, 1024, 256, 1, 4).is_some());
        let mut thick = Desc {
            dimension: Dimension::Tex3d,
            width: 64,
            height: 64,
            depth: 8,
            mips: 1,
            element_bytes: 4,
            block: 1,
            samples: 1,
            swizzle: Swizzle::SW_64KB_S,
        };
        if let Ok(l) = Layout::new(&thick) {
            assert!(!supported(&l));
        }
        thick.dimension = Dimension::Tex2d;
        thick.swizzle = Swizzle::SW_64KB_S_X;
        if let Ok(l) = Layout::new(&thick) {
            assert!(!supported(&l));
        }
    }

    #[test]
    fn arena_ranges_coalesce() {
        let a = Ranges::new(1 << 20);
        let x = a.take(5000).unwrap();
        let y = a.take(GRAIN).unwrap();
        let z = a.take(1).unwrap();
        assert_eq!((x, y, z), (0, 2 * GRAIN, 3 * GRAIN));
        assert!(a.take(1 << 20).is_none());
        a.give(y, GRAIN);
        a.give(x, 5000);
        a.give(z, 1);
        assert_eq!(*a.0.lock().unwrap(), BTreeMap::from([(0, 1 << 20)]));
        assert_eq!(a.take(1 << 20), Some(0));
    }

    /// The batch on the card against `Layout::detile`, byte for byte: one
    /// table, one dispatch over every job of every layout, as at a send.
    #[test]
    #[ignore = "needs a D3D12 device: the card's batch against Layout::detile"]
    fn card_batch_matches_layout_detile() {
        use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
        let h = host::host().expect("a D3D12 host");
        let pipe = Pipe::new(h).expect("the detiling pipeline");
        // Every layout's bytes in one source buffer, as reads in the arena.
        let mut layouts = Vec::new();
        let mut size = 0u64;
        for (k, shape) in SHAPES.into_iter().enumerate() {
            for mode in MODES {
                let Some(l) = layout(shape, mode) else { continue };
                let base = size;
                size = (size + l.size + 3).next_multiple_of(GRAIN);
                layouts.push((l, base, k));
            }
        }
        let (source, at) = h.shared_buffer(Pool::Upload, size).expect("source");
        let mut jobs = Vec::new();
        for (l, base, k) in &layouts {
            let bytes = tiled(l.size as usize, *k);
            // SAFETY: the mapped source buffer holds `size` bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at.add(*base as usize), bytes.len()) };
            for (w, want) in pieces(l, &bytes, *base) {
                let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                    Offset: 0,
                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT { RowPitch: w[PITCH], Depth: 1, ..Default::default() },
                };
                jobs.push((Job { sub: 0, footprint, words: w, expected: None }, want, format!("{:?}", l.desc)));
            }
        }
        // Each job's span, packed after the table.
        let table_len = (jobs.len() * WORDS * 4) as u64;
        let mut total = table_len.next_multiple_of(512);
        for (j, want, _) in &mut jobs {
            j.footprint.Offset = total;
            total = (total + want.len() as u64).next_multiple_of(512);
        }
        let (words, threads) = table(jobs.iter().map(|(j, _, _)| (0, j))).unwrap();
        let (upload, ptr) = h.upload_buffer(Pool::Upload, table_len).unwrap();
        // SAFETY: the mapped upload buffer holds the table.
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), ptr.cast::<u32>(), words.len()) };
        let scratch = h.uav_buffer(Pool::Bind, total).unwrap();
        let back = h.read_back_buffer(Pool::ReadBack, total).unwrap();
        // SAFETY: plain object creation and a list run on a queue of the
        // test's own, waited for.
        unsafe {
            let device = &h.device;
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .unwrap();
            let alloc: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).unwrap();
            encode(
                &list,
                &pipe,
                source.GetGPUVirtualAddress(),
                &scratch,
                scratch.GetGPUVirtualAddress(),
                &upload,
                0,
                table_len,
                jobs.len() as u32,
                threads,
            );
            list.CopyBufferRegion(&back, 0, &scratch, 0, total);
            list.Close().unwrap();
            let lists = [Some(windows::core::Interface::cast::<ID3D12CommandList>(&list).unwrap())];
            queue.ExecuteCommandLists(&lists);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            WaitForSingleObject(event, INFINITE);
            let _ = windows::Win32::Foundation::CloseHandle(event);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let got = std::slice::from_raw_parts(data.cast::<u8>(), total as usize);
            for (j, want, what) in &jobs {
                let at = j.footprint.Offset as usize;
                assert_eq!(rows_equal(&j.words, &got[at..at + want.len()], want), None, "{what}");
            }
            back.Unmap(0, None);
        }
        eprintln!("{} jobs over {} layouts, {threads} threads, {total} bytes: identical", jobs.len(), layouts.len());
    }
}
