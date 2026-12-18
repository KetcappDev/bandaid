//! Draws on the host GPU (decision 0007, step 3). A list keeps the state
//! the title sets for its draws (pipeline, descriptor heaps, root
//! arguments, vertex and index buffers, targets); each draw then brings the
//! host list up to date: the host pipeline and our root signature, the
//! user data the translated shaders read, the host copies of the buffers
//! and descriptors they read, and the states of the textures involved.
//! State the host keeps across draws (viewports, scissors, blend factor,
//! stencil reference, topology, targets) is set on the host list as the
//! title sets it.

use std::sync::atomic::{AtomicU64, Ordering};

use larp_shader::{ResourceType, RootType, UsedResource};

use crate::askwhy::{Ask, Who};
use crate::descriptor::View;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::This;
use crate::pipeline::host::HostPipeline;
use crate::tablefill::Described;

/// A root argument as the title set it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Root {
    #[default]
    None,
    /// A descriptor table's first descriptor (an address in a heap).
    Table(u64),
    Constants(Vec<u32>),
    /// A root view's GPU address, and the size the engine's setter stored
    /// for it right before the bind (`crate::rootsize`; 0: none).
    View(u64, u64),
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct VertexView {
    address: u64,
    size: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct IndexView {
    address: u64,
    size: u32,
    format: u32,
}

/// What a depth view does with its texture ([`depth_state`]): writes it
/// or only tests it, as the legacy state of each
/// (`crate::host::HostList::uses`).
const DEPTH_WRITE: u32 = 0x10;
const DEPTH_READ: u32 = 0x20;

thread_local! {
    /// While a stage's tables are walked (`State::bind`): whether that
    /// stage's shader can store to buffers (`Translated::stores`).
    static STORES: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
    /// The grid of pixels last read after a draw on this thread
    /// (`State::cells_after`): the host list, the target and the grid's
    /// first slot. The next draw there takes it as its "before".
    #[cfg(feature = "diagnostics")]
    static CELLS_READ: std::cell::Cell<(usize, usize, u64)> = const { std::cell::Cell::new((0, 0, 0)) };
    /// While a draw or dispatch is prepared (`State::bind`): the title
    /// textures its views move to unordered access, and those it reads
    /// through a view in another format that is a view of the texture
    /// itself (`crate::formatviews`).
    static CAST_USE: std::cell::RefCell<CastUse> = const {
        std::cell::RefCell::new(CastUse {
            written: Vec::new(),
            #[cfg(feature = "diagnostics")]
            read: Vec::new(),
            #[cfg(feature = "diagnostics")]
            both: false,
        })
    };
}

/// The pixel shaders of the title's decoration bake (the title:
/// `PS_BakeDecorations_*`), by the first 16 hex digits of their hash as the
/// frame listings print it. They draw into a 256x256 corner of 2048x2048
/// targets and name no texture in a table.
pub(crate) const BAKE_PIXEL_SHADERS: [&str; 12] = [
    // PS_BakeDecorations_*
    "c0a7fe77b1862e10",
    "0d1575a396dfe513",
    "b7cfd8dda91ebb6b",
    "280967ad158cee0b",
    // PS_DecorationBlend_* (one-time character decoration passes)
    "fcee612943c008e0",
    "d126bcae5d5d8d26",
    // One-time env BRDF / area light / hair phase LUT integration (e4d137db):
    // dropped once, these targets stay zeroed (black skin, crushed interiors).
    "a467d848ace5810d",
    "8992ac65c3b6b5eb",
    "f9b6e2728e0628b0",
    "1b86ffadd1d70850",
    "8919e24c5ce2816a",
    "2a0d503ba0532798",
];

// A buffer range a shader names through an unordered access view is given
// to shaders as written (snapshot before the submission, compare and write
// back after) only if that shader's code can store to buffers. The title
// binds buffers its shaders only read through such views, and every range
// declared costs a snapshot and a compare of its bytes: 3.97 GB a frame in
// 31 submissions, 0.49 s of snapshots and 0.28 s of comparing.

/// What the quad sample mask does to a draw ([`State::quad_class`]).
#[derive(Clone, Copy)]
enum Quad {
    /// Every pixel of the quad as the pipeline's own sample mask has it: drawn
    /// with the pipeline.
    Whole,
    /// Bit `(x & 1) | (y & 1) << 1` set: the pixel at window position (x, y)
    /// has a sample enabled; and whether a pixel has some of its samples but
    /// not all (drawn as if all were: the variant kills whole pixels).
    Pixels(u32, bool),
}

/// Diagnostics: the quad sample mask's counts ([`quad_report`]).
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
enum QuadN {
    /// Per frame: masks set, of them not all enabled, of those put back by a
    /// pipeline set before a draw used them, and of those a draw used (of
    /// several set before one draw, the last).
    Set,
    SetOther,
    ResetUnused,
    UsedSets,
    /// Per frame: draws with a mask other than their pipeline's, by the
    /// pixels of the quad it enables (none: drawn for what their first stage
    /// stores), then 1 to 4.
    Pixels0,
    Pixels1,
    Pixels2,
    Pixels3,
    Pixels4,
    /// Per frame: of those, drawn with the variant, drawn whole, and with a
    /// pixel of only some of its samples; draws not recorded (no pixel).
    Variant,
    Whole,
    Partial,
    Skipped,
    /// Since the start: pixel programs' variants translated, of programs the
    /// console depth-tests before they run, of those storing through views;
    /// variant pipelines made, of them given a pixel stage.
    Translated,
    TranslatedFirst,
    TranslatedFirstStores,
    Made,
    MadeStage,
}

#[cfg(feature = "diagnostics")]
static QUAD: [AtomicU64; 18] = [const { AtomicU64::new(0) }; 18];

#[cfg(feature = "diagnostics")]
fn quad_count(n: impl Into<usize>, by: u64) {
    QUAD[n.into()].fetch_add(by, Ordering::Relaxed);
}

#[cfg(feature = "diagnostics")]
impl From<QuadN> for usize {
    fn from(n: QuadN) -> usize {
        n as usize
    }
}

/// Diagnostics: a pixel program's quad mask variant was translated; whether the
/// console depth-tests the program before it runs, and whether it stores.
#[cfg(feature = "diagnostics")]
pub(crate) fn quad_variant_translated(first: bool, stores: bool) {
    quad_count(QuadN::Translated, 1);
    if first {
        quad_count(QuadN::TranslatedFirst, 1);
        if stores {
            quad_count(QuadN::TranslatedFirstStores, 1);
        }
    }
}

/// Diagnostics: a quad mask variant pipeline was made; whether it was given a
/// pixel stage.
#[cfg(feature = "diagnostics")]
pub(crate) fn quad_variant_made(stage: bool) {
    quad_count(QuadN::Made, 1);
    if stage {
        quad_count(QuadN::MadeStage, 1);
    }
}

/// Diagnostics: each distinct quad sample mask value, the first time it is set
/// (at most 1,024 of them).
#[cfg(feature = "diagnostics")]
fn quad_value_seen(mask: u64) {
    static SEEN: std::sync::Mutex<Option<crate::host::FastSet<u64>>> = std::sync::Mutex::new(None);
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let seen = seen.get_or_insert_with(Default::default);
    if seen.len() < 1024 && seen.insert(mask) {
        let fields = [0, 1, 2, 3].map(|i| format!("{:#06x}", (mask >> (16 * i)) & 0xffff));
        tracing::debug!(
            frame = crate::frame::current(),
            "quad sample mask: first set: {mask:#018x} (by pixel of the quad, x even y even, x odd y even, x even y \
             odd, x odd y odd: {})",
            fields.join(" ")
        );
    }
}

/// The quad sample mask lines (diagnostics), per frame and since the start.
#[cfg(feature = "diagnostics")]
fn quad_report(frames: f64) {
    use QuadN::*;
    let take = |n: QuadN| QUAD[n as usize].swap(0, Ordering::Relaxed) as f64 / frames;
    let [set, other, reset, used] = [Set, SetOther, ResetUnused, UsedSets].map(take);
    let [p0, p1, p2, p3, p4] = [Pixels0, Pixels1, Pixels2, Pixels3, Pixels4].map(take);
    let [variant, whole, partial, skipped] = [Variant, Whole, Partial, Skipped].map(take);
    let total = |n: QuadN| QUAD[n as usize].load(Ordering::Relaxed);
    tracing::debug!(
        "  quad sample mask, per frame: {set:.1} set ({other:.1} not all enabled, {used:.1} of those used by a draw, \
         {reset:.1} put back by a pipeline set before any draw used them); draws with a mask other than their \
         pipeline's: {:.1} by the pixels of the quad enabled: 1 {p1:.1}, 2 {p2:.1}, 3 {p3:.1}, 4 (fewer samples) \
         {p4:.1}, none {p0:.1} (drawn for their stores); {variant:.1} drawn with the variant, {whole:.1} drawn whole \
         (its variant not made yet, or none), {partial:.1} with a pixel of only some of its samples enabled (drawn as \
         all of them); {skipped:.1} draws not recorded (no pixel enabled); since the start: {} pixel programs' \
         variants translated ({} of programs the console depth-tests before they run, {} of those storing through \
         views, which the variant runs for pixels the depth test rejects), {} variant pipelines made ({} given a pixel \
         stage)",
        p0 + p1 + p2 + p3 + p4,
        total(Translated),
        total(TranslatedFirst),
        total(TranslatedFirstStores),
        total(Made),
        total(MadeStage),
    );
}

/// The indirect lines (diagnostics): root views inside list blocks, per
/// frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn window_report(frames: f64) {
    split_report(frames);
    quad_report(frames);
    let views = UPLOAD_VIEWS[0].swap(0, Ordering::Relaxed);
    let bytes = UPLOAD_VIEWS[1].swap(0, Ordering::Relaxed);
    if views > 0 {
        tracing::debug!(
            "  root views inside a block their list handed out (the list's allocation method): {:.1} a frame, {:.3} MB \
             a frame of blocks shown from the list's upload memory, no copy of title memory",
            views as f64 / frames,
            bytes as f64 / 1e6 / frames,
        );
    }
}

/// Diagnostics: an unordered access view a command binds, as
/// [`State::note_views`] tells them apart: title memory `[start, end)`, or a
/// texture by the title's resource (a placed one by its memory's address).
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewKey {
    Range(u64, u64),
    Texture(usize),
}

#[cfg(feature = "diagnostics")]
impl ViewKey {
    /// Whether the two name memory in common.
    fn meets(&self, other: &ViewKey) -> bool {
        match (self, other) {
            (ViewKey::Range(a, b), ViewKey::Range(c, d)) => a < d && c < b,
            (ViewKey::Texture(a), ViewKey::Texture(b)) => a == b,
            _ => false,
        }
    }
}

/// Diagnostics: a view bound in a host list: the title's barrier calls
/// ordering execute-indirect recorded into the list before its last bind,
/// and the barrier calls of any kind before its last bind by a command
/// that may store, if one did (`crate::barriers::epochs`).
#[cfg(feature = "diagnostics")]
struct Bound {
    key: ViewKey,
    ordering: u64,
    stored: Option<u64>,
}

/// Diagnostics: the unordered access views bound in one host list (its
/// number, [`HostList::id`]), whether an indirect execution of the title's
/// record was recorded into it, and the keys of the command in hand.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
struct Views {
    list: u64,
    bound: Vec<Bound>,
    indirect: bool,
    keys: Vec<ViewKey>,
}

#[cfg(feature = "diagnostics")]
impl crate::host::Reuse for Views {
    fn reuse(&mut self) {
        self.list = 0;
        self.bound.reuse();
        self.indirect = false;
        self.keys.reuse();
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires D3D12; two real shader-visible heaps, no title"]
fn every_rebound_stride_table_lives_until_the_list_is_released() {
    let list = crate::host::host().unwrap().new_list().unwrap();
    let heaps = [crate::descriptor::test_view_heap(), crate::descriptor::test_view_heap()];
    let mut state = Box::<State>::default();
    for heap in &heaps {
        state.set_heaps(&[std::ptr::from_ref(heap.as_ref()).cast()]);
        let host = heap.host().unwrap();
        assert_eq!(state.heap_buffers(&list), host.strides_gpu());
    }
    for heap in &heaps {
        assert!(list.kept_for_test(heap.host().unwrap().strides_buffer().unwrap()));
    }
    list.close();
    list.release();
    for heap in &heaps {
        assert!(!list.kept_for_test(heap.host().unwrap().strides_buffer().unwrap()));
    }
    let host_pointers: Vec<usize> = heaps
        .iter()
        .map(|heap| std::ptr::from_ref(heap.host().unwrap()) as usize)
        .collect();
    {
        let mut guard = HEAP_PICKS.lock().unwrap_or_else(|e| e.into_inner());
        let picks = guard.get_or_insert_with(Default::default);
        for &at in &host_pointers {
            picks.entry(at).or_insert_with(Picks::default);
        }
    }
    drop(heaps);
    let guard = HEAP_PICKS.lock().unwrap_or_else(|e| e.into_inner());
    for &at in &host_pointers {
        assert!(
            !guard.as_ref().is_some_and(|picks| picks.contains_key(&at)),
            "a destroyed heap's picks must go"
        );
    }
}

/// `LARP_DRAW_BYTE_VIEWS_CACHE`: per-list `byte_views` SRV cache + `own_table_cache`
/// Default ON; set `=0` to disable.
#[inline]
fn draw_byte_views_cache_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LARP_DRAW_BYTE_VIEWS_CACHE").ok().as_deref().map(str::trim),
            Some("0" | "false" | "off" | "no")
        )
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct KeepCache {
    list_id: u64,
    ptrs: [usize; 8],
}

impl KeepCache {
    #[inline]
    fn contains(&self, list_id: u64, ptr: usize) -> bool {
        if list_id == 0 || ptr == 0 || self.list_id != list_id {
            return false;
        }
        self.ptrs.contains(&ptr)
    }

    #[inline]
    fn record(&mut self, list_id: u64, ptr: usize) {
        if list_id == 0 || ptr == 0 {
            return;
        }
        if self.list_id != list_id {
            self.list_id = list_id;
            self.ptrs = [0; 8];
            self.ptrs[0] = ptr;
            return;
        }
        if self.ptrs.contains(&ptr) {
            return;
        }
        if let Some(slot) = self.ptrs.iter_mut().find(|p| **p == 0) {
            *slot = ptr;
        } else {
            self.ptrs.rotate_right(1);
            self.ptrs[0] = ptr;
        }
    }
}

#[inline]
pub(crate) fn promo_fast_use_at_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_PROMO_FAST_USE_AT")
            .ok()
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off"))
            .unwrap_or(true);
        tracing::info!("LARP_PROMO_FAST_USE_AT: {}", if on { "on" } else { "off" });
        on
    })
}

pub(crate) fn cs_canon_skip_zero_fill_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_CS_CANON_SKIP_ZERO_FILL")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PromoFastUseAt(bool);

impl Default for PromoFastUseAt {
    fn default() -> Self {
        Self(promo_fast_use_at_enabled())
    }
}

/// What one title list has set, and what its host list was last given.
#[derive(Default)]
pub(crate) struct State {
    hud_radar_group: u8,
    half_target: bool,
    null_flat_table: (u32, u64),
    promo_deltas: u32,
    promo_deltas_wide: [u32; 4],
    promo_kept: KeepCache,
    promo_fast_use_at: PromoFastUseAt,
    pipeline: usize,
    /// View heap, sampler heap.
    heaps: [usize; 2],
    graphics: Vec<Root>,
    compute: Vec<Root>,
    vertex: [VertexView; 32],
    index: IndexView,
    /// Bound render target and depth resources, for their host states.
    targets: Vec<usize>,
    depth: usize,
    /// The bound targets as one number, for the zones of the card's time
    /// (`crate::cardzones::mark`): another set, another zone.
    targets_key: u64,
    /// What the bound depth view needs of its texture ([`depth_state`]):
    /// `DEPTH_WRITE` or `DEPTH_READ`.
    depth_state: u32,
    /// The host list's last uses of its textures (`HostList::uses_key`)
    /// and the depth view's use when the targets were last noted as used:
    /// while both are the same they are not noted again
    /// ([`State::targets_used`]). Dropped whenever the targets are set.
    targets_noted: Option<((u64, u64), u32)>,
    /// The title's primitive topology (the host's may differ).
    topology: u32,
    /// What the title set that goes straight onto the host list, kept for
    /// the host list that continues this one after a cut ([`State::replay`]):
    /// whether a topology was set, the render target and depth handles, the
    /// viewports, the scissors, the blend factor and the stencil reference.
    topology_set: bool,
    target_handles: Vec<u64>,
    depth_handle: u64,
    targets_set: bool,
    /// The views those handles named when the title set the targets: what
    /// the host list is given when the targets are set on it again
    /// ([`State::set_again`]), whatever the title wrote into the
    /// descriptors since.
    target_views: Vec<crate::descriptor::RtvRecord>,
    depth_view: Option<crate::descriptor::RtvRecord>,
    viewports: Vec<D3D12_VIEWPORT>,
    scissors: Vec<RECT>,
    blend: Option<[f32; 4]>,
    stencil: Option<u32>,
    depth_bounds: Option<[f32; 2]>,
    /// The quad sample mask the title set since it last set a pipeline
    /// ([`State::set_quad_mask`]); none: the pipeline's own sample mask on all
    /// four pixels of the quad. A host list that continues this one after a
    /// cut needs nothing of it: every draw picks its pipeline and sets the
    /// mask's dword ([`State::quad_pipeline`]).
    quad_mask: Option<u64>,
    /// What the mask does to a draw with the host pipeline at this address
    /// ([`State::quad_class`]), until the title sets a mask or a pipeline.
    quad_classed: Option<(usize, Quad)>,
    /// The pixels of the quad the draw being bound enables, for its pixel
    /// stage's dword (`larp_shader::emit::USER_QUAD_MASK`).
    quad_bits: u32,
    /// Diagnostics: a quad sample mask not all enabled was set and no draw has
    /// used it yet.
    #[cfg(feature = "diagnostics")]
    quad_unused: bool,
    /// Diagnostics: the unordered access views bound in the host list
    /// ([`State::note_views`]).
    #[cfg(feature = "diagnostics")]
    views: Views,
    /// What the host list has: pipeline, depth bias, root signature, heaps.
    host_pipeline: usize,
    host_depth_bias: Option<[f32; 3]>,
    /// Graphics, compute.
    host_roots: [usize; 2],
    /// The root arguments the host list has under those root signatures.
    sent: Sent,
    host_heaps: [usize; 2],
    /// The host list ([`HostList::id`]) and the view heap's table (its GPU
    /// address) that [`State::heap_buffers`] and [`State::view_shifts`] last
    /// asked the list about: a bind of the same takes no lock of the list's.
    /// Cached `(list_id, heaps, gpu)` for `heap_buffers` ([0]) and `view_shifts` ([1]).
    heap_tables: [(u64, [usize; 2], u64); 2],
    /// The dynamic slots the list holds: title heap, first, count; given
    /// back when the list has run, is reset or released.
    dynamic: Vec<(usize, u32, u32)>,
    /// The host resources of the views made at single slots of the list's
    /// own that its tables' lists name (views not staged, unsigned twins):
    /// held until the list has run.
    held: Vec<HeldResource>,
    /// The state's place in the order of lists
    /// (`crate::descriptor::stage::Live`): live from its first bind of
    /// tables through lists until the list has run or is reset, so the
    /// staged slots its lists name stay what they show meanwhile, with
    /// nothing held for them.
    live: crate::descriptor::stage::Live,
    /// The staged slots the host list's tables named and made readable
    /// ([`Seen`]).
    seen: Seen,
    /// Root UAVs bound as one-view tables in this list: (title heap, title
    /// address; 0 for none, 0) → dynamic slot, and the host copy the slot
    /// shows: later draws of the list bring that one up to date, whatever
    /// copy the address would find by then (`shadow.rs` `tails`).
    root_uav_slots: crate::host::FastMap<(usize, u64, u64), RootSlot>,
    /// Graphics, compute: by root parameter, the view table the title bound
    /// there last, what describes it, and the list of a transient one
    /// ([`SlotTable`]).
    table_slots: [Vec<SlotTable>; 2],
    /// The lists of the title's persistent tables, by the table's index in
    /// its array (`crate::tablefill`): a persistent table is bound again
    /// at whatever slot with no fill, and its list stands while nothing
    /// wrote into it.
    persistent: crate::host::FastMap<u32, Box<Built>>,
    /// Recycled [`Built`] allocations for [`State::persistent`], capped so
    /// idle lists do not retain per-table scratch buffers indefinitely.
    built_pool: Vec<Box<Built>>,
    /// What stands in a list's place while [`State::stand`] has it: a list
    /// is taken out and put back by its pointer, at every bind of a table.
    lent: Option<Box<Built>>,
    /// `crate::port`: during the walk of an entry its table's fill found not plain: the bind's general
    /// path does not ask again whether it is ([`State::list_entry`]).
    asked_plain: bool,
    /// `crate::port`: room for a table's words between its fill and its slot ([`State::set_table`]).
    port_scratch: Vec<u32>,
    /// `LARP_FLAT_NATIVE`: the flat tables' places a native bind made, for the bind to take; in check
    /// mode the copies' words, for the walk to compare.
    flat_native: Vec<(u8, u64)>,
    /// `LARP_FLAT_NATIVE`: where a native bind found each table's words (slot, dword, length, how placed),
    /// the version, and whether the stage being bound was bound natively.
    native_lies: Vec<(u8, u32, u32, u8)>,
    native_version: u32,
    native_used: bool,
    flat_check: Vec<(u8, Vec<u32>, Vec<u32>, u8)>,
    /// Single dynamic slots the list took and has not used yet, and the
    /// title heap they are of.
    singles: (usize, Vec<u32>),
    /// The raw view of each scratch chunk that holds lists, by the title
    /// heap and the chunk's buffer: its dynamic slot; under chunk 0, the
    /// slot that reads zeros for null constant views
    /// ([`State::null_constants`]).
    list_views: crate::host::FastMap<(usize, usize), u32>,
    /// Per-list cache of single-slot SRV/UAV views created by [`State::view_entry`]
    /// for fed-heap `bytes` entries, keyed by `(heap_key, record_words, kind)`.
    byte_views: crate::host::FastMap<(usize, [u64; 4], u8), u32>,
    /// Per-list cache of single-table stage `Source::Own` scratch placements for
    /// standing tables whose stage strips shifts or must materialize byte views,
    /// keyed by `(built_chunk, built_offset, table_plan_ptr)` -> `(chunk, offset, len)`.
    own_cache_list: u64,
    own_table_cache: crate::host::FastMap<(usize, u64, usize), (usize, u64, usize)>,
    /// The list ran and its dynamic slots were given back.
    tables_gone: bool,
    transient_tables: Option<Box<TransientTables>>,
    transient_tables_v2: Option<Box<TransientTablesV2>>,
    /// The blocks the list handed out to the title (`list.rs`,
    /// `allocate_upload`) since its reset.
    upload_blocks: Vec<UploadBlock>,
    /// The host lists the recording was continued on (cuts at waits).
    part: u64,
    /// Vectors a bind fills and empties again ([`Scratch`]).
    scratch: Scratch,
    /// Host copies the list's draws found by address ([`Memo`]).
    memo: Memo,
    /// What the host list's vertex buffers and its index buffer were recorded
    /// from ([`InputKey`]); none: the next draw that reads them records them.
    input_vertex: Option<InputKey>,
    input_index: Option<InputKey>,
    /// The host copies those recordings named (whether the index buffer's,
    /// the copy, the address and bytes asked): a draw that records nothing
    /// again still notes its use of each ([`crate::shadow::Shadow::used_by`]).
    input_copies: Vec<(bool, std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
    /// Host-side vertex/index buffer views last emitted onto the active host
    /// command list, used to avoid redundant `IASetVertexBuffers` /
    /// `IASetIndexBuffer` calls when `input_vertex`/`input_index` invalidate
    /// while the resolved host GPU views are unchanged.
    host_input: HostInputViews,
    /// Draws and dispatches recorded on this list since the last flush into
    /// [`DRAWN`] / [`DISPATCHED`], avoiding a global atomic RMW per draw.
    local_drawn: u64,
    local_dispatched: u64,
    /// Monotonic generation bumped when `set_constants` actually changes values
    /// (graphics [0], compute [1]).
    consts_gen: [u64; 2],
    /// Fast-bind cache for consecutive draws/dispatches where pipeline, heaps,
    /// descriptor tables, and root views have not changed (graphics [0], compute [1]).
    bind_cache: [BindCache; 2],
    /// `LARP_BIND_LEAN=1`: the host list (its id) and the host pipelines it was told of and holds already:
    /// a pipeline change to one of them names it and keeps it and its root signature no more.
    pipes_told: (u64, crate::host::FastSet<usize>),
    /// `LARP_HOST_DEDUPE`: the render targets the host list has from our sends.
    fixed: HostFixed,
}

// 3,616 bytes with the fields of a root-view cache and the geometry ranges in the memo, and the host pipeline
// in each bind cache; the guard keeps the memo's big tables out of line, which they still are: 3,648.
const _: () = assert!(std::mem::size_of::<State>() <= 3648);

#[derive(Clone, Copy)]
struct HostInputViews {
    vertex: [D3D12_VERTEX_BUFFER_VIEW; 32],
    vertex_count: u8,
    index: Option<D3D12_INDEX_BUFFER_VIEW>,
}

impl Default for HostInputViews {
    fn default() -> Self {
        Self {
            vertex: [D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: 0,
                SizeInBytes: 0,
                StrideInBytes: 0,
            }; 32],
            vertex_count: 0,
            index: None,
        }
    }
}

impl HostInputViews {
    fn clear(&mut self) {
        self.vertex_count = 0;
        self.index = None;
    }
}

#[inline]
fn vertex_views_match(
    bound: &[D3D12_VERTEX_BUFFER_VIEW],
    bound_count: u8,
    next: &[D3D12_VERTEX_BUFFER_VIEW],
) -> bool {
    if next.len() > usize::from(bound_count) || next.len() > bound.len() {
        return false;
    }
    bound[..next.len()].iter().zip(next).all(|(a, b)| {
        a.BufferLocation == b.BufferLocation
            && a.SizeInBytes == b.SizeInBytes
            && a.StrideInBytes == b.StrideInBytes
    })
}

#[inline]
fn index_view_match(bound: Option<D3D12_INDEX_BUFFER_VIEW>, next: D3D12_INDEX_BUFFER_VIEW) -> bool {
    bound.is_some_and(|a| {
        a.BufferLocation == next.BufferLocation
            && a.SizeInBytes == next.SizeInBytes
            && a.Format == next.Format
    })
}

/// Minimal contiguous subslice `[first..end)` of `new` that differs from `old`,
/// or `0..new.len()` if lengths differ or `old` is `None`.
#[inline]
fn constant_span(old: Option<&[u32]>, new: &[u32]) -> std::ops::Range<usize> {
    let Some(old) = old.filter(|o| o.len() == new.len()) else {
        return 0..new.len();
    };
    let Some(first) = old.iter().zip(new).position(|(a, b)| a != b) else {
        return 0..0;
    };
    let tail = old[first + 1..]
        .iter()
        .rev()
        .zip(new[first + 1..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    first..new.len() - tail
}

#[derive(Default)]
struct BindCache {
    valid: bool,
    pso: usize,
    /// The host pipeline the bind was of (its address), compared only with `LARP_RESIDENT_PSO`: then two title
    /// pipelines can share one driver pipeline and one root signature and still bind their user data differently
    /// (`crate::pipeline::host` `shadow_pipeline`).
    host: usize,
    root: usize,
    heaps: [usize; 2],
    quad_bits: u32,
    list_id: u64,
    refresh_key: (u64, u64),
    texture_writes: u64,
    live_serial: u64,
    moved: u64,
    opened: u64,
    seq: u64,
    table_writes: u64,
    frame: u64,
    consts_gen: u64,
    stage_values: [Vec<u32>; 2],
}

fn fast_bind_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LARP_FAST_BIND").ok().as_deref().map(str::trim),
            Some("0" | "false" | "off" | "no")
        )
    })
}

/// What a recording of the vertex buffers or the index buffer on a host list
/// rests on, beside the title's own set calls (which empty the note): the
/// list and its refreshes ([`HostList::refresh_key`]: another host list has
/// nothing set, and after the list's refreshes were emptied each copy is
/// asked again), the count of changes and the frame the host copies were
/// found at (as [`Memo`] keeps its answers), and the pipeline's vertex slots
/// (0 for the index buffer).
type InputKey = ((u64, u64), u64, u64, u32);

/// The host resource of a view made at a single slot of a list's own
/// ([`State::held`]).
struct HeldResource(#[allow(dead_code)] ID3D12Resource);
// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for HeldResource {}

/// The repeat check found a skipped push of `what` (at `at`, under the
/// note `note`) missing: counted, the first 16 said.
#[cfg(feature = "diagnostics")]
fn repeat_differs(what: &str, at: u64, note: u64) {
    use crate::descriptor::host::drawstat;
    drawstat::add(drawstat::REPEAT_DIFFERENT, 1);
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Ordering::Relaxed) < 16 {
        tracing::warn!(
            at = format_args!("{at:#x}"),
            note,
            "bind path check: {what} was skipped as a repeat but its list does not have it (the first 16 are said)"
        );
    }
}

/// Who asks the bind path for a host copy by address, for the counts
/// (`drawstat::FINDS` + this, but for the last).
#[derive(Clone, Copy)]
enum Asker {
    Vertex,
    Index,
    RootCbv,
    ViewBias,
    Constants,
    Indirect,
    /// A buffer view of a table, resolved by `buffer_copy` (one or two
    /// finds).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    TableView,
    /// Counted apart (`drawstat::FIND_ROOT_SRV`).
    RootSrv,
}

impl Asker {
    #[cfg(feature = "diagnostics")]
    fn words(self) -> &'static str {
        match self {
            Asker::Vertex => "a vertex buffer",
            Asker::Index => "an index buffer",
            Asker::RootCbv => "a root constant view",
            Asker::RootSrv => "a root shader resource view",
            Asker::ViewBias => "a root view's bias",
            Asker::Constants => "a table's constant view",
            Asker::Indirect => "indirect arguments or count",
            Asker::TableView => "a table's buffer view",
        }
    }
}

/// Slots of a [`Memo`].
// (`LARP_DRAW_BORROW_FED`, off by default: `=1` turns it on.)
/// A kept answer already owns its Arc on this thread. Borrow the permanent
/// Arc only when it is the exact allocation selected by shadow::found. An
/// address in the fed heap alone says nothing about an inner buffer's owner.
/// This saves the memo's own reference only. Callers that retain the copy
/// still clone it.
enum MemoCopy {
    Fed(&'static std::sync::Arc<crate::shadow::Shadow>),
    Shared(std::sync::Arc<crate::shadow::Shadow>),
}

impl MemoCopy {
    #[track_caller]
    fn resolve(address: u64, len: u64) -> Option<Self> {
        static BORROW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let found = crate::shadow::found(address, len)?;
        if let crate::shadow::Found::Kept(copy) = &found
            && *BORROW.get_or_init(|| {
                let on = std::env::var("LARP_DRAW_BORROW_FED").is_ok_and(|v| v.trim() == "1");
                if on {
                    tracing::info!("draw: the fed heap's copy is borrowed in draw lists' memos (LARP_DRAW_BORROW_FED=1)");
                }
                on
            })
            && let Some(fed) = crate::heapfeed::copy_holding(address, len.max(1))
            && std::sync::Arc::ptr_eq(&**copy, fed)
        {
            return Some(Self::Fed(fed));
        }
        Some(Self::Shared(found.shared()))
    }

    fn as_arc(&self) -> &std::sync::Arc<crate::shadow::Shadow> {
        match self {
            Self::Fed(copy) => copy,
            Self::Shared(copy) => copy,
        }
    }
}

const MEMO_SLOTS: usize = 64;

// What a root view asked of the bind path is kept by, so that the same ask again in the same list
// takes the address found the first time (`Memo::prepared_root`, `LARP_ADDRESS_CACHE`).

/// How a root view reads its bytes: a shader resource view or a constant view, with the size the engine's setter
/// stored for it (0: none).
#[derive(Clone, Copy, PartialEq, Eq)]
enum RootRead {
    Shader(u64),
    Constant(u64),
}

/// What an answer of [`Memo::prepared_root`] stands on. Only the exact ask is reused: a shorter one can be owned
/// by an overlapping buffer even where the copy found before covers both. The host list and its refresh epoch
/// (`HostList::refresh_key`: a reset gives the list a new number, a title write recorded in it moves the epoch),
/// the count of changes (`crate::descriptor::stage::seq`: every change of what a find answers is told) and the
/// frame must all be as they were when the answer was found.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RootKey {
    refresh: (u64, u64),
    generation: u64,
    frame: u64,
    address: u64,
    read: RootRead,
}

/// An answer of [`Memo::prepared_root`]: the copy, the host address and the offset in its buffer, and what was
/// asked of the copy (its bytes and who asked), for the list's use noted again at a hit.
struct PreparedRoot {
    key: RootKey,
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    gpu: u64,
    offset: u64,
    len: u64,
    ask: Ask,
}

/// The host copies `crate::shadow::find` gave a list's draws, by (address,
/// length), one per slot by a hash of the two (a later answer takes the
/// slot); bytes of the fed heap are answered ahead of it ([`Memo::find`]). An answer stands while no change was told
/// (`crate::descriptor::stage::seq`: every change of what `find` answers
/// for an address is told, `crate::shadow`), in the frame it was given in.
/// Emptied when the count moves or the frame changes (at the next ask), and
/// when the list's tables are done or its state cleared: it holds copies no
/// longer than the list's own refreshes do, and never keeps a window of
/// memory outside buffers from being let go once its list has run
/// (`crate::shadow::let_go_idle` lets one go only when nothing else holds
/// it).
#[derive(Default)]
struct Memo {
    /// Streamed geometry's card ranges kept for this list (`LARP_NATIVE_ADDRESSES`; empty when it is off).
    /// (Boxed: the draw state's size is held under 3,584 bytes, the assertion after [`State`].)
    geometry: Box<crate::pieces::GeometryBindings>,
    /// Root views' answers (`LARP_ADDRESS_CACHE`; empty when it is off): [`Memo::prepared_root`].
    roots: Vec<Option<PreparedRoot>>,
    slots: Vec<Option<(u64, u64, MemoCopy)>>,
    /// Slots that hold an answer.
    filled: usize,
    /// The count of changes and the frame the answers were given at.
    seq: u64,
    frame: u64,
}

impl Memo {
    fn clear(&mut self) {
        // (Empty unless `LARP_ADDRESS_CACHE` is on: each answer's key would not match again anyway, and the
        // copies it holds are let go here as the slots' are.)
        if !self.roots.is_empty() {
            self.roots.clear();
        }
        if self.filled > 0 {
            self.slots.iter_mut().for_each(|s| *s = None);
            self.filled = 0;
        }
    }

    /// [`Memo::clear`], and the streamed geometry's ranges kept for the list let go too: the list's tables are
    /// done or its state cleared (the ranges stand on the list's number, so a later list would not take them; this
    /// lets go of the copies they hold).
    fn forget(&mut self) {
        self.clear();
        self.geometry.forget();
    }

    /// A root view asked again with nothing changed since its first ask takes the host address found then.
    ///
    /// `LARP_ADDRESS_CACHE=1` only (None otherwise, and for pieces' addresses, which have their own path). The
    /// first ask finds the copy and asks its refresh as [`root_view`] and [`State::root_srv`] do; an ask with the
    /// same [`RootKey`] (the same host list with no title write recorded since, no change told, the same frame,
    /// the same address and read) notes the list's use of the copy (`Shadow::used_by`: what is left of an ask
    /// the list made already, as the vertex and index buffers' recording does) and returns the same address and
    /// offset. The refresh the first ask made is in the list's refreshes for as long as the key stands, so the
    /// bytes the list reads are the same. None where the read does not fit the copy as the plain path needs it
    /// (a constant view off 256 bytes, a size past the copy's end): the caller's own path runs then.
    fn prepared_root(&mut self, list: &HostList, address: u64, read: RootRead) -> Option<(u64, u64)> {
        const SLOTS: usize = 16;
        if !crate::perf_flags::address_cache() || crate::pieces::holds(address, 1) {
            return None;
        }
        // Before the find: a change it does not see moves the count after.
        let key = RootKey {
            refresh: list.refresh_key(),
            generation: crate::descriptor::stage::seq(),
            frame: crate::frame::current(),
            address,
            read,
        };
        let hash = (address ^ (address >> 17)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let index = (hash >> 60) as usize;
        if let Some(Some(hit)) = self.roots.get(index)
            && hit.key == key
        {
            hit.shadow.used_by(list, address, hit.len, hit.ask);
            return Some((hit.gpu, hit.offset));
        }
        let who = match read {
            RootRead::Shader(_) => Asker::RootSrv,
            RootRead::Constant(_) => Asker::RootCbv,
        };
        let shadow = self.find(address, 1, who)?.clone();
        // (The offset in the buffer is as `buffer_offset` gives it and the address as `gpu` gives it, which is what
        // `State::root_srv` and `root_view` use.)
        let offset = shadow.offset_in(address)?;
        let gpu = shadow.gpu(address);
        let left = shadow.left(address);
        let (len, ask) = match read {
            RootRead::Shader(size) if size <= left => {
                let len = if size == 0 { left } else { size };
                let ask = if size == 0 { Ask::sizeless(Who::RootSrv) } else { Ask::sized(Who::RootSrvSized, size) };
                refresh_root_srv(list, &shadow, address, size, left);
                (len, ask)
            }
            RootRead::Constant(size) if gpu.is_multiple_of(256) && size <= left.min(65536) => {
                let len = left.min(65536);
                let ask = if size == 0 { Ask::sizeless(Who::RootCbv) } else { Ask::sized(Who::RootCbv, size) };
                shadow.refresh(list, address, len, ask);
                (len, ask)
            }
            _ => return None,
        };
        if self.roots.is_empty() {
            self.roots.resize_with(SLOTS, || None);
        }
        self.roots[index] = Some(PreparedRoot { key, shadow, gpu, offset, len, ask });
        Some((gpu, offset))
    }

    /// The copy `crate::shadow::find(address, len)` gives now: borrowed from
    /// this list's memo without cloning the `Arc`. Always resolves via
    /// `crate::shadow::find` so GPU-owned alias-pool buffers inside the
    /// fed-heap VA range are never shadowed by the fed-heap copy.
    #[track_caller]
    fn find(&mut self, address: u64, len: u64, asker: Asker) -> Option<&std::sync::Arc<crate::shadow::Shadow>> {
        #[cfg(feature = "diagnostics")]
        use crate::descriptor::host::drawstat;
        #[cfg(not(feature = "diagnostics"))]
        let _ = asker;
        // Before the find: a change it does not see moves the count after.
        // Buffer changes only with `LARP_BUFFER_SEQ_ISOLATE=1`.
        let seq = crate::descriptor::stage::buffer_seq();
        let frame = crate::frame::current();
        if seq != self.seq || frame != self.frame {
            self.clear();
            self.seq = seq;
            self.frame = frame;
        }
        if self.slots.is_empty() {
            self.slots.resize_with(MEMO_SLOTS, || None);
        }
        let h = (address ^ address >> 17 ^ len.rotate_left(29)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let i = (h >> 58) as usize % MEMO_SLOTS;
        if matches!(&self.slots[i], Some((a, l, _)) if *a == address && *l == len) {
            let Some((_, _, copy)) = &self.slots[i] else { unreachable!() };
            let shadow = copy.as_arc();
            #[cfg(feature = "diagnostics")]
            {
                drawstat::add(drawstat::RESOLVED_MEMO, 1);
                let fresh = crate::shadow::find(address, len);
                resolved_check::compare(
                    asker.words(),
                    "the draw state's memo",
                    address,
                    len,
                    self.seq,
                    None,
                    Some((shadow, address, len)),
                    fresh.as_ref().map(|f| (f, address, len)),
                );
            }
            shadow.used_again();
            return Some(shadow);
        }
        #[cfg(feature = "diagnostics")]
        drawstat::add(
            match asker {
                Asker::RootSrv => drawstat::FIND_ROOT_SRV,
                asker => drawstat::FINDS + asker as usize,
            },
            1,
        );
        let found = MemoCopy::resolve(address, len)?;
        if self.slots[i].is_none() {
            self.filled += 1;
        }
        self.slots[i] = Some((address, len, found));
        self.slots[i].as_ref().map(|(_, _, copy)| copy.as_arc())
    }
}

/// Diagnostics builds: every kept answer
/// used is compared with the one found now; differences counted, the first
/// few said.
#[cfg(feature = "diagnostics")]
mod resolved_check {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

    use crate::descriptor::host::drawstat;
    use crate::shadow::Shadow;

    /// A kept answer (`kept`: copy, address, bytes) against the one found
    /// now (`fresh`), for `asker`, kept by `cache` with the count of
    /// changes at `stamp`: a memo's (`range` none: any change since empties
    /// it), or a staged view's, the count up to which no change told met
    /// its `range`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn compare(
        asker: &str,
        cache: &str,
        address: u64,
        len: u64,
        stamp: u64,
        range: Option<(u64, u64)>,
        kept: Option<(&Arc<Shadow>, u64, u64)>,
        fresh: Option<(&Arc<Shadow>, u64, u64)>,
    ) {
        drawstat::add(drawstat::CHECK_COMPARED, 1);
        let same = match (kept, fresh) {
            (Some(k), Some(f)) => Arc::ptr_eq(k.0, f.0) && k.1 == f.1 && k.2 == f.2,
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        // A change told since the stamp that could account for it: the
        // kept answer may be one a change on another thread replaced
        // meanwhile. None: a change of the answer was not told (the
        // premise of the kept answers).
        let now = crate::descriptor::stage::seq();
        let told = match range {
            Some(range) => crate::descriptor::stage::met_since(stamp, range),
            None => now != stamp,
        };
        drawstat::add(if told { drawstat::CHECK_DIFFERENT_TOLD } else { drawstat::CHECK_DIFFERENT }, 1);
        static SAID: AtomicU64 = AtomicU64::new(0);
        if SAID.fetch_add(1, Relaxed) < 16 {
            let copy = |c: Option<(&Arc<Shadow>, u64, u64)>| match c {
                Some((s, a, l)) => {
                    let (start, bytes) = s.span();
                    format!("copy {} of {start:#x}+{bytes:#x} ({}), read {a:#x}+{l:#x}", s.id(), s.placement())
                }
                None => "none".into(),
            };
            tracing::warn!(
                address = format_args!("{address:#x}"),
                len,
                stamp,
                now,
                told,
                "bind path check: {cache} kept for {asker} another host copy than a find gives now: kept {}, found {} \
                 (the first 16 are said)",
                copy(kept),
                copy(fresh),
            );
        }
    }
}

/// The temporaries of a bind, kept with the list's state so that a bind
/// allocates none (a run's profile: heap allocation 6% of the recording
/// threads' samples). Each is emptied where it is filled; what one holds
/// between binds is never read.
#[derive(Default)]
struct Scratch {
    /// A stage's user-data dwords ([`State::bind`]).
    values: Vec<u32>,
    /// The tables' user-data dwords of a stage that reads its tables
    /// through lists, by root parameter ([`State::table_lists`]).
    made: Vec<(u8, u32)>,
    flat_vas: Vec<(u8, u64)>,
    table_ats: Vec<(u8, At)>,
    promo_vas: Vec<(u32, u64)>,
    /// [`State::memory_ready`]: the root views' addresses and the root
    /// constants.
    addresses: Vec<u64>,
    constants: Vec<u32>,
    /// [`State::set_targets`]: the host's render target views.
    rtvs: Vec<D3D12_CPU_DESCRIPTOR_HANDLE>,
    /// [`State::table_lists`]: the words of the stage's own lists, where
    /// the stage reads each table's list, and the entries one table
    /// selects.
    words: Vec<u32>,
    starts: Vec<Placed>,
    selected: Vec<u32>,
}

impl Scratch {
    fn clear(&mut self) {
        use crate::host::Reuse;
        let Scratch { values, made, flat_vas, table_ats, promo_vas, addresses, constants, rtvs, words, starts, selected } = self;
        values.reuse();
        made.reuse();
        flat_vas.reuse();
        table_ats.reuse();
        promo_vas.reuse();
        addresses.reuse();
        constants.reuse();
        rtvs.reuse();
        words.reuse();
        starts.reuse();
        selected.reuse();
    }
}

/// Memory the list handed out for the CPU to write and the GPU to read at
/// the same address, the list's until its reset: ours, from our heap, not
/// title memory. A root view bound inside it shows the block's bytes as
/// they are when the list is submitted, in the host list's upload memory;
/// no copy of title memory is made for it.
struct UploadBlock {
    start: u64,
    len: u64,
    /// The block's bytes in the host list's upload memory: the buffer, the
    /// offset there and the host GPU address. Made at the first bind, and
    /// again after a cut (the part before keeps its own memory).
    copy: Option<(ID3D12Resource, u64, u64)>,
    /// (`LARP_LIST_UPLOADS`) `copy` is the block itself, in a page of mapped memory the card reads where
    /// the title wrote it (`crate::list::UploadPage`), for every part of the list; and the host list that last
    /// held the page's buffer (each part holds it from its first bind on, until its reset).
    native: bool,
    held_by: u64,
}

/// Root views bound inside a list's upload block, and their bytes, since
/// the last report.
#[cfg(feature = "diagnostics")]
static UPLOAD_VIEWS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

impl Drop for State {
    fn drop(&mut self) {
        self.flush_counts();
        for &(heap, first, n) in &self.dynamic {
            crate::descriptor::release_dynamic(heap, first, n);
        }
    }
}

impl State {
    /// Flushes this list's local draw/dispatch tallies into the global atomic
    /// counters (`DRAWN` / `DISPATCHED`), called at list close, clear, and drop.
    pub(crate) fn flush_counts(&mut self) {
        if self.local_drawn != 0 {
            DRAWN.0.fetch_add(self.local_drawn, Ordering::Relaxed);
            self.local_drawn = 0;
        }
        if self.local_dispatched != 0 {
            DISPATCHED.0.fetch_add(self.local_dispatched, Ordering::Relaxed);
            self.local_dispatched = 0;
        }
    }
    /// The list's submission has run (submissions are waited for): the
    /// dynamic slots its lists and root views took, and what those slots
    /// show, are given back, not kept until the title resets the list.
    /// shortcut: a list the title runs a second time without a reset then
    /// reads slots others may have taken (logged once).
    pub(crate) fn tables_done(&mut self) {
        self.bind_cache[0].valid = false;
        self.bind_cache[1].valid = false;
        self.memo.forget();
        self.input_vertex = None;
        self.input_index = None;
        self.host_input.clear();
        self.input_copies.clear();
        // The staged slots its lists named may be given back.
        self.live.end();
        if self.tables_gone && self.dynamic.is_empty() {
            return;
        }
        if self.tables_gone {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("descriptor tables: a list ran again after they were given back"));
        }
        for (heap, first, n) in self.dynamic.drain(..) {
            crate::descriptor::release_dynamic(heap, first, n);
        }
        self.held.clear();
        self.root_uav_slots.clear();
        // The lists name the slots given back: built again at their next
        // bind (the tables stay described).
        self.table_slots.iter_mut().flatten().for_each(SlotTable::reuse);
        for (_, mut b) in self.persistent.drain() {
            b.reuse();
            if self.built_pool.len() < BUILT_POOL_MOST {
                self.built_pool.push(b);
            }
        }
        crate::host::Reuse::reuse(&mut self.persistent);
        self.singles.1.clear();
        self.list_views.clear();
        self.byte_views.clear();
        self.own_cache_list = 0;
        self.own_table_cache.clear();
        forget_transient_tables(&mut self.transient_tables);
        forget_transient_tables_v2(&mut self.transient_tables_v2);
        self.tables_gone = true;
    }
}

/// A table slot index. `tablefill::INDEX` is the complete index field in
/// an entry, so the byte-slot lists need no wider integer.
type TableSlot = u16;
const _: () = assert!(crate::tablefill::INDEX <= TableSlot::MAX as u32);

/// A view table's list of host view slots ([`State::table_lists`]): a word
/// per slot of the table, the slot its entry's record names
/// ([`State::list_entry`]) for an entry its layout names and the null slot
/// for one it does not (the title does not write such a slot: it holds the
/// page's earlier bytes). Built once at the first draw or dispatch
/// that reads the table, from its description (`crate::tablefill`): a
/// transient table is not written after its fill, so a later bind finds
/// the list where it lies and reads nothing of the table.
///
/// The list stands in the part of the title's list it was built in
/// ([`State::replay`]), in the host list it was built for (its words lie in
/// that list's scratch memory and name the slots it holds), while the state
/// is live as it was then ([`State::live`]: the staged slots it names stay
/// what they show), for the view heap it names slots
/// of, and for a persistent table while nothing wrote into the table
/// (`crate::tablefill::writes`); otherwise it is built again.
///
/// The list's words are the table's: every stage that reads the table reads
/// them (or its own copy of them with some entries replaced,
/// [`State::stage_lists`]). Making an entry's memory readable is the
/// reading stage's work, done for the entries that stage names or selects
/// and no others (a table holds views its stages do not all read, and a
/// view with no steady answer is made readable at every use); an entry
/// named by its bytes' place has the list's read of the fed heap noted at
/// the build, whoever reads it ([`bytes_word`]). So each entry keeps whether that work is
/// owed ([`OWED`]): not done yet, or done with no steady answer (`readable`:
/// unordered access through a copy whose writes do not stay, a view the
/// title placed, a depth texture, unordered access to a texture), and how
/// long the work done stands ([`Lasts`], at [`LASTS_SHIFT`]). A bind does
/// it for the owed entries its stage reads, through the entry's view with
/// nothing taken ([`State::read_entry`]), and reads nothing else; with no
/// entry owed (`owed`), it reads no entry at all. Which those are it finds
/// without a look at the table's other entries: the owed entries are bits
/// by slot (`owing`), and so are the entries a stage names
/// (`TablePlan::named_bits`).
///
/// What undoes that work is an event of the host list, told by the counts
/// the state keeps: the list's bits of buffer views or of texture views
/// emptied ([`Seen`]), after which the work of the entries that lasts
/// until then ([`Lasts::Counts`]) is owed again; a write lock on a buffer
/// object opened, after which the work of the entries of buffer objects'
/// copies is ([`Lasts::Opening`]); and a staged view's slot that may have
/// moved (`stage::moved`), after which the entries are taken again by the
/// function that built them. An entry whose copy's card buffer is the
/// layer's ([`Lasts::List`]) owes nothing more while the list stands: the
/// host list holds the copy, which is all it needs of it.
///
/// A transient table is filled anew for nearly every draw, and most of a
/// fill's records are those of the fill before at the same root slot (the
/// title's flush fills a table whole when one of its slots was bound). So
/// where the list of the fill before would stand but for the new fill, the
/// new list is built from it ([`State::stand`]): an entry whose record's
/// 32 bytes are the ones its word was found from keeps its word, its owed
/// work and how long that lasts, exactly as in a list that stands. The
/// others are found as a build finds them; so is a constant view whose
/// place holds bytes taken when it was made (a copy on the card, scratch
/// memory): only constants the card reads in place are carried, since a
/// fill is at another point of the list than the fill before. A single
/// slot of the list's own is taken again for the same record, as at a walk
/// again. A list no word of which changed keeps its place too.
#[derive(Default)]
struct Built {
    /// It holds a list.
    made: bool,
    /// Where it stands: the part of the title's list, the host list
    /// ([`HostList::id`]), the state's serial in the order of lists
    /// ([`State::live`]), the view heap (`heap_key`), the persistent
    /// table's writes (else 0).
    part: u64,
    list: u64,
    live: u64,
    heap: usize,
    writes: u64,
    /// The counts its entries' words and work stand under.
    counts: Counts,
    /// The table's size in slots.
    count: u32,
    /// The entries its layout names, each its index in the table, its class
    /// (`crate::tablefill::CLASS_SHIFT`), how long its work done stands
    /// ([`Lasts`], at [`LASTS_SHIFT`]), whether its work is owed again at
    /// its next use ([`OWED`]) and what its word is ([`Own`], at
    /// [`OWN_SHIFT`]).
    entries: Vec<u32>,
    /// How many of `entries` are [`OWED`], and which, a bit by the entry's
    /// slot of the table.
    owed: u32,
    owing: Vec<u64>,
    /// By slot of the table, its entry's place in `entries` plus one (0: the
    /// layout names none there).
    at: Vec<u16>,
    /// The list: a word per slot, at least one.
    words: Vec<u32>,
    /// The slots whose word names bytes of the fed heap by their place
    /// ([`bytes_word`]): a stage whose program takes one as a slot alone
    /// reads a view of them at it, in a list of its own
    /// ([`State::stage_lists`]).
    bytes: Vec<TableSlot>,
    /// Where its words lie: the scratch chunk (its buffer, as a number) and
    /// the byte offset there.
    chunk: usize,
    offset: u64,
    gpu: u64,
    room: u64,
    rows: usize,
    title_null: u32,
    promo_cache: Vec<(u16, BuiltPromo)>,
    /// A transient table's, for a build from the list of the fill before
    /// at this root slot ([`State::stand`]): whether a list stood here when
    /// the fill now bound was bound ([`State::set_table`]), the layout the
    /// list was built from, and by entry the 32 bytes of the record its
    /// word was found from (none past the heap's end).
    prior: bool,
    layout: u64,
    records: Vec<Option<[u64; 4]>>,
    /// `crate::port`: the words of the table now bound as its fill left them (`State::port_words`), empty
    /// none: used once, by the build of its list ([`State::stand_ported`]).
    port: Vec<u32>,
    /// `LARP_TABLE_NATIVE`: where the list's words were also put in the frame's words (`crate::port::spare`), for the
    /// place in scratch memory they had then (chunk, offset, and the host list and the state's serial in the order of
    /// lists, under which the place is the words' alone): a list put again is placed again.
    native: Option<([u64; 4], crate::port::Placed)>,
    /// `crate::port`: the list holds words the port's fill or its views made once gave, for which no promoted
    /// constant buffer was noted (`promo_cache`): a stage that promotes one of the table's constant views has
    /// the list built again by the walk ([`State::stand`]).
    ported: bool,
    /// The entries and the bytes' slots of the list before, while a build
    /// reads them (kept for their room).
    before: Vec<u32>,
    before_bytes: Vec<TableSlot>,
    /// During the bind that built the list from the list before: the
    /// entries the build found anew, a bit by the entry's slot of the table
    /// (their work was done by the build; the carried ones' is owed work).
    found: Vec<u64>,
}

#[derive(Clone)]
enum BuiltPromo {
    Zero,
    At {
        buffer: ID3D12Resource,
        offset: u64,
        raw_bytes: u64,
        width: u64,
        in_scratch: bool,
        shadow: Option<(std::sync::Arc<crate::shadow::Shadow>, u64)>,
        staged: Option<(u64, u64, u64)>,
        direct_va: u64,
        kept_list_id: u64,
    },
}

enum PromoUpdate {
    Keep,
    Clear,
    Set(BuiltPromo),
}

/// The counts a list's entries were walked under ([`Built`]):
/// `stage::moved`, and [`Seen`]'s of the bits of buffer views, of texture
/// views and of buffer objects' views emptied.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    moved: u64,
    buffers: u64,
    textures: u64,
    objects: u64,
}

/// The entries of a table a stage reads: those it names (`TablePlan::named`,
/// by entry, and as bits) and those a bind selects beside them (by a root
/// constant, or moved halves through), in order.
#[derive(Clone, Copy)]
struct Reads<'a> {
    named: &'a [Option<ResourceType>],
    bits: &'a [u64],
    picks: &'a [u32],
    // Which entries the shader stores to, known exactly from the translator's store provenance
    // (`LARP_STORE_PROVENANCE=1`; else none known).
    writes: TableWrites<'a>,
}

#[derive(Clone, Copy, Default)]
struct TableWrites<'a> {
    provenance: Option<&'a larp_shader::emit::StoreProvenance>,
    slot: u8,
}

impl TableWrites<'_> {
    fn at(self, entry: u32, kind: ResourceType) -> Option<bool> {
        if kind != ResourceType::Uav {
            return None;
        }
        self.provenance.map(|p| p.writes_table_buffer(self.slot, entry * 8))
    }
}

impl Reads<'_> {
    fn names(&self, k: u32) -> bool {
        self.named.get(k as usize).is_some_and(Option::is_some)
    }

    fn has(&self, k: u32) -> bool {
        self.names(k) || self.picks.binary_search(&k).is_ok()
    }
}

/// The view table a root parameter has, as the title last bound it there:
/// its address, what describes it, and its list if it is a transient table
/// (a persistent table's is the state's, [`State::persistent`]).
#[derive(Default)]
struct SlotTable {
    table: u64,
    described: Described,
    used: bool,
    built: Box<Built>,
    /// `LARP_TABLE_NATIVE`: the table's fill wrote its words where the card reads them by the table's own place
    /// (`crate::port::fill`): the view heap they were read with, and the version they are in with the table's
    /// size and how many of its entries name bytes by their place (its place there is the table's own, known at
    /// the bind). None from the next fill or other table.
    native: Option<(u64, crate::port::Placed)>,
    /// With [`Self::native`], its entries that name bytes by their place, as the fill gave them. Kept here, not
    /// only in the build's words: those were found emptied while `native` stood (the list reused its build), and a
    /// stage whose program takes such an entry as a slot was then sent to the walk with nothing learnt, for every
    /// such table (~3 % of the stages, "bytes taken as a slot").
    by_place: Vec<u32>,
}

/// Max capacity kept per vector inside a [`Built`] across list resets.
const BUILT_KEEP_BYTES: usize = 4 << 10;
/// Max recycled [`Built`] boxes kept per idle [`State`].
const BUILT_POOL_MOST: usize = 8;

fn reuse_built_vec<T>(v: &mut Vec<T>) {
    if v.capacity().saturating_mul(std::mem::size_of::<T>()) > BUILT_KEEP_BYTES {
        *v = Vec::new();
    } else {
        v.clear();
    }
}

impl Built {
    /// Empties the built list and drops oversized per-vector capacities so
    /// idle command lists do not retain megabytes of descriptor-table scratch.
    fn reuse(&mut self) {
        self.made = false;
        self.prior = false;
        self.owed = 0;
        self.gpu = 0;
        self.room = 0;
        self.rows = 0;
        self.title_null = 0;
        reuse_built_vec(&mut self.promo_cache);
        reuse_built_vec(&mut self.entries);
        reuse_built_vec(&mut self.owing);
        reuse_built_vec(&mut self.at);
        reuse_built_vec(&mut self.words);
        reuse_built_vec(&mut self.bytes);
        reuse_built_vec(&mut self.records);
        reuse_built_vec(&mut self.before);
        reuse_built_vec(&mut self.before_bytes);
        reuse_built_vec(&mut self.found);
        reuse_built_vec(&mut self.port);
        self.native = None;
        self.ported = false;
    }
}

impl SlotTable {
    fn reuse(&mut self) {
        self.native = None;
        if std::mem::take(&mut self.used) {
            self.built.reuse();
        }
    }

    fn forget(&mut self) {
        self.table = 0;
        self.described = Described::None;
        self.used = false;
        self.built.reuse();
        self.native = None;
    }

    /// `LARP_TABLE_NATIVE`: whether an entry of this table that its fill named by its bytes' place (the
    /// fill's words, kept in `built.port`) is one the program of `plan` takes as a slot alone and reads; true
    /// too with the words not at hand. Such an entry is told for its layout (`crate::port::take`): the next
    /// fills of the layout write a view there.
    fn placed_taken(&self, plan: &crate::pipeline::host::TablePlan) -> bool {
        use crate::port::HEAD;
        // The entries by place kept with `native` (`placed`); words of the build only where they are this table's.
        let port = &self.built.port;
        let by_place: &[u32] = match port.get(..HEAD) {
            Some(head) if u64::from(head[0]) | u64::from(head[1]) << 32 == self.table => {
                let (len, bytes) = (head[4].max(1) as usize, head[5] as usize);
                match port.get(HEAD + len..HEAD + len + bytes) {
                    Some(by_place) => by_place,
                    None => &self.by_place,
                }
            }
            _ => &self.by_place,
        };
        if self.native.is_some_and(|(_, p)| p.bytes as usize != by_place.len()) {
            crate::port::bump(&crate::port::TAKEN_AT[1]);
            return true;
        }
        let reads = Reads { named: &plan.named, bits: &plan.named_bits, picks: &plan.halves, writes: Default::default() };
        let mut any = false;
        for &k in by_place {
            let taken = plan.every_slot || plan.slot_bits.get(k as usize / 64).is_some_and(|w| w & 1 << (k % 64) != 0);
            if taken && reads.has(k) {
                any = true;
                if let Described::Transient(layout) = self.described {
                    crate::port::take(layout, false, k);
                }
            }
        }
        any
    }

    /// `words` are this table's as its fill left them (`crate::port::fill`): whether they were written
    /// in place is kept ([`SlotTable::native`]).
    fn placed(&mut self, words: &[u32]) {
        use crate::port::HEAD;
        self.by_place.clear();
        if let Some(head) = words.get(..HEAD)
            && head[8] != 0
        {
            let (len, bytes) = (head[4].max(1) as usize, head[5] as usize);
            if let Some(by_place) = words.get(HEAD + len..HEAD + len + bytes) {
                self.by_place.extend_from_slice(by_place);
            }
        }
        self.native = match words.get(..crate::port::HEAD) {
            Some(head) if head[8] != 0 => Some((
                u64::from(head[2]) | u64::from(head[3]) << 32,
                crate::port::Placed { version: head[8] - 1, at: 0, len: head[4].max(1), bytes: head[5] },
            )),
            _ => None,
        };
    }
}

/// What an entry's word in a list is, for a walk again of the list
/// ([`State::list_entry`]): a staged view's slot or the null slot, found
/// again at every walk; or the list's own, which stands: a single slot
/// with a view of the entry's record made in it, a single slot with the
/// null view made for a view staging refused, the place of a constant
/// view's constants or of a view's bytes ([`bytes_word`]).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Own {
    None = 0,
    View = 1,
    Refused = 2,
    Place = 3,
}

const OWN_SHIFT: u32 = 30;
/// In an entry of [`Built::entries`]: making its memory readable is owed at
/// its next read by a stage ([`Built`]).
const OWED: u32 = 1 << 29;
/// In an entry of [`Built::entries`]: where its [`Lasts`] is (two bits).
const LASTS_SHIFT: u32 = 27;

/// How long the work of making an entry's memory readable stands in its
/// list ([`Built`], [`Seen`]): until the list's bits of the view's kind are
/// emptied (a mirrored copy, a texture); until a write
/// lock on a buffer object opens (a buffer object's copy, whose read under
/// an open lock the list must note, `crate::bufobj::opened`); while the
/// list stands (a copy whose card buffer is the layer's, held by the list;
/// a constant view's place; the null slot).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Lasts {
    Counts = 0,
    Opening = 1,
    List = 2,
}

impl Lasts {
    fn of(entry: u32) -> Lasts {
        match entry >> LASTS_SHIFT & 3 {
            1 => Lasts::Opening,
            2 => Lasts::List,
            _ => Lasts::Counts,
        }
    }
}

impl Own {
    fn of(entry: u32) -> Own {
        match entry >> OWN_SHIFT {
            1 => Own::View,
            2 => Own::Refused,
            3 => Own::Place,
            _ => Own::None,
        }
    }
}

/// An entry of a list ([`State::list_entry`]): its word, whether its
/// memory's work is owed again at its next use, how long the work done
/// stands, and what the word is.
struct Entry {
    word: u32,
    owed: bool,
    lasts: Lasts,
    own: Own,
}

/// Where a table's list is, for [`State::built_mut`]: in the root slot,
/// or the state's for a persistent table.
#[derive(Clone, Copy)]
enum At {
    Slot(u8),
    Persistent(u32),
}

/// Where a stage's bind reads a table's list ([`State::table_lists`]): the
/// root parameter, the list's words (the table's, or the stage's own: the
/// table's with unsigned twins in place, or longer than the table), and
/// where they lie.
struct Placed {
    slot: u8,
    source: Source,
    len: usize,
    chunk: usize,
    offset: u64,
    gpu: u64,
    room: u64,
}

#[derive(Clone, Copy)]
enum Source {
    Table(At),
    /// From this word of `Scratch::words` on.
    Own(usize),
}

/// Packed 2-bit raw-view shift (`shift >> 2` for shifts `4, 8, 12`) in bits
/// `29..30` of a non-`BYTES_IN_HEAP` `t252` (`SLOT_TABLES`) word (matching the `packed_shifts.txt`
/// ABI: `TABLE_SLOT_MASK = 0x1FFF_FFFF`,
/// `(word >> 27) & 12`). Bit 31 (`BYTES_IN_HEAP` / `CONSTANTS_IN_HEAP`) is unchanged.
const PACKED_SHIFT_MASK: u32 = 0x6000_0000;
/// Host descriptor slot mask for a non-`BYTES_IN_HEAP` `t252` word (bits `0..28`).
const PACKED_SLOT_MASK: u32 = 0x1FFF_FFFF;

#[inline]
fn pack_shift_into_word(word: u32, shift: u32) -> u32 {
    if word & larp_shader::emit::BYTES_IN_HEAP != 0 {
        return word;
    }
    let slot = word & PACKED_SLOT_MASK;
    if shift != 0 && shift <= 12 && (shift & 3) == 0 {
        slot | ((shift >> 2) << 29)
    } else {
        slot
    }
}

#[inline]
pub(crate) fn pack_table_word(word: u32, host: &crate::descriptor::host::HostHeap) -> u32 {
    if word & larp_shader::emit::BYTES_IN_HEAP != 0 {
        return word;
    }
    let slot = word & PACKED_SLOT_MASK;
    pack_shift_into_word(slot, host.shift_of(slot))
}

#[inline]
fn table_word_slot(word: u32) -> u32 {
    debug_assert_eq!(word & larp_shader::emit::BYTES_IN_HEAP, 0);
    word & PACKED_SLOT_MASK
}

#[inline]
fn has_packed_shift(words: &[u32]) -> bool {
    words.iter().any(|&w| (w & larp_shader::emit::BYTES_IN_HEAP) == 0 && (w & PACKED_SHIFT_MASK) != 0)
}

#[inline]
fn strip_table_word_shift(word: u32) -> u32 {
    if word & larp_shader::emit::BYTES_IN_HEAP == 0 {
        word & PACKED_SLOT_MASK
    } else {
        word
    }
}

#[inline]
fn strip_table_words_shifts(words: &mut [u32]) {
    for w in words {
        *w = strip_table_word_shift(*w);
    }
}

#[inline]
fn should_strip_packed_shifts(packed_shifts: bool, words: &[u32]) -> bool {
    !packed_shifts && has_packed_shift(words)
}

/// Stripping shift bits depends only on the immutable source placement.
fn cache_derived_table(strip_shifts: bool, byte_views: bool, promotions: &[larp_shader::emit::PromoCbv]) -> bool {
    if byte_views { promotions.is_empty() } else { strip_shifts }
}

/// The staged slots (`crate::descriptor::stage::numbered`) a draw state's
/// tables named in its host list, a bit each: named (the state's lists
/// named the slot since it was made live, [`State::live`]), and made
/// readable with nothing left to do at a later use in the list
/// ([`Steady`]). A slot named is the same view, of the same copy, while the
/// state stays live, so the bits are emptied when it is made live again (a
/// new serial); the made-readable bits also at another host list (a
/// reset, a cut). Within the list: the bits of a copy whose card buffer is
/// the layer's (`owned_read`, `owned_write`) stand, as the list holds the
/// copy; those of a buffer object's copy (`object_read`) are emptied when
/// a write lock on an object has opened since (`crate::bufobj::opened`,
/// looked at before a bind's first entry); those of the other buffer
/// views when the list's refreshes are emptied (a title copy,
/// `HostList::refresh_key`); the textures' when a texture of the list goes
/// from another use to one that writes it (`HostList::texture_writes`).
#[derive(Default)]
struct Seen {
    /// The state's serial in the order of lists the bits stand under.
    live: u64,
    list: u64,
    refresh: u64,
    textures: u64,
    /// `crate::bufobj::opened` as last looked at.
    opened: u64,
    named: Bits,
    /// Buffer views ready for a read, for unordered access; texture views
    /// ready for a read.
    read: Bits,
    write: Bits,
    texture: Bits,
    /// Buffer views of a copy whose card buffer is the layer's, held by the
    /// list: ready for a read, for any use (the fed heap's, whose shader
    /// writes stay in it).
    owned_read: Bits,
    owned_write: Bits,
    /// Buffer views of a buffer object's copy ready for a read.
    object_read: Bits,
    /// How often the buffer views' bits (`read`, `write`), the texture
    /// views' (`texture`) and the buffer objects' (`object_read`) were
    /// emptied, each with `named` too: while one stands, every bit of its
    /// kind set since stays set ([`Counts`]).
    buffers_emptied: u64,
    textures_emptied: u64,
    objects_emptied: u64,
}

/// What a later use of a view made readable needs in the same list
/// (`readable`'s answer): nothing until the list's refreshes are emptied, for
/// a read ([`Steady::Read`]) or any use ([`Steady::Any`]: a view of
/// nothing); nothing while the
/// list stands, for a read or (`writes`: the fed heap's) any use
/// ([`Steady::Held`]: a copy whose card buffer is the layer's, which the
/// list holds); nothing until a write lock on a buffer object opens, for a
/// read ([`Steady::Object`]); nothing until a texture of the list is
/// written, for a read ([`Steady::Texture`]).
#[derive(Clone, Copy)]
enum Steady {
    Read,
    Any,
    Held { writes: bool },
    Object,
    Texture,
}

impl Steady {
    fn lasts(self) -> Lasts {
        match self {
            Steady::Read | Steady::Any | Steady::Texture => Lasts::Counts,
            Steady::Held { .. } => Lasts::List,
            Steady::Object => Lasts::Opening,
        }
    }
}

impl Seen {
    fn clear(&mut self) {
        (self.live, self.list, self.refresh, self.textures) = (0, 0, 0, 0);
        self.named.clear();
        self.empty_list_bits();
    }

    /// Every made-readable bit, at another host list or serial.
    fn empty_list_bits(&mut self) {
        self.read.clear();
        self.write.clear();
        self.texture.clear();
        self.owned_read.clear();
        self.owned_write.clear();
        self.object_read.clear();
        self.buffers_emptied += 1;
        self.textures_emptied += 1;
        self.objects_emptied += 1;
    }

    /// Before a bind of `list`'s tables, the state live with serial `live`.
    fn begin(&mut self, list: &HostList, live: u64) {
        if self.live != live {
            self.clear();
            self.live = live;
        }
        let id = list.id();
        if self.list != id {
            self.list = id;
            self.empty_list_bits();
            self.refresh = list.refresh_key().1;
            self.textures = list.texture_writes();
        }
    }

    /// Whether slot `n`'s view was made readable for a use of `kind` in
    /// `list`, with nothing left to do now, and how long that stands;
    /// `texture`: it views a texture.
    fn ready(&mut self, list: &HostList, n: usize, kind: ResourceType, texture: bool) -> Option<Lasts> {
        if texture {
            (kind == ResourceType::Srv && {
                self.textures_now(list);
                self.texture.test(n)
            })
            .then_some(Lasts::Counts)
        } else if kind == ResourceType::Uav {
            if self.owned_write.test(n) {
                return Some(Lasts::List);
            }
            self.refreshes_now(list);
            self.write.test(n).then_some(Lasts::Counts)
        } else {
            if self.owned_read.test(n) {
                return Some(Lasts::List);
            }
            if self.object_read.test(n) {
                return Some(Lasts::Opening);
            }
            self.refreshes_now(list);
            self.read.test(n).then_some(Lasts::Counts)
        }
    }

    /// Slot `n`'s view was made readable in `list`, `steady` so.
    fn made_ready(&mut self, list: &HostList, n: usize, steady: Steady) {
        match steady {
            Steady::Held { writes } => {
                self.owned_read.set(n);
                if writes {
                    self.owned_write.set(n);
                }
            }
            Steady::Object => self.object_read.set(n),
            Steady::Read | Steady::Any => {
                self.refreshes_now(list);
                self.read.set(n);
                if matches!(steady, Steady::Any) {
                    // (A view of nothing is a texture view to `quick` too.)
                    self.textures_now(list);
                    self.write.set(n);
                    self.texture.set(n);
                }
            }
            Steady::Texture => {
                self.textures_now(list);
                self.texture.set(n);
            }
        }
    }

    fn refreshes_now(&mut self, list: &HostList) {
        let epoch = list.refresh_key().1;
        if epoch != self.refresh {
            self.refresh = epoch;
            self.read.clear();
            self.write.clear();
            self.buffers_emptied += 1;
        }
    }

    fn textures_now(&mut self, list: &HostList) {
        let writes = list.texture_writes();
        if writes != self.textures {
            self.textures = writes;
            self.texture.clear();
            self.textures_emptied += 1;
        }
    }

    /// Before a bind's first entry (and only then: an ask of a buffer
    /// object's copy at that bind saw every lock this count includes).
    fn objects_now(&mut self) {
        let opened = crate::bufobj::opened();
        if opened != self.opened {
            self.opened = opened;
            self.object_read.clear();
            self.objects_emptied += 1;
        }
    }
}

/// A staged entry of a list, for the report's counts (diagnostics builds):
/// its slot answered by the kept views' table, by the slot its record
/// carried, by the fallback (the binding thread's views of per-frame
/// memory, the views of placed memory kept by address), made now; the
/// list's first sight of the slot, a later one.
#[derive(Clone, Copy)]
enum Sight {
    Table,
    Carried,
    Fallback,
    Made,
    First,
    Repeat,
}

#[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
fn count_view(sight: Sight) {
    #[cfg(feature = "diagnostics")]
    crate::descriptor::host::drawstat::add(crate::descriptor::host::drawstat::SIGHTS + sight as usize, 1);
}

/// Bits by number, grown as set; emptied by the words set since.
#[derive(Default)]
struct Bits {
    words: Vec<u64>,
    set: Vec<u32>,
}

impl Bits {
    fn test(&self, n: usize) -> bool {
        self.words.get(n / 64).is_some_and(|w| w & 1 << (n % 64) != 0)
    }

    fn set(&mut self, n: usize) {
        let at = n / 64;
        if at >= self.words.len() {
            self.words.resize(at + 1, 0);
        }
        if self.words[at] == 0 {
            self.set.push(at as u32);
        }
        self.words[at] |= 1 << (n % 64);
    }

    fn clear(&mut self) {
        for at in self.set.drain(..) {
            self.words[at as usize] = 0;
        }
    }
}

/// Single dynamic slots a list takes at a time (`State::single`).
const SINGLES_AT_ONCE: u32 = 16;

/// The most entries a table's list has: a selected entry past it (an index
/// from a root constant) is not written.
pub(crate) const LIST_MOST: u32 = 1 << 14;

/// How many of the entries of `table`, a handle that lies in `heap`
/// ([`crate::descriptor::Heap::index`]), lie in the heap: the first so
/// many. Entry k, at `table` + 32·k, is at or past the heap's start as
/// `table` is, so it lies in the heap exactly when it is below the heap's
/// end ([`crate::descriptor::Heap::end`]): when k < ceil((end − table) / 32).
/// Found once for a table, so that no entry's test divides; past these, an
/// entry has no record (`State::list_entry` names the null slot).
fn entries_in(heap: &crate::descriptor::Heap, table: u64) -> u32 {
    u32::try_from(heap.end().saturating_sub(table).div_ceil(32)).unwrap_or(u32::MAX)
}

/// A table's constant view of `size` bytes at `address` inside a piece
/// (`crate::pieces`), not on 256 bytes of its buffer: where no program was
/// declared to write the piece, its bytes are its system copy's, read into
/// the list's scratch memory now, and the view reads them there. A piece's
/// system copy is final while the piece lives (a placed buffer's from its
/// place to its release; a vertex copy is not filled again after a bind).
/// None where a program was declared to write it (the card's bytes are not
/// the system copy's) or with no scratch memory: the copy on the card is
/// kept.
fn piece_constants<R>(
    list: &HostList,
    address: u64,
    size: u32,
    bind: impl FnOnce(&ID3D12Resource, u64) -> Option<R>,
) -> Option<R> {
    let Some(from) = crate::pieces::readable_unwritten(address, u64::from(size), crate::pieces::Reader::Constants) else {
        crate::host::CARD_CONSTANTS[10].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    let Some((buffer, offset, _, to)) = list.scratch_view(u64::from(size)) else {
        crate::host::CARD_CONSTANTS[11].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    // SAFETY: `size` bytes of the list's scratch memory, which it holds
    // until its reset.
    let into = unsafe { std::slice::from_raw_parts_mut(to, size as usize) };
    if !crate::host::read_title(from as *const u8, into) {
        return None;
    }
    bind(&buffer, offset)
}

const PROMO_ROW: u64 = 16;
const PROMO_ALIGN: u64 = D3D12_CONSTANT_BUFFER_DATA_PLACEMENT_ALIGNMENT as u64;
const ZERO_CB_BYTES: u64 = PROMO_ROW * D3D12_REQ_CONSTANT_BUFFER_ELEMENT_COUNT as u64;
const FLAT_CBV_BYTES: u64 = 65536;

#[inline]
fn promoted_va(va: u64) -> (u64, u32) {
    (va & !(PROMO_ALIGN - 1), ((va & (PROMO_ALIGN - 1)) / PROMO_ROW) as u32)
}

#[inline]
fn pack_promo_delta(deltas: u32, reg: u8, delta: u32) -> u32 {
    let shift = 4 * u32::from(reg);
    (deltas & !(0xF << shift)) | ((delta & 0xF) << shift)
}

#[inline]
fn pack_promo_delta_wide(deltas: &mut [u32; 4], reg: u8, delta: u32) {
    let idx = usize::from(reg >> 1);
    let shift = 12 * u32::from(reg & 1);
    deltas[idx] = (deltas[idx] & !(0xFFF << shift)) | ((delta & 0xFFF) << shift);
}

#[inline]
fn promoted_window_va(card_va: u64, offset: u64, reach: u64, width: u64, current_va: Option<u64>) -> (u64, u32) {
    let fits_window = |win_off: u64| -> bool {
        win_off.is_multiple_of(PROMO_ALIGN)
            && win_off <= offset
            && (offset - win_off).checked_add(reach).is_some_and(|e| e <= ZERO_CB_BYTES)
            && win_off.checked_add(ZERO_CB_BYTES).is_some_and(|e| e <= width)
    };
    if let Some(cur_va) = current_va
        && let Some(cur_off) = cur_va.checked_sub(card_va)
        && fits_window(cur_off)
    {
        return (cur_va, ((offset - cur_off) / PROMO_ROW) as u32);
    }
    let win64 = offset & !(ZERO_CB_BYTES - 1);
    if fits_window(win64) {
        return (card_va + win64, ((offset - win64) / PROMO_ROW) as u32);
    }
    let win32 = offset & !((ZERO_CB_BYTES / 2) - 1);
    if fits_window(win32) {
        return (card_va + win32, ((offset - win32) / PROMO_ROW) as u32);
    }
    if width >= ZERO_CB_BYTES {
        let win_end = (width - ZERO_CB_BYTES) & !(PROMO_ALIGN - 1);
        if fits_window(win_end) {
            return (card_va + win_end, ((offset - win_end) / PROMO_ROW) as u32);
        }
    }
    promoted_va(card_va + offset)
}

#[inline]
fn promoted_reach(max_bytes: u32) -> u64 {
    u64::from(max_bytes).next_multiple_of(PROMO_ROW)
}

#[inline]
fn raw_constant_bytes(size: u32) -> u64 {
    u64::from(size).next_multiple_of(PROMO_ALIGN)
}

#[inline]
fn promoted_fits(offset: u64, max_bytes: u32, width: u64) -> bool {
    offset.checked_add(promoted_reach(max_bytes)).is_some_and(|end| end <= width)
}

#[inline]
fn at_promotion_fits(offset: u64, max_bytes: u32, raw_bytes: u64, width: u64) -> bool {
    promoted_reach(max_bytes) <= raw_bytes
        && offset.is_multiple_of(PROMO_ALIGN)
        && promoted_fits(offset, max_bytes, width)
}

#[inline]
fn cbv_copy_bytes(offset: u64, reach: u64, raw_bytes: u64, width: u64) -> Option<u64> {
    let bytes = reach.min(raw_bytes);
    (bytes.is_multiple_of(PROMO_ROW) && offset.checked_add(bytes)? <= width).then_some(bytes)
}

#[inline]
fn heap_promotion_fits(offset: u64, max_bytes: u32, len: u64, width: u64) -> bool {
    let view = len.min(larp_shader::emit::CONSTANTS_REACH);
    let has_zero_tail = len == view && len.is_multiple_of(PROMO_ROW);
    let limit = if has_zero_tail { width } else { view };
    promoted_fits(offset, max_bytes, limit)
}

fn buffer_width(buffer: &ID3D12Resource) -> u64 {
    // SAFETY: a live buffer.
    unsafe { buffer.GetDesc() }.Width
}

fn zero_cb() -> Option<&'static (ID3D12Resource, u64)> {
    static ZERO_CB: std::sync::OnceLock<(ID3D12Resource, u64)> = std::sync::OnceLock::new();
    static MAKING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if let Some(buf) = ZERO_CB.get() {
        return Some(buf);
    }
    let _guard = MAKING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(buf) = ZERO_CB.get() {
        return Some(buf);
    }
    let (buffer, data) = crate::host::host()?.upload_buffer(crate::hostmem::Pool::Bind, ZERO_CB_BYTES)?;
    crate::host::name(&buffer, || "promoted space2 CBV zeros".into());
    // SAFETY: live mapped upload buffer of ZERO_CB_BYTES.
    let va = unsafe {
        std::ptr::write_bytes(data, 0, ZERO_CB_BYTES as usize);
        buffer.GetGPUVirtualAddress()
    };
    Some(ZERO_CB.get_or_init(|| (buffer, va)))
}

fn null_flat_cb(null_word: u32) -> Option<u64> {
    static MADE: std::sync::Mutex<Vec<(u32, ID3D12Resource, u64)>> = std::sync::Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&(_, _, va)) = made.iter().find(|m| m.0 == null_word) {
        return Some(va);
    }
    let (buffer, data) = crate::host::host()?.upload_buffer(crate::hostmem::Pool::Bind, FLAT_CBV_BYTES)?;
    crate::host::name(&buffer, || "space3 flat-table nulls".into());
    let va = unsafe {
        std::slice::from_raw_parts_mut(data.cast::<u32>(), (FLAT_CBV_BYTES / 4) as usize).fill(null_word);
        buffer.GetGPUVirtualAddress()
    };
    made.push((null_word, buffer, va));
    crate::host::FLAT_TABLE_STATS[2].fetch_add(1, Ordering::Relaxed);
    Some(va)
}

fn card_geometry() -> Option<(u64, u64, u64)> {
    static CARD: std::sync::OnceLock<(u64, u64, u64)> = std::sync::OnceLock::new();
    if let Some(&at) = CARD.get() {
        return Some(at);
    }
    let (buffer, _, len) = crate::heapfeed::card_buffer()?;
    // SAFETY: live card buffer.
    let va = unsafe { buffer.GetGPUVirtualAddress() };
    Some(*CARD.get_or_init(|| (va, buffer_width(&buffer), len)))
}

fn stage_card_cbv(
    list: &HostList,
    buffer: &ID3D12Resource,
    offset: u64,
    bytes: u64,
    reach: u64,
) -> Option<u64> {
    let zero = if bytes < reach { Some(&zero_cb()?.0) } else { None };
    list.stage_promoted_cbv(buffer, offset, bytes, reach, zero)
}

/// `LARP_FLAT_MEMO`: the places of the flat copies this thread made in one list (its number since its reset,
/// which the list's scratch memory lasts to), by version, dword and length; one copy a place of the table.
struct FlatMemo {
    list: u64,
    kept: [(u32, u32, u32, u64); 256],
}

thread_local! {
    static FLAT_MEMO: std::cell::RefCell<FlatMemo> = const { std::cell::RefCell::new(FlatMemo { list: 0, kept: [(0, 0, 0, 0); 256] }) };
}

#[inline]
fn flat_memo_place(at: u32) -> usize {
    (at.wrapping_mul(0x9E37_79B1) >> 24) as usize
}

fn flat_memo_get(list: u64, version: u32, at: u32, len: u32) -> Option<u64> {
    FLAT_MEMO.with_borrow(|m| {
        let k = m.kept[flat_memo_place(at)];
        (m.list == list && k.3 != 0 && (k.0, k.1, k.2) == (version, at, len)).then_some(k.3)
    })
}

fn flat_memo_put(list: u64, version: u32, at: u32, len: u32, gpu: u64) {
    FLAT_MEMO.with_borrow_mut(|m| {
        if m.list != list {
            m.list = list;
            m.kept = [(0, 0, 0, 0); 256];
        }
        m.kept[flat_memo_place(at)] = (version, at, len, gpu);
    });
}

#[inline]
fn held_rows(words_len: usize, tail: u64) -> usize {
    if tail != 0 { words_len.max(1).next_multiple_of(4) } else { words_len }
}

#[inline]
fn flat_rows_short(built: &Built, tail: u64) -> bool {
    built.room < tail || built.gpu == 0 || !built.gpu.is_multiple_of(PROMO_ALIGN) || built.rows < built.words.len().next_multiple_of(4)
}

#[allow(clippy::too_many_arguments)]
fn resolve_direct_at<K, V>(
    fast_use_at: bool,
    list_id: u64,
    buffer_ptr: usize,
    offset: u64,
    kept_list_id: &mut u64,
    direct_va: &mut u64,
    promo_kept: &mut KeepCache,
    keep: K,
    query_va: V,
) -> u64
where
    K: FnOnce(),
    V: FnOnce() -> u64,
{
    if !fast_use_at {
        keep();
        return query_va().wrapping_add(offset);
    }
    if list_id == 0 || *kept_list_id != list_id {
        if promo_kept.contains(list_id, buffer_ptr) {
            *kept_list_id = list_id;
        } else {
            keep();
            promo_kept.record(list_id, buffer_ptr);
            *kept_list_id = list_id;
        }
    }
    let base_va = if *direct_va != 0 {
        *direct_va
    } else {
        let va = query_va();
        if va != 0 {
            *direct_va = va;
        }
        va
    };
    base_va.wrapping_add(offset)
}

fn resolve_non_heap_miss<Z>(
    word: u32,
    title_null: u32,
    cbv: larp_shader::emit::PromoCbv,
    zero: Z,
) -> Option<(u64, u32)>
where
    Z: FnOnce() -> Option<(u64, u32)>,
{
    if word == title_null {
        zero()
    } else {
        crate::host::PROMO_CBV_STATS[0].fetch_add(1, Ordering::Relaxed);
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                table_slot = cbv.table_slot,
                entry_idx = cbv.entry_idx,
                reg = cbv.reg,
                word,
                "space2 promo CBV slot holds a non-constant record (not title_null); draw dropped"
            );
        }
        None
    }
}

fn resolve_staged_at<F>(
    list_id: u64,
    in_scratch: bool,
    staged: &mut Option<(u64, u64, u64)>,
    reach: u64,
    stage_now: F,
) -> Option<(u64, u32)>
where
    F: FnOnce() -> Option<u64>,
{
    if in_scratch
        && let Some((lid, va, r)) = *staged
        && lid == list_id
        && r >= reach
    {
        return Some((va, 0));
    }
    let va = stage_now()?;
    if in_scratch {
        *staged = Some((list_id, va, reach));
    }
    Some((va, 0))
}

enum ConstantSource {
    Scratch,
    CardScratch,
    Shadow(Option<(std::sync::Arc<crate::shadow::Shadow>, u64)>),
    /// In a
    /// piece of streamed geometry where it is on the card, off 256 bytes (`LARP_PIECE_VIEWS`): the raw view is made
    /// of exactly the view's bytes, as the next piece may follow them.
    Piece,
}

fn piece_constants_promo(list: &HostList, address: u64, size: u32, min_reach: u64) -> Option<Constants> {
    let Some(from) = crate::pieces::readable_unwritten(address, u64::from(size), crate::pieces::Reader::Constants) else {
        crate::host::CARD_CONSTANTS[10].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    let alloc = u64::from(size).max(min_reach).next_multiple_of(PROMO_ALIGN);
    let tail = if min_reach > 0 { ZERO_CB_BYTES } else { 0 };
    let Some((buffer, offset, _, _, to)) = list.scratch_view_with_tail(alloc, tail) else {
        crate::host::CARD_CONSTANTS[11].fetch_add(1, Ordering::Relaxed);
        return None;
    };
    // SAFETY: `alloc >= size` bytes of the list's scratch memory, which it holds until reset.
    let into = unsafe { std::slice::from_raw_parts_mut(to, size as usize) };
    if !crate::host::read_title(from as *const u8, into) {
        return None;
    }
    if min_reach > 0 && alloc > u64::from(size) {
        unsafe { std::ptr::write_bytes(to.add(size as usize), 0, (alloc - u64::from(size)) as usize) };
    }
    Some(Constants::At(buffer.to_owned(), offset, alloc, ConstantSource::Scratch))
}

/// Where a draw reads the constants of a table's constant view
/// ([`table_constants`]).
enum Constants {
    /// In the heap view (`HostHeap::heap_view`), at this offset in units of
    /// 16 bytes: the card reads the fed heap's bytes where they are.
    InHeap(u32),
    /// At this byte of a host buffer (256B aligned), with available bytes & source.
    At(ID3D12Resource, u64, u64, ConstantSource),
}

/// Where a table's constant view of `size` bytes at `address` reads its
/// constants for a draw of `list`: in the heap view of `host`, the title's
/// graphics heap fed in the card's memory; the copy on the card where
/// flights write them; the host copy of memory the GPU owns (inside a
/// piece, off 256 bytes: the list's scratch memory, filled now from the
/// piece's system copy); else the list's scratch memory, filled
/// when it is submitted (none without scratch memory).
fn table_constants(
    list: &HostList,
    host: &crate::descriptor::host::HostHeap,
    memo: &mut Memo,
    address: u64,
    size: u32,
    min_reach: u64,
) -> Option<Constants> {
    #[cfg(feature = "diagnostics")]
    use crate::descriptor::host::drawstat;
    // Fed in the card's memory (`crate::heapfeed`): read where it is, at its
    // offset in the heap view. Its bytes are complete before the list is
    // closed (announced before, and the list's submission goes behind their
    // copies). The ask for its refresh moves no bytes: the submission reads
    // it as the list's read of that memory.
    if crate::heapfeed::holds(address, u64::from(size))
        && let Some(shadow) = memo.find(address, u64::from(size), Asker::Constants)
        && shadow.fed()
    {
        if let Some(units) = host.heap_view(address, size) {
            shadow.refresh(list, address, u64::from(size), Ask::sized(Who::TableCbv, u64::from(size)));
            crate::host::CONSTANTS_IN_PLACE.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            drawstat::add(drawstat::CONSTANTS_OFF_256, u64::from(!address.is_multiple_of(256)));
            return Some(Constants::InHeap(units));
        }
        // No heap view: on 256 bytes with the view's room, bound in the card
        // buffer where it is, as a root view is; else filled from title
        // memory below.
        if shadow.room(address) >= u64::from(size).next_multiple_of(256)
            && let Some(offset) = shadow.offset_in(address).filter(|at| at.is_multiple_of(256))
        {
            shadow.refresh(list, address, u64::from(size), Ask::sized(Who::TableCbv, u64::from(size)));
            return Some(Constants::At(
                shadow.buffer.clone(),
                offset,
                raw_constant_bytes(size),
                ConstantSource::Shadow(Some((std::sync::Arc::clone(shadow), address))),
            ));
        }
        #[cfg(feature = "diagnostics")]
        drawstat::add(drawstat::CONSTANTS_NOT_VIEWED, 1);
    }
    // Memory whose bytes are in a buffer on the card (what flights' shaders
    // write, or memory the GPU owns): read there. On 256 bytes with the
    // view's room they are read where they are, as the console reads them
    // and as a root view is (`root_view`): the title's barriers order the
    // read behind the write. Elsewhere the bytes are copied on the card
    // into the list's constants buffer, a copy between two transitions
    // behind a wait for every earlier store; or, inside a piece no program
    // writes, read on the CPU from its system copy.
    let on_card = |shadow: &std::sync::Arc<crate::shadow::Shadow>, which: usize| -> Result<(Option<ID3D12Resource>, u64), bool> {
        shadow.refresh(list, address, u64::from(size), Ask::sized(Who::TableCbv, u64::from(size)));
        let gpu = shadow.gpu(address);
        let reason = if !gpu.is_multiple_of(256) {
            if address.is_multiple_of(256) {
                crate::host::CARD_CONSTANTS[7].fetch_add(1, Ordering::Relaxed);
            }
            // Inside a piece: its system copy's bytes, read on the CPU with
            // no copy on the card where no program writes the piece
            // ([`piece_constants`]).
            if shadow.pieces_buffer() {
                crate::host::CARD_CONSTANTS[8].fetch_add(1, Ordering::Relaxed);
                return Err(true);
            }
            crate::host::CARD_CONSTANTS[which + 1].fetch_add(1, Ordering::Relaxed);
            "not on 256 bytes of the host buffer"
        } else if shadow.room(address) < u64::from(size).next_multiple_of(256) {
            crate::host::CARD_CONSTANTS[which + 2].fetch_add(1, Ordering::Relaxed);
            "no room for the view in the host buffer"
        } else if let Some(offset) = shadow.offset_in(address).filter(|at| at.is_multiple_of(256)) {
            crate::host::CARD_CONSTANTS[which].fetch_add(1, Ordering::Relaxed);
            return Ok((None, offset));
        } else {
            "not on 256 bytes of the host buffer's own bytes"
        };
        // The first copies in each 64 KiB of title memory, named: what the
        // title keeps there says what would let the view be bound.
        static NAMED_FULL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !NAMED_FULL.load(Ordering::Relaxed) {
            static NAMED: std::sync::Mutex<Vec<u64>> = std::sync::Mutex::new(Vec::new());
            let (start, len) = shadow.span();
            let mut named = NAMED.lock().unwrap_or_else(|e| e.into_inner());
            if named.len() < 32 {
                if !named.contains(&(address >> 16)) {
                    named.push(address >> 16);
                    tracing::debug!(
                        "constant view: copied on the card ({reason}): title {address:#x}, {size} bytes, {:#x} bytes into \
                         the copy of {start:#x}+{len:#x}",
                        address - start,
                    );
                }
                if named.len() >= 32 {
                    NAMED_FULL.store(true, Ordering::Relaxed);
                }
            } else {
                NAMED_FULL.store(true, Ordering::Relaxed);
            }
        }
        match list.card_constants_at(shadow, address, u64::from(size)) {
            Some((buffer, at)) => Ok((Some(buffer), at)),
            None => Err(false),
        }
    };
    let run_on_card = |shadow: &std::sync::Arc<crate::shadow::Shadow>, which: usize| -> Option<Constants> {
        match on_card(shadow, which) {
            Ok((Some(owned), at)) => Some(Constants::At(owned, at, raw_constant_bytes(size), ConstantSource::CardScratch)),
            Ok((None, at)) => Some(Constants::At(
                shadow.buffer.clone(),
                at,
                raw_constant_bytes(size),
                ConstantSource::Shadow(Some((std::sync::Arc::clone(shadow), address))),
            )),
            Err(true) => {
                // Inside a piece no program writes, off 256 bytes of its buffer, the constants read where the
                // piece is on the card through a raw view of exactly their bytes, in place of a copy of its system
                // bytes into scratch (`LARP_PIECE_VIEWS`). Only where no promoted constant view reads the entry
                // (`min_reach` 0): a promoted view needs its bytes on 256 bytes, which the scratch copy gives it,
                // so those keep the copy. The bytes read are the same: the piece's bytes on the card are its system
                // copy's (`crate::pieces::constant_view` says when); past the view's end the raw view reads zeros.
                if crate::perf_flags::piece_views()
                    && min_reach == 0
                    && let Some((offset, hold)) = crate::pieces::constant_view(shadow, address, u64::from(size))
                {
                    // One hold of the piece per host list, until its reset.
                    if list.first(std::sync::Arc::as_ptr(&hold) as usize) {
                        list.hold(Box::new(hold));
                    }
                    return Some(Constants::At(shadow.buffer.clone(), offset, u64::from(size), ConstantSource::Piece));
                }
                let res = piece_constants_promo(list, address, size, min_reach);
                if res.is_some() {
                    crate::host::CARD_CONSTANTS[9].fetch_add(1, Ordering::Relaxed);
                    return res;
                }
                crate::host::CARD_CONSTANTS[which + 1].fetch_add(1, Ordering::Relaxed);
                let (buffer, at) = list.card_constants_at(shadow, address, u64::from(size))?;
                Some(Constants::At(buffer, at, raw_constant_bytes(size), ConstantSource::CardScratch))
            }
            Err(false) => None,
        }
    };
    if crate::host::late()
        && crate::host::flights_write(address as usize, address as usize + size as usize)
        && let Some(shadow) = memo.find(address, u64::from(size), Asker::Constants)
        && !shadow.writes_stay()
        && crate::host::flights_write_only(shadow, address as usize, address as usize + size as usize)
        && let Some(at) = run_on_card(shadow, 0)
    {
        return Some(at);
    }
    if (crate::regions::owned(address as usize, size as usize) || crate::pieces::holds(address, u64::from(size)))
        && let Some(shadow) = memo.find(address, u64::from(size), Asker::Constants)
        && shadow.owned()
        && let Some(at) = run_on_card(shadow, 3)
    {
        return Some(at);
    }
    if crate::regions::touches_owned(address as usize, size as usize) {
        crate::regions::refused(crate::regions::Refused::Constants, address as usize, size as usize);
    }
    if min_reach > u64::from(size).next_multiple_of(PROMO_ALIGN) {
        let alloc = u64::from(size).max(min_reach).next_multiple_of(PROMO_ALIGN);
        let (buffer, offset, _, _, to) = list.scratch_view_with_tail(alloc, ZERO_CB_BYTES)?;
        unsafe { std::ptr::write_bytes(to, 0, alloc as usize) };
        list.defer_fill(to, address as *const u8, size as usize, crate::host::StepFrom::FillTable);
        #[cfg(feature = "diagnostics")]
        drawstat::add(drawstat::CONSTANTS_FILLED, 1);
        return Some(Constants::At(buffer.to_owned(), offset, alloc, ConstantSource::Scratch));
    }
    let (buffer, offset, reused) = list.table_constants_once(address as *const u8, size as usize)?;
    #[cfg(feature = "diagnostics")]
    if !reused {
        drawstat::add(drawstat::CONSTANTS_FILLED, 1);
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = reused;
    Some(Constants::At(buffer.to_owned(), offset, raw_constant_bytes(size), ConstantSource::Scratch))
}

/// Diagnostics: the hash of the program of `pipeline` translated as `t`.
#[cfg(feature = "diagnostics")]
fn program_of(pipeline: usize, t: &crate::pipeline::Translated) -> String {
    crate::pipeline::host_pipeline(pipeline as This)
        .and_then(|p| p.stages.iter().find(|s| std::ptr::eq(s.translated(), t)))
        .map_or_else(|| "?".to_owned(), |s| s.shader.hash.to_string())
}

#[repr(align(64))]
struct PaddedU64(AtomicU64);

impl std::ops::Deref for PaddedU64 {
    type Target = AtomicU64;

    #[inline]
    fn deref(&self) -> &AtomicU64 {
        &self.0
    }
}

/// Draws recorded on the host GPU since the last frame line.
static DRAWN: PaddedU64 = PaddedU64(AtomicU64::new(0));

/// Draws run on the host so far.
pub(crate) fn drawn() -> u64 {
    DRAWN.0.load(Ordering::Relaxed)
}

/// The draws traced since the last present (diagnostics builds, with
/// debug logging for this module): logged when the frame comes out black.
#[cfg(feature = "diagnostics")]
static FRAME: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The draws traced since the last call.
#[cfg(feature = "diagnostics")]
pub(crate) fn take_frame() -> Vec<String> {
    std::mem::take(&mut *FRAME.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Draws, mesh dispatches and dispatches recorded but not run on the host
/// (no host pipeline) since the last call.
pub(crate) fn take_dropped() -> u64 {
    DROPPED.0.swap(0, Ordering::Relaxed)
}

/// Draws and dispatches dropped since the last [`take_dropped`].
pub(crate) fn dropped_now() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

/// Cumulative draws and dispatches dropped since process start (never resets,
/// never consumes [`take_dropped`]).
pub(crate) fn dropped_total() -> u64 {
    DROPPED_TOTAL.0.load(Ordering::Relaxed)
}

#[inline]
fn note_dropped() {
    DROPPED.0.fetch_add(1, Ordering::Relaxed);
    DROPPED_TOTAL.0.fetch_add(1, Ordering::Relaxed);
}
/// A root SRV's dynamic slot in a list, and the host copy it shows.
type RootSlot = (u32, Option<std::sync::Arc<crate::shadow::Shadow>>);

/// Buffer views of the heap whose slot showed another host buffer than
/// the copy the pass brought up to date for them, since the start
/// (diagnostics; for the memory line). It stays 0 while the pass and the
/// slots agree.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_VIEWS_ELSEWHERE: AtomicU64 = AtomicU64::new(0);
/// Draws that recorded their vertex buffers or index buffer on the host
/// list, and draws that found both as recorded ([`State::input_buffers`]).
#[cfg(feature = "diagnostics")]
static INPUT_SETS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];

/// The diagnostics report's line of [`INPUT_SETS`].
#[cfg(feature = "diagnostics")]
pub(crate) fn input_report(frames: f64) {
    let n = |k: usize| INPUT_SETS[k].swap(0, Ordering::Relaxed) as f64 / frames;
    tracing::debug!(
        "vertex and index buffers per frame: draws that recorded them on their host list {:.0}, draws that found them as \
         recorded {:.0}",
        n(0),
        n(1)
    );
}
/// Passes over the view heap's buffer views for shaders that pick them by
/// index ([`State::heap_buffers`]), and the microseconds they took.
pub(crate) static HEAP_BUFFER_PASSES: AtomicU64 = AtomicU64::new(0);
pub(crate) static HEAP_BUFFER_MICROS: AtomicU64 = AtomicU64::new(0);
/// Buffer views the pass looked at, and the host copies it refreshed.
pub(crate) static HEAP_PASS_VIEWS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// Of the views looked at, by what named them: the slot was written; a
/// release ended its view; the host copies of its memory changed; a pass
/// over every slot (a heap's first, or after more releases or changes than
/// their logs keep); in a diagnostics build, the sweep's share
/// (`SWEEP_PASSES`).
pub(crate) static HEAP_PASS_WHY: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// What the sweep's looks found that none of the events had named
/// ([`Picks::unheard`]): a view that had ended; a view whose memory has no
/// copy any more; a copy where there was none; another copy; another range
/// of the same copy. While these stay 0 the events name every slot whose
/// answer changes, and the sweep finds nothing.
#[cfg(feature = "diagnostics")]
pub(crate) static HEAP_SWEEP_FOUND: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// Passes in which the sweep comes round to every buffer view of the heap
/// once.
#[cfg(feature = "diagnostics")]
const SWEEP_PASSES: usize = 16;

/// `LARP_BIND_LEAN=1` (off by default), read once.
fn bind_lean() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_BIND_LEAN").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("draws: a host list is told of a pipeline and holds it once (LARP_BIND_LEAN=1)");
        }
        on
    })
}

/// `LARP_HEAP_LOOKS=lean` (off by default): the heap pass looks at a slot when something names it, and
/// "written" is one of the names (`HostHeap::note_buffer` puts the slot among the changed). But the
/// pass's own making of a written slot calls `note_buffer` too, so every slot the pass makes is named
/// again and looked at again by the next pass, which finds it made and its pick as it was: about half of
/// all looks (counted in the "bandaid heap looks" line).
/// Lean: a slot the pass's own making writes is not put among the changed. The pass has just made the
/// slot and kept its pick from the state after the making; whatever changes later (the title writes the
/// slot again, a release ends its view, the host copies of its memory change) names it as before.
pub(crate) fn looks_lean() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("LARP_HEAP_LOOKS").is_ok_and(|v| v.trim() == "lean");
        if on {
            tracing::info!("buffer views picked by index: a slot the pass itself makes is not looked at again by the next pass (LARP_HEAP_LOOKS=lean)");
        }
        on
    })
}

thread_local! {
    /// With [`looks_lean`] on: the host heap (its address) and the title slot, plus one, that the heap pass
    /// on this thread is looking at now; (0, 0) outside the pass's looks.
    static PASS_MAKING: std::cell::Cell<(usize, u32)> = const { std::cell::Cell::new((0, 0)) };
}

/// Whether the heap pass on this thread is looking at slot `index` of host heap `heap` (its address) now,
/// with [`looks_lean`] on (`HostHeap::note_buffer`).
#[inline]
pub(crate) fn pass_making(heap: usize, index: u32) -> bool {
    PASS_MAKING.get() == (heap, index.wrapping_add(1))
}

/// `LARP_HOST_DEDUPE`: host-call dedupe beyond what `State::cache_*` does already (it sends topology, viewports,
/// scissors, blend factor, stencil reference and depth bounds only when they change): the render targets.
pub(crate) mod hostcalls {
    use std::sync::atomic::Ordering::Relaxed;

    /// 0 off, 1 on, 2 check (sent, as off; counted).
    pub(crate) fn mode() -> u8 {
        static MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(u8::MAX);
        match MODE.load(Relaxed) {
            u8::MAX => {
                let m = match std::env::var("LARP_HOST_DEDUPE").map(|v| v.trim().to_owned()).as_deref() {
                    Ok("1") => 1,
                    Ok("check") => 2,
                    _ => 0,
                };
                MODE.store(m, Relaxed);
                if m == 1 {
                    tracing::info!(
                        "bandaid host calls (LARP_HOST_DEDUPE=1): render targets are sent to a host list only when it has \
                         other ones"
                    );
                }
                m
            }
            m => m,
        }
    }

    #[inline]
    pub(crate) fn dedupe() -> bool {
        mode() == 1
    }
}

/// `LARP_HOST_DEDUPE`: the targets the host list ([`HostList::id`]) has from the translation's sends; none
/// known at another list, after [`HostFixed::forget`] (a new host list after a cut, a pass or foreign code that
/// set its own state: `State::set_again`) and at the state's reset.
#[derive(Default)]
struct HostFixed {
    list: u64,
    /// The targets sent: per render target the host texture (0: a null view) and its record; the depth view's.
    targets: Option<(Vec<(usize, crate::descriptor::RtvRecord)>, Option<(usize, crate::descriptor::RtvRecord)>)>,
}

impl HostFixed {
    fn forget(&mut self) {
        self.targets = None;
    }

    #[inline]
    fn at(&mut self, list: &HostList) -> &mut Self {
        let id = list.id();
        if self.list != id {
            self.forget();
            self.list = id;
        }
        self
    }
}

/// `LARP_BIND_PLAN` (off by default), read once: 1, a bind does what its stages' steps say
/// (`crate::pipeline::host::Steps`) for the stage's user-data values and root views, reading neither from the
/// program's translation; 2 (`check`), it also works the user-data values out as ever and compares.
fn bind_plan() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = match std::env::var("LARP_BIND_PLAN").as_deref().map(str::trim) {
            Ok("1") => 1,
            Ok("check") => 2,
            _ => 0,
        };
        if on != 0 {
            tracing::info!(check = on == 2, "draws: a bind walks the steps laid out once for each stage of its pipeline (LARP_BIND_PLAN)");
        }
        on
    })
}

/// `LARP_BIND_PLAN=check`: the stages compared, and of them those whose values differed.
static PLAN_CHECKED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// What the pass over the buffer views shaders pick by index
/// ([`State::heap_buffers`]) keeps of a title slot from pass to pass.
struct Picked {
    /// The host copy the slot's view reads and the range `[from, to)` it
    /// reads there; none while its memory has no copy.
    copy: Option<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
    /// The title memory whose host copies decide `copy`
    /// (`descriptor::host::buffer_copy_watched`).
    watch: (u64, u64),
    /// The view table's entry the slot's record names, if it names one.
    entry: Option<u32>,
}

/// Three-tier interval index for `Picks::by_watch`.
///
/// Tier 0 (`small`, `len <= 64 KiB`) and Tier 1 (`med`, `len <= 4 MiB`) store
/// watches in `BTreeMap<(u64, u64), BTreeSet<u32>>` keyed by `(start, end)`
/// with a monotonic conservative upper bound on max watch length per tier.
/// Tier 2 (`large`, `len > 4 MiB`) stores oversized watches in a `FastMap`.
///
/// For any sorted disjoint `changes`, a watch `(w_start, w_end)` meets
/// `(c_start, c_end)` iff `w_start < c_end && w_end > c_start`. Since
/// `w_end - w_start <= max_len`, this implies `w_start >= c_start - max_len`,
/// turning an O(60,000) linear scan per frame into O(log N + K).
/// Compact inline slot set avoiding a heap allocation for the ~99% of
/// watched ranges / view-table entries referenced by a single heap slot.
enum WatchSlots {
    One(u32),
    Many(Vec<u32>),
}

impl WatchSlots {
    #[inline]
    fn insert(&mut self, slot: u32) {
        match self {
            WatchSlots::One(s) if *s == slot => {}
            WatchSlots::One(s) => *self = WatchSlots::Many(vec![*s, slot]),
            WatchSlots::Many(v) => {
                if !v.contains(&slot) {
                    v.push(slot);
                }
            }
        }
    }

    /// Removes `slot`; returns `true` when the set is now empty.
    #[inline]
    fn remove(&mut self, slot: u32) -> bool {
        match self {
            WatchSlots::One(s) => *s == slot,
            WatchSlots::Many(v) => {
                if let Some(pos) = v.iter().position(|&x| x == slot) {
                    v.swap_remove(pos);
                }
                if v.len() == 1 {
                    *self = WatchSlots::One(v[0]);
                    false
                } else {
                    v.is_empty()
                }
            }
        }
    }

    #[inline]
    fn extend_to(&self, out: &mut Vec<u32>) {
        match self {
            WatchSlots::One(s) => out.push(*s),
            WatchSlots::Many(v) => out.extend_from_slice(v),
        }
    }
}

#[derive(Default)]
struct WatchIndex {
    small: std::collections::BTreeMap<(u64, u64), WatchSlots>,
    max_small: u64,
    med: std::collections::BTreeMap<(u64, u64), WatchSlots>,
    max_med: u64,
    large: crate::host::FastMap<(u64, u64), WatchSlots>,
}

const WATCH_SMALL_MAX: u64 = 64 * 1024;
const WATCH_MED_MAX: u64 = 4 * 1024 * 1024;

impl WatchIndex {
    fn insert(&mut self, watch: (u64, u64), slot: u32) {
        let len = watch.1.saturating_sub(watch.0);
        if len <= WATCH_SMALL_MAX {
            if len > self.max_small {
                self.max_small = len;
            }
            match self.small.entry(watch) {
                std::collections::btree_map::Entry::Occupied(mut o) => o.get_mut().insert(slot),
                std::collections::btree_map::Entry::Vacant(v) => {
                    v.insert(WatchSlots::One(slot));
                }
            }
        } else if len <= WATCH_MED_MAX {
            if len > self.max_med {
                self.max_med = len;
            }
            match self.med.entry(watch) {
                std::collections::btree_map::Entry::Occupied(mut o) => o.get_mut().insert(slot),
                std::collections::btree_map::Entry::Vacant(v) => {
                    v.insert(WatchSlots::One(slot));
                }
            }
        } else {
            match self.large.entry(watch) {
                std::collections::hash_map::Entry::Occupied(mut o) => o.get_mut().insert(slot),
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(WatchSlots::One(slot));
                }
            }
        }
    }

    fn remove(&mut self, watch: (u64, u64), slot: u32) {
        let len = watch.1.saturating_sub(watch.0);
        if len <= WATCH_SMALL_MAX {
            if let Some(at) = self.small.get_mut(&watch)
                && at.remove(slot)
            {
                self.small.remove(&watch);
            }
        } else if len <= WATCH_MED_MAX {
            if let Some(at) = self.med.get_mut(&watch)
                && at.remove(slot)
            {
                self.med.remove(&watch);
            }
        } else if let Some(at) = self.large.get_mut(&watch)
            && at.remove(slot)
        {
            self.large.remove(&watch);
        }
    }

    fn collect_meeting(&self, joined_changes: &[(u64, u64)], out: &mut Vec<u32>) {
        if !self.small.is_empty() {
            let max_len = self.max_small;
            for &(c_start, c_end) in joined_changes {
                if c_end == 0 {
                    continue;
                }
                let lo = c_start.saturating_sub(max_len);
                for (&(_w_start, w_end), at) in self.small.range((lo, 0)..(c_end, 0)) {
                    if w_end > c_start {
                        at.extend_to(out);
                    }
                }
            }
        }
        if !self.med.is_empty() {
            let max_len = self.max_med;
            for &(c_start, c_end) in joined_changes {
                if c_end == 0 {
                    continue;
                }
                let lo = c_start.saturating_sub(max_len);
                for (&(_w_start, w_end), at) in self.med.range((lo, 0)..(c_end, 0)) {
                    if w_end > c_start {
                        at.extend_to(out);
                    }
                }
            }
        }
        for (&watch, at) in &self.large {
            if meets(joined_changes, watch) {
                at.extend_to(out);
            }
        }
    }

    fn collect_meeting_linear(&self, joined_changes: &[(u64, u64)], out: &mut Vec<u32>) {
        for (&watch, at) in self.small.iter().chain(self.med.iter()).chain(self.large.iter()) {
            if meets(joined_changes, watch) {
                at.extend_to(out);
            }
        }
    }
}

/// Env var gate for optimized once-per-frame `heap_buffers` pass (default: on).
fn fast_heap_pass() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_FAST_HEAP_PASS")
            .ok()
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
            .unwrap_or(true)
    })
}

/// Env var gate for shared copy-on-write `HeapHeldSet` snapshot in `heap_buffers`
/// + `HostList::refresh_heap_held` + `Touch::of` (default: on).
#[cfg(not(feature = "diagnostics"))]
fn heap_held_snap_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_HEAP_HELD_SNAP")
            .ok()
            .map(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"))
            .unwrap_or(true)
    })
}

/// The pass's slots of one host heap, with what names the ones to look at
/// again: a release by the entry of the view it ends, a change of host
/// copies by the memory it is told for.
struct Picks {
    passes: u64,
    /// The counts of copy changes (`descriptor::stage::seq`) and of ended
    /// views (`descriptor::ended_count`) the last pass began at.
    seq: u64,
    ended: u64,
    /// Where the sweep's next share begins.
    #[cfg(feature = "diagnostics")]
    cursor: u32,
    slots: crate::host::FastMap<u32, Picked>,
    /// Slots whose record names a view-table entry, keyed by `entry` for O(1) lookup.
    by_entry: crate::host::FastMap<u32, WatchSlots>,
    /// The slots of each watched range, indexed for O(log N + K) range queries.
    by_watch: WatchIndex,
    /// Per host copy that slots' views read (by the copy's address): what
    /// they read of it ([`Span`]). Kept as slots are taken and put, with
    /// `spans_vec` maintained incrementally in O(1) via `Span::vec_idx`.
    spans: crate::host::FastMap<usize, Span>,
    spans_vec: Vec<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
    /// Cached flat snapshot of all spans; cleared to `None` immediately on any
    /// invalidation so removed `Arc<Shadow>`s are dropped at once.
    spans_cache: Option<std::sync::Arc<Vec<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)>>>,
    /// Sharded copy-on-write tracking for `owned` copies so `held_snapshot()`
    /// rebuilds only modified buckets (~1/64 of spans) on add/remove and does
    /// 1 `Arc::clone` when membership is unchanged.
    #[cfg(not(feature = "diagnostics"))]
    owned_buckets: [crate::host::FastMap<usize, std::sync::Arc<crate::shadow::Shadow>>; crate::host::HEAP_HELD_BUCKETS],
    #[cfg(not(feature = "diagnostics"))]
    dirty_buckets: u64,
    #[cfg(not(feature = "diagnostics"))]
    non_owned_dirty: bool,
    #[cfg(not(feature = "diagnostics"))]
    held_snap: Option<std::sync::Arc<crate::host::HeapHeldSet>>,
    /// The slots whose view reads a copy.
    views: u32,
}

impl Default for Picks {
    fn default() -> Self {
        Self {
            passes: 0,
            seq: 0,
            ended: 0,
            #[cfg(feature = "diagnostics")]
            cursor: 0,
            slots: Default::default(),
            by_entry: Default::default(),
            by_watch: Default::default(),
            spans: Default::default(),
            spans_vec: Vec::new(),
            spans_cache: None,
            #[cfg(not(feature = "diagnostics"))]
            owned_buckets: std::array::from_fn(|_| Default::default()),
            #[cfg(not(feature = "diagnostics"))]
            dirty_buckets: 0,
            #[cfg(not(feature = "diagnostics"))]
            non_owned_dirty: false,
            #[cfg(not(feature = "diagnostics"))]
            held_snap: None,
            views: 0,
        }
    }
}

thread_local! {
    static DEFER_HEAP_PASS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn set_defer_heap_pass(defer: bool) {
    DEFER_HEAP_PASS.with(|d| d.set(defer));
}

/// The views of [`Picks`]' slots that read one host copy: where they begin
/// and end in title memory, each with the number of views there. The span
/// they cover is from the lowest beginning to the highest end.
struct Span {
    shadow: std::sync::Arc<crate::shadow::Shadow>,
    from: std::collections::BTreeMap<u64, u32>,
    to: std::collections::BTreeMap<u64, u32>,
    /// Index of this span's entry in [`Picks::spans_vec`].
    vec_idx: usize,
}

/// Per host view heap: what each slot's buffer view reads, kept from pass to
/// pass ([`Picks`]). A heap's entry is dropped with the heap
/// ([`forget_heap`]). Without that, entries for destroyed heaps outlive them
/// for the run, and a recycled `HostHeap` address would reuse stale passes,
/// slots, spans and copies — the stale state is the worse half of the bug.
static HEAP_PICKS: std::sync::Mutex<Option<std::collections::HashMap<usize, Picks>>> =
    std::sync::Mutex::new(None);

/// Drops the per-heap buffer-view cache when a title descriptor heap's
/// `HostHeap` is destroyed (`crate::descriptor::Heap::drop`).
pub(crate) fn forget_heap(host: &crate::descriptor::host::HostHeap) {
    forget_heap_at(std::ptr::from_ref(host) as usize);
}

/// [`forget_heap`] by the address `heap_buffers` keys `Picks` by.
fn forget_heap_at(host_ptr: usize) {
    // Take the entry out under the lock and drop it after: a large view
    // heap's `Picks` holds tens of thousands of entries and `Arc<Shadow>`s,
    // and every recording thread passes through this mutex.
    let gone = HEAP_PICKS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|kept| kept.remove(&host_ptr));
    drop(gone);
}

impl Picks {
    #[inline]
    fn insert_entry(&mut self, entry: u32, slot: u32) {
        match self.by_entry.entry(entry) {
            std::collections::hash_map::Entry::Occupied(mut o) => o.get_mut().insert(slot),
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(WatchSlots::One(slot));
            }
        }
    }

    #[inline]
    fn remove_entry(&mut self, entry: u32, slot: u32) {
        if let Some(at) = self.by_entry.get_mut(&entry)
            && at.remove(slot)
        {
            self.by_entry.remove(&entry);
        }
    }

    fn add_span_ref(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, from: u64, to: u64) {
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        if let Some(span) = self.spans.get_mut(&key) {
            *span.from.entry(from).or_default() += 1;
            *span.to.entry(to).or_default() += 1;
            let entry = &mut self.spans_vec[span.vec_idx];
            if from < entry.1 {
                entry.1 = from;
                #[cfg(not(feature = "diagnostics"))]
                if !shadow.only_held() {
                    self.non_owned_dirty = true;
                }
            }
            if to > entry.2 {
                entry.2 = to;
                #[cfg(not(feature = "diagnostics"))]
                if !shadow.only_held() {
                    self.non_owned_dirty = true;
                }
            }
        } else {
            let vec_idx = self.spans_vec.len();
            self.spans_vec.push((shadow.clone(), from, to));
            let mut span = Span {
                shadow: shadow.clone(),
                from: Default::default(),
                to: Default::default(),
                vec_idx,
            };
            span.from.insert(from, 1);
            span.to.insert(to, 1);
            self.spans.insert(key, span);
            #[cfg(not(feature = "diagnostics"))]
            if shadow.only_held() {
                let b = crate::host::heap_held_bucket(key);
                self.owned_buckets[b].insert(key, shadow.clone());
                self.dirty_buckets |= 1u64 << b;
            } else {
                self.non_owned_dirty = true;
            }
        }
        self.views += 1;
        self.spans_cache = None;
    }

    fn remove_span_ref(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, from: u64, to: u64) {
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        let mut removed_idx = None;
        if let Some(span) = self.spans.get_mut(&key) {
            for (ends, at) in [(&mut span.from, from), (&mut span.to, to)] {
                if let Some(n) = ends.get_mut(&at) {
                    *n -= 1;
                    if *n == 0 {
                        ends.remove(&at);
                    }
                }
            }
            if span.from.is_empty() {
                removed_idx = Some(span.vec_idx);
                self.spans.remove(&key);
                #[cfg(not(feature = "diagnostics"))]
                if shadow.only_held() {
                    let b = crate::host::heap_held_bucket(key);
                    self.owned_buckets[b].remove(&key);
                    self.dirty_buckets |= 1u64 << b;
                } else {
                    self.non_owned_dirty = true;
                }
            } else {
                let new_from = *span.from.keys().next().unwrap();
                let new_to = *span.to.keys().next_back().unwrap();
                let entry = &mut self.spans_vec[span.vec_idx];
                if entry.1 != new_from || entry.2 != new_to {
                    entry.1 = new_from;
                    entry.2 = new_to;
                    #[cfg(not(feature = "diagnostics"))]
                    if !shadow.only_held() {
                        self.non_owned_dirty = true;
                    }
                }
            }
            self.views -= 1;
            self.spans_cache = None;
        }
        if let Some(idx) = removed_idx {
            self.spans_vec.swap_remove(idx);
            if idx < self.spans_vec.len() {
                let moved_key = std::sync::Arc::as_ptr(&self.spans_vec[idx].0) as usize;
                if let Some(moved) = self.spans.get_mut(&moved_key) {
                    moved.vec_idx = idx;
                }
            }
        }
    }

    #[cfg(not(feature = "diagnostics"))]
    fn replace(&mut self, slot: u32, picked: Option<Picked>) {
        let Some(new) = picked else {
            self.take(slot);
            return;
        };
        if !self.slots.contains_key(&slot) {
            self.put(slot, new);
            return;
        }
        // In-place field-by-field diff: avoid touching unchanged indices or
        // tearing down/rebuilding `spans` when the same `Shadow` only shifts range.
        let old = self.slots.get_mut(&slot).unwrap();
        let old_entry = old.entry;
        let old_watch = old.watch;
        let same_copy = match (&old.copy, &new.copy) {
            (None, None) => true,
            (Some((sa, fa, ta)), Some((sb, fb, tb))) => {
                std::sync::Arc::ptr_eq(sa, sb) && fa == fb && ta == tb
            }
            _ => false,
        };
        if old_entry == new.entry && old_watch == new.watch && same_copy {
            return;
        }
        let old_copy = if same_copy { None } else { old.copy.take() };
        let new_copy_action = if same_copy {
            None
        } else {
            new.copy.as_ref().map(|(s, f, t)| (s.clone(), *f, *t))
        };
        old.entry = new.entry;
        old.watch = new.watch;
        if !same_copy {
            old.copy = new.copy;
        }
        if old_entry != new.entry {
            if let Some(e) = old_entry {
                self.remove_entry(e, slot);
            }
            if let Some(e) = new.entry {
                self.insert_entry(e, slot);
            }
        }
        if old_watch != new.watch {
            self.by_watch.remove(old_watch, slot);
            self.by_watch.insert(new.watch, slot);
        }
        if !same_copy {
            match (old_copy, new_copy_action) {
                (Some((sa, fa, ta)), Some((sb, fb, tb))) if std::sync::Arc::ptr_eq(&sa, &sb) => {
                    let key = std::sync::Arc::as_ptr(&sa) as usize;
                    if let Some(span) = self.spans.get_mut(&key) {
                        if fa != fb {
                            if let Some(n) = span.from.get_mut(&fa) {
                                *n -= 1;
                                if *n == 0 {
                                    span.from.remove(&fa);
                                }
                            }
                            *span.from.entry(fb).or_default() += 1;
                        }
                        if ta != tb {
                            if let Some(n) = span.to.get_mut(&ta) {
                                *n -= 1;
                                if *n == 0 {
                                    span.to.remove(&ta);
                                }
                            }
                            *span.to.entry(tb).or_default() += 1;
                        }
                        let new_from = *span.from.keys().next().unwrap();
                        let new_to = *span.to.keys().next_back().unwrap();
                        let entry = &mut self.spans_vec[span.vec_idx];
                        if entry.1 != new_from || entry.2 != new_to {
                            entry.1 = new_from;
                            entry.2 = new_to;
                            if !sa.only_held() {
                                self.non_owned_dirty = true;
                            }
                        }
                        self.spans_cache = None;
                    }
                }
                (old_c, new_c) => {
                    if let Some((sa, fa, ta)) = old_c {
                        self.remove_span_ref(&sa, fa, ta);
                    }
                    if let Some((sb, fb, tb)) = new_c {
                        self.add_span_ref(&sb, fb, tb);
                    }
                }
            }
        }
    }

    #[cfg(not(feature = "diagnostics"))]
    fn held_snapshot(&mut self) -> std::sync::Arc<crate::host::HeapHeldSet> {
        use crate::host::{HEAP_HELD_BUCKETS, HeapHeldBucket, HeapHeldSet};
        use std::sync::Arc;
        if let Some(snap) = &self.held_snap
            && self.dirty_buckets == 0
            && !self.non_owned_dirty
        {
            return Arc::clone(snap);
        }
        let mut buckets: [Arc<HeapHeldBucket>; HEAP_HELD_BUCKETS] = match &self.held_snap {
            Some(prev) => prev.buckets.clone(),
            None => {
                self.dirty_buckets = u64::MAX;
                self.non_owned_dirty = true;
                std::array::from_fn(|_| Arc::new(HeapHeldBucket::default()))
            }
        };
        let mut dirty = self.dirty_buckets;
        while dirty != 0 {
            let b = dirty.trailing_zeros() as usize;
            dirty &= dirty - 1;
            let src = &self.owned_buckets[b];
            let mut bucket = HeapHeldBucket {
                shadows: Vec::with_capacity(src.len()),
                keys: crate::host::FastSet::with_capacity_and_hasher(src.len(), Default::default()),
                uploaded: Vec::new(),
            };
            for (&k, shadow) in src {
                bucket.keys.insert(k);
                bucket.shadows.push(shadow.clone());
                if let Some(obj) = shadow.uploaded_object() {
                    bucket.uploaded.push(obj.clone());
                }
            }
            buckets[b] = Arc::new(bucket);
        }
        let non_owned = if self.non_owned_dirty {
            self.spans_vec
                .iter()
                .filter(|(s, ..)| !s.only_held())
                .map(|(s, f, t)| (s.clone(), *f, *t))
                .collect()
        } else {
            self.held_snap.as_ref().map_or_else(Vec::new, |s| s.non_owned.clone())
        };
        let has_uploaded = buckets.iter().any(|b| !b.uploaded.is_empty());
        let total_owned = buckets.iter().map(|b| b.keys.len()).sum();
        let snap = Arc::new(HeapHeldSet {
            buckets,
            non_owned,
            has_uploaded,
            total_owned,
        });
        self.dirty_buckets = 0;
        self.non_owned_dirty = false;
        self.held_snap = Some(Arc::clone(&snap));
        snap
    }

    fn take(&mut self, slot: u32) -> Option<Picked> {
        let was = self.slots.remove(&slot)?;
        if let Some(entry) = was.entry {
            self.remove_entry(entry, slot);
        }
        if let Some((shadow, from, to)) = &was.copy {
            self.remove_span_ref(shadow, *from, *to);
        }
        self.by_watch.remove(was.watch, slot);
        Some(was)
    }

    fn put(&mut self, slot: u32, picked: Picked) {
        if let Some(entry) = picked.entry {
            self.insert_entry(entry, slot);
        }
        if let Some((shadow, from, to)) = &picked.copy {
            self.add_span_ref(shadow, *from, *to);
        }
        self.by_watch.insert(picked.watch, slot);
        self.slots.insert(slot, picked);
    }

    /// What a look at a slot no event named found changed, as an index of
    /// [`HEAP_SWEEP_FOUND`]: `before` and `now` what was kept of the slot
    /// and what is, `alive` whether its record names a view now.
    #[cfg(feature = "diagnostics")]
    fn unheard(before: Option<&Picked>, alive: bool, now: Option<&Picked>) -> Option<usize> {
        let had = before.and_then(|p| p.copy.as_ref());
        let has = now.and_then(|p| p.copy.as_ref());
        match (had, has) {
            (_, None) if before.is_some() && !alive => Some(0),
            (Some(_), None) => Some(1),
            (None, Some(_)) => Some(2),
            (Some(a), Some(b)) if !std::sync::Arc::ptr_eq(&a.0, &b.0) => Some(3),
            (Some(a), Some(b)) if (a.1, a.2) != (b.1, b.2) => Some(4),
            _ => None,
        }
    }
}

/// `ranges` in order, those that meet joined.
fn joined(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

/// Whether one of the ranges of [`joined`] meets `[start, end)`.
fn meets(joined: &[(u64, u64)], (start, end): (u64, u64)) -> bool {
    // The first that ends past `start`: they are apart, so in order by
    // their ends too.
    let k = joined.partition_point(|r| r.1 <= start);
    joined.get(k).is_some_and(|r| r.0 < end)
}
static DROPPED: PaddedU64 = PaddedU64(AtomicU64::new(0));
static DROPPED_TOTAL: PaddedU64 = PaddedU64(AtomicU64::new(0));

/// Marks the last traced draw as not run on the host.
#[cfg(feature = "diagnostics")]
fn dropped(pipeline: usize) {
    crate::pipeline::note_drop(pipeline as This);
    if let Some(last) = FRAME.lock().unwrap_or_else(|e| e.into_inner()).last_mut() {
        last.push_str(" DROPPED");
    }
}

/// Dispatches run on the host so far.
static DISPATCHED: PaddedU64 = PaddedU64(AtomicU64::new(0));

pub(crate) fn dispatched() -> u64 {
    DISPATCHED.0.load(Ordering::Relaxed)
}

/// The host address of a root constant buffer view: its buffer's host
/// copy, or for a constant buffer not 256-byte aligned there (the console
/// needs 16) a copy in upload memory.
/// shortcut: a root view has no size; constant buffers are taken as 64 KiB
/// (cut at their buffer's end).
///
/// `size`: what the engine's setter stored for the view (0: nothing).
fn root_view(list: &HostList, memo: &mut Memo, address: u64, size: u64) -> Option<u64> {
    // A root view at a null address: a buffer of zeros, what a null view
    // reads, and no copy of the memory from 0 on.
    if crate::shadow::in_null_page(address) {
        return crate::shadow::zeros();
    }
    // An ask
    // repeated in the same list with nothing changed takes the address found the first time (`LARP_ADDRESS_CACHE`).
    if let Some((gpu, _)) = memo.prepared_root(list, address, RootRead::Constant(size)) {
        return Some(gpu);
    }
    let shadow = memo.find(address, 1, Asker::RootCbv)?;
    let len = shadow.left(address).min(1 << 16);
    let gpu = shadow.gpu(address);
    // Who asks: with the engine's size, it is what the reader may read.
    let ask = if size != 0 { Ask::sized(Who::RootCbv, size) } else { Ask::sizeless(Who::RootCbv) };
    if gpu % 256 == 0 {
        shadow.refresh(list, address, len, ask);
        return Some(gpu);
    }
    // Memory the GPU owns: from its host copy, on the card where the list
    // stands.
    if shadow.owned() {
        shadow.refresh(list, address, len, ask);
        if let Some(gpu) = list.card_constants(shadow, address, len) {
            crate::host::CARD_CONSTANTS[6].fetch_add(1, Ordering::Relaxed);
            return Some(gpu);
        }
        crate::regions::refused(crate::regions::Refused::Constants, address as usize, len as usize);
    }
    let (gpu, to) = list.scratch(len)?;
    list.defer_fill(to, address as *const u8, len as usize, crate::host::StepFrom::FillRoot);
    Some(gpu)
}

/// Allocates a single dynamic descriptor slot from a list's batched reserve.
fn take_single(
    singles: &mut (usize, Vec<u32>),
    dynamic: &mut Vec<(usize, u32, u32)>,
    heap_key: usize,
    host: &crate::descriptor::host::HostHeap,
) -> Option<u32> {
    if singles.0 != heap_key {
        *singles = (heap_key, Vec::new());
    }
    if let Some(index) = singles.1.pop() {
        return Some(index);
    }
    let (first, n) = match host.dynamic(SINGLES_AT_ONCE) {
        Some(first) => (first, SINGLES_AT_ONCE),
        None => (host.dynamic(1)?, 1),
    };
    dynamic.push((heap_key, first, n));
    #[cfg(feature = "diagnostics")]
    crate::descriptor::host::drawstat::add(crate::descriptor::host::drawstat::LIST_SINGLES, u64::from(n));
    singles.1.extend((first + 1..first + n).rev());
    Some(first)
}

fn shadow_bias(s: &crate::shadow::Shadow, address: u64) -> u32 {
    (s.buffer_offset(address) & 15) as u32
}

/// The user-data dword `USER_VIEW_BIAS` of the root view at `slot` of
/// `roots`: the bytes it begins past 16 in the host copy `bias_of` gives for
/// its address (`State::root_uav`, `State::root_srv`), or in a block
/// of `blocks` the list handed out (on 16 bytes in title memory and in the
/// list's upload memory alike).
/// shortcut: found again here, not taken from the list's slot.
fn view_bias(
    roots: &[Root],
    blocks: &[UploadBlock],
    slot: u8,
    bias_of: impl FnOnce(u64) -> Option<u32>,
) -> u32 {
    let Some(&Root::View(address, _)) = roots.get(usize::from(slot)) else {
        return 0;
    };
    if blocks.iter().any(|b| b.start <= address && address - b.start < b.len) {
        return (address & 15) as u32;
    }
    bias_of(address).unwrap_or(0)
}

/// Brings a root shader resource view at `address` in `shadow` up to date
/// for a draw: with a `size` from the engine's setter (`crate::rootsize`)
/// that many bytes, copied whole at submission with nothing asked of the
/// guards (`Shadow::refresh_exact`); without one `len` bytes from there,
/// as root views always were. Counted either way (diagnostics).
fn refresh_root_srv(list: &HostList, shadow: &std::sync::Arc<crate::shadow::Shadow>, address: u64, size: u64, len: u64) {
    let left = shadow.left(address);
    if size != 0 {
        let len = size.min(left);
        #[cfg(feature = "diagnostics")]
        {
            crate::rootsize::used(false, address, size, len, left);
            crate::finals::view_bound(address as usize, len as usize);
        }
        shadow.refresh_exact(list, address, len, Ask::sized(Who::RootSrvSized, size));
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::rootsize::used(false, address, size, len, left);
    shadow.refresh(list, address, len, Ask::sizeless(Who::RootSrv));
}

/// Binds host address `gpu` as the root SRV at `param`, or with none the
/// buffer of zeros (`crate::shadow::zeros`): what a null view reads. False
/// if there is nothing to bind.
fn root_srv_at(sent: &mut Sent, list: &HostList, gpu: Option<u64>, param: u32, compute: bool) -> bool {
    let Some(gpu) = gpu.or_else(crate::shadow::zeros) else {
        return false;
    };
    // SAFETY: an open list; the address is in a buffer the list holds, or
    // in the buffer of zeros, which lives as long as the process.
    unsafe { sent.set(list, compute, param, Arg::Srv, gpu) };
    true
}

/// A kind of root argument a bind sends a host list ([`Sent`]).
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Arg {
    Srv = 1,
    Cbv,
    Uav,
    Table,
    Constants,
}

/// One root parameter's argument as the host list has it.
#[derive(Default)]
struct Had {
    /// 0 while not known, else the [`Arg`].
    kind: u8,
    /// A view's address or a table's handle.
    value: u64,
    /// A block of constants.
    words: Vec<u32>,
}

/// The root arguments the host list has, by bind point (graphics, compute)
/// and root parameter, as the binds sent them under the root signature set
/// there ([`State::host_roots`]): a bind sends an argument only if it is
/// another than the list has. A list keeps its root arguments from draw to
/// draw while the root signature stays, and vkd3d-proton does not compare
/// them: every set marks its parameter dirty, and the next draw sends the
/// driver what is dirty (the constants, the tables' offsets, the root
/// descriptors), equal or not.
///
/// Known from the root signature's set on ([`Sent::begin`]). Whatever else
/// sets root arguments on the list, a pass of the layer's, sets its own
/// root signature for them, after which the next bind sets the pipeline's
/// again (`State::host_compute_lost`, `State::set_again`). A dword written
/// alone into a block of constants leaves the block not known
/// ([`Sent::forget`]).
#[derive(Default)]
struct Sent {
    had: [Vec<Had>; 2],
}

impl Sent {
    /// A root signature was set at the bind point: none of its arguments is
    /// known.
    fn begin(&mut self, compute: bool) {
        self.had[usize::from(compute)].iter_mut().for_each(|h| h.kind = 0);
    }

    fn current_cbv(&self, compute: bool, param: u32) -> Option<u64> {
        self.had[usize::from(compute)]
            .get(param as usize)
            .filter(|h| h.kind == Arg::Cbv as u8)
            .map(|h| h.value)
    }

    fn forget(&mut self, compute: bool, param: u32) {
        if let Some(h) = self.had[usize::from(compute)].get_mut(param as usize) {
            h.kind = 0;
        }
    }

    fn at(&mut self, compute: bool, param: u32) -> &mut Had {
        let had = &mut self.had[usize::from(compute)];
        if had.len() <= param as usize {
            had.resize_with(param as usize + 1, Had::default);
        }
        &mut had[param as usize]
    }

    /// Sets the view at address `value`, or the table at handle `value`, at
    /// root parameter `param`, unless the list has it there.
    ///
    /// # Safety
    /// An open list with the root signature of `param` set; the address is
    /// in memory that lives until the list has run, the handle in the bound
    /// heap.
    unsafe fn set(&mut self, list: &HostList, compute: bool, param: u32, kind: Arg, value: u64) {
        use crate::tablefill::{N, add};
        let table = kind == Arg::Table;
        let had = self.at(compute, param);
        if (had.kind, had.value) == (kind as u8, value) {
            add(if table { N::RootTablesSame } else { N::RootViewsSame }, 1);
            return;
        }
        (had.kind, had.value) = (kind as u8, value);
        add(if table { N::RootTables } else { N::RootViews }, 1);
        let l = &list.list;
        // SAFETY: the caller's.
        unsafe {
            match (kind, compute) {
                (Arg::Srv, false) => l.SetGraphicsRootShaderResourceView(param, value),
                (Arg::Srv, true) => l.SetComputeRootShaderResourceView(param, value),
                (Arg::Cbv, false) => {
                    crate::pipeline::gfx_canon::cbv_sent();
                    l.SetGraphicsRootConstantBufferView(param, value);
                }
                (Arg::Cbv, true) => l.SetComputeRootConstantBufferView(param, value),
                (Arg::Uav, false) => l.SetGraphicsRootUnorderedAccessView(param, value),
                (Arg::Uav, true) => l.SetComputeRootUnorderedAccessView(param, value),
                (Arg::Table, false) => l.SetGraphicsRootDescriptorTable(param, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: value }),
                (Arg::Table, true) => l.SetComputeRootDescriptorTable(param, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: value }),
                (Arg::Constants, _) => unreachable!("constants are set whole (Sent::constants)"),
            }
        }
    }

    /// Sets the constants `values`, the whole of root parameter `param`,
    /// unless the list has them there.
    ///
    /// # Safety
    /// An open list with the root signature of `param` set; `values` covers
    /// the parameter.
    unsafe fn constants(&mut self, list: &HostList, compute: bool, param: u32, values: &[u32]) {
        use crate::tablefill::{N, add};
        let had = self.at(compute, param);
        let prev = (had.kind == Arg::Constants as u8).then_some(had.words.as_slice());
        let span = constant_span(prev, values);
        if span.is_empty() {
            add(N::RootConstantsSame, 1);
            return;
        }
        if had.kind == Arg::Constants as u8 && had.words.len() == values.len() {
            had.words[span.clone()].copy_from_slice(&values[span.clone()]);
        } else {
            had.kind = Arg::Constants as u8;
            had.words.clear();
            had.words.extend_from_slice(values);
        }
        add(N::RootConstants, 1);
        let l = &list.list;
        let count = span.len() as u32;
        let dest_offset = span.start as u32;
        // SAFETY: the caller's; `span` lies strictly within `values`.
        unsafe {
            let ptr = values.as_ptr().add(span.start).cast();
            if compute {
                l.SetComputeRoot32BitConstants(param, count, ptr, dest_offset);
            } else {
                l.SetGraphicsRoot32BitConstants(param, count, ptr, dest_offset);
            }
        }
    }
}

macro_rules! once {
    ($($arg:tt)*) => {{
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!($($arg)*));
    }};
}

/// The scratch (or vertex-range) size `rects * factor * stride`, refusing
/// overflow instead of wrapping: a wrapped size would hand the GPU a tiny
/// buffer for a huge draw.
fn rects_scratch_len(rects: u64, factor: u64, stride: u64) -> Option<u64> {
    rects.checked_mul(factor)?.checked_mul(stride)
}

fn set(roots: &mut Vec<Root>, slot: u32, root: Root) {
    let slot = slot as usize;
    if roots.len() <= slot {
        roots.resize(slot + 1, Root::None);
    }
    roots[slot] = root;
}

impl State {
    pub(crate) fn reset(&mut self, pipeline: This) {
        self.clear();
        self.pipeline = pipeline as usize;
    }

    /// What dropping it and taking `State::default()` did, keeping the
    /// containers' capacity (`crate::host::Reuse`): the dynamic slots given
    /// back first, as [`Drop`] does, then each field in the order of its
    /// declaration, the order they were dropped in (what the slots showed,
    /// `held`, the state's place in the order of lists and the root slots'
    /// copies, goes after the slots).
    pub(crate) fn clear(&mut self) {
        use crate::host::Reuse;
        let State {
            hud_radar_group,
            half_target,
            null_flat_table,
            promo_deltas,
            promo_deltas_wide,
            promo_kept,
            promo_fast_use_at: _,
            pipeline,
            heaps,
            graphics,
            compute,
            vertex,
            index,
            targets,
            depth,
            targets_key,
            depth_state,
            targets_noted,
            topology,
            topology_set,
            target_handles,
            depth_handle,
            targets_set,
            target_views,
            depth_view,
            viewports,
            scissors,
            blend,
            stencil,
            depth_bounds,
            quad_mask,
            quad_classed,
            quad_bits,
            #[cfg(feature = "diagnostics")]
            quad_unused,
            #[cfg(feature = "diagnostics")]
            views,
            host_pipeline,
            host_depth_bias,
            host_roots,
            sent: _,
            host_heaps,
            heap_tables,
            dynamic,
            held,
            live,
            seen,
            root_uav_slots,
            table_slots,
            persistent,
            built_pool,
            lent,
            asked_plain: _,
            port_scratch: _,
            flat_native: _,
            native_lies: _,
            native_version: _,
            native_used: _,
            flat_check: _,
            singles,
            list_views,
            byte_views,
            own_cache_list,
            own_table_cache,
            tables_gone,
            transient_tables,
            transient_tables_v2,
            upload_blocks,
            part,
            scratch,
            memo,
            input_vertex,
            input_index,
            input_copies,
            host_input,
            local_drawn,
            local_dispatched,
            consts_gen,
            bind_cache,
            pipes_told: _,
            fixed,
        } = self;
        fixed.forget();
        if *local_drawn != 0 {
            DRAWN.0.fetch_add(*local_drawn, Ordering::Relaxed);
            *local_drawn = 0;
        }
        if *local_dispatched != 0 {
            DISPATCHED.0.fetch_add(*local_dispatched, Ordering::Relaxed);
            *local_dispatched = 0;
        }
        for &(heap, first, n) in dynamic.iter() {
            crate::descriptor::release_dynamic(heap, first, n);
        }
        *hud_radar_group = 0;
        *half_target = false;
        *null_flat_table = (0, 0);
        *promo_deltas = 0;
        *promo_deltas_wide = [0; 4];
        *promo_kept = KeepCache::default();
        *pipeline = 0;
        *heaps = [0; 2];
        graphics.reuse();
        compute.reuse();
        *vertex = [VertexView::default(); 32];
        *index = IndexView::default();
        targets.reuse();
        *depth = 0;
        *targets_key = 0;
        *depth_state = 0;
        *targets_noted = None;
        *topology = 0;
        *topology_set = false;
        target_handles.reuse();
        *depth_handle = 0;
        *targets_set = false;
        target_views.reuse();
        *depth_view = None;
        viewports.reuse();
        scissors.reuse();
        *blend = None;
        *stencil = None;
        *depth_bounds = None;
        *quad_mask = None;
        *quad_classed = None;
        *quad_bits = 0;
        #[cfg(feature = "diagnostics")]
        {
            *quad_unused = false;
        }
        #[cfg(feature = "diagnostics")]
        views.reuse();
        *host_pipeline = 0;
        *host_depth_bias = None;
        *host_roots = [0; 2];
        *host_heaps = [0; 2];
        *heap_tables = [(0, [0; 2], 0); 2];
        dynamic.reuse();
        held.reuse();
        live.end();
        seen.clear();
        root_uav_slots.reuse();
        // (Kept with bounded vectors' room: a list reset forgets them.)
        table_slots.iter_mut().flatten().for_each(SlotTable::forget);
        for (_, mut b) in persistent.drain() {
            b.reuse();
            if built_pool.len() < BUILT_POOL_MOST {
                built_pool.push(b);
            }
        }
        persistent.reuse();
        if let Some(b) = lent.as_mut() {
            b.reuse();
        }
        singles.0 = 0;
        singles.1.reuse();
        list_views.reuse();
        byte_views.reuse();
        *own_cache_list = 0;
        own_table_cache.reuse();
        *tables_gone = false;
        forget_transient_tables(transient_tables);
        forget_transient_tables_v2(transient_tables_v2);
        upload_blocks.reuse();
        *part = 0;
        scratch.clear();
        memo.forget();
        *input_vertex = None;
        *input_index = None;
        host_input.clear();
        input_copies.reuse();
        *consts_gen = [0; 2];
        bind_cache[0].valid = false;
        bind_cache[1].valid = false;
    }

    /// The list handed `[at, at + len)` out to the title (`list.rs`,
    /// `allocate_upload`).
    pub(crate) fn upload_block(&mut self, at: u64, len: u64) {
        self.upload_block_with(at, len, None);
    }

    /// [`State::upload_block`], with the block's place in a page of mapped memory the card reads, if it was cut
    /// from one (`crate::list::native_place`, `LARP_LIST_UPLOADS`; none otherwise): its buffer, the block's offset
    /// there and its card address.
    pub(crate) fn upload_block_with(&mut self, at: u64, len: u64, native: Option<(ID3D12Resource, u64, u64)>) {
        if len > 0 {
            let native_block = native.is_some();
            self.upload_blocks.push(UploadBlock { start: at, len, copy: native, native: native_block, held_by: 0 });
            self.bind_cache[0].valid = false;
            self.bind_cache[1].valid = false;
        }
    }

    /// Whether `address` lies in a block the list handed out.
    fn in_upload_block(&self, address: u64) -> bool {
        self.upload_blocks.iter().any(|b| b.start <= address && address - b.start < b.len)
    }

    /// For a root view at `address` inside a block the list handed out:
    /// the buffer of `list`'s upload memory that holds the block's bytes,
    /// the offset of `address` there, its host GPU address and the bytes
    /// of the block from there on. The bytes are filled when the list is
    /// submitted, once per block and host list.
    /// Returns `(offset, gpu_address)` into the upload block's scratch copy
    /// without cloning its `ID3D12Resource`.
    fn upload_view(&mut self, list: &HostList, address: u64) -> Option<(u64, u64)> {
        let block = self.upload_blocks.iter_mut().find(|b| b.start <= address && address - b.start < b.len)?;
        if block.copy.is_none() {
            let (buffer, offset, gpu, to) = list.scratch_view(block.len)?;
            list.defer_fill(to, block.start as *const u8, block.len as usize, crate::host::StepFrom::FillUpload);
            block.copy = Some((buffer.to_owned(), offset, gpu));
        }
        // (`LARP_LIST_UPLOADS`) a block in mapped memory is read where it is; each host list that binds it holds
        // the page's buffer until its reset (the submitted list's upload memory holds it too, until it has run).
        if block.native
            && block.held_by != list.id()
            && let Some((buffer, _, _)) = block.copy.as_ref()
        {
            list.keep(buffer);
            block.held_by = list.id();
        }
        let (_, offset, gpu) = block.copy.as_ref()?;
        let into = address - block.start;
        #[cfg(feature = "diagnostics")]
        {
            UPLOAD_VIEWS[0].fetch_add(1, Ordering::Relaxed);
            UPLOAD_VIEWS[1].fetch_add(block.len - into, Ordering::Relaxed);
        }
        Some((offset + into, gpu + into))
    }

    /// The title's topology; console-only ones become host lists (see
    /// [`crate::primitive`]).
    fn cache_topology(&mut self, topology: u32) -> bool {
        if self.topology_set && self.topology == topology {
            return false;
        }
        self.topology = topology;
        self.topology_set = true;
        true
    }

    pub(crate) fn set_topology(&mut self, list: &HostList, topology: u32) {
        if self.cache_topology(topology) {
            emit_topology(list, topology);
        }
    }

    pub(crate) fn set_pipeline(&mut self, pipeline: This) {
        let next = pipeline as usize;
        if self.pipeline != next || self.quad_mask.is_some() {
            self.bind_cache[0].valid = false;
            self.bind_cache[1].valid = false;
        }
        self.pipeline = next;
        // A pipeline set puts its own sample mask back on the four pixels of
        // the quad.
        #[cfg(feature = "diagnostics")]
        if std::mem::take(&mut self.quad_unused) {
            quad_count(QuadN::ResetUnused, 1);
        }
        self.quad_mask = None;
        self.quad_classed = None;
    }

    /// The title's quad sample mask (slot 142, vt+0x470): sixteen bits of
    /// sample enables for each pixel of a 2 x 2 quad, from the low bits up the
    /// pixels at (x even, y even), (x odd, y even), (x even, y odd) and (x odd,
    /// y odd) of the window. In place of the pipeline's sample mask until the
    /// next pipeline set. (The order of the four is inferred from the
    /// hardware's layout of these masks, not read in code.)
    pub(crate) fn set_quad_mask(&mut self, mask: u64) {
        if self.quad_mask != Some(mask) {
            self.bind_cache[0].valid = false;
        }
        self.quad_mask = Some(mask);
        self.quad_classed = None;
        #[cfg(feature = "diagnostics")]
        {
            quad_count(QuadN::Set, 1);
            if mask != u64::MAX {
                quad_count(QuadN::SetOther, 1);
                self.quad_unused = true;
            }
            quad_value_seen(mask);
        }
    }

    /// What the quad sample mask does to a draw with `p`.
    fn quad_class(&mut self, p: &HostPipeline) -> Quad {
        let Some(mask) = self.quad_mask else {
            return Quad::Whole;
        };
        // The mask and the pipeline's samples and sample mask say it all: kept
        // until the title sets either.
        let key = std::ptr::from_ref(p) as usize;
        if let Some((k, class)) = self.quad_classed
            && k == key
        {
            return class;
        }
        let class = Self::quad_class_of(mask, p);
        self.quad_classed = Some((key, class));
        class
    }

    fn quad_class_of(mask: u64, p: &HostPipeline) -> Quad {
        // Only the target's samples count: bit 0 alone for one sample.
        let all = if p.samples >= 16 { 0xffff } else { (1u32 << p.samples) - 1 };
        let fields = [0, 1, 2, 3].map(|i| (mask >> (16 * i)) as u32 & all);
        if fields.iter().all(|&f| f == p.sample_mask & all) {
            return Quad::Whole;
        }
        let pixels = fields.iter().enumerate().fold(0, |b, (i, &f)| b | u32::from(f != 0) << i);
        Quad::Pixels(pixels, fields.iter().any(|&f| f != 0 && f != all))
    }

    /// A draw with the bound pipeline whose quad sample mask enables no pixel
    /// and whose first stage stores nothing: it is not recorded (no pixel of
    /// it exists, and its vertices leave nothing behind).
    fn masked_out(&mut self) -> bool {
        if self.quad_mask.is_none() {
            return false;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        let out = matches!(self.quad_class(p), Quad::Pixels(0, _))
            && !p.stages.first().is_some_and(|s| s.translated().stores || s.translated().stores_images);
        #[cfg(feature = "diagnostics")]
        if out {
            quad_count(QuadN::Skipped, 1);
            self.quad_used();
        }
        out
    }

    /// The host pipeline a draw with `p`, the bound pipeline's, runs with:
    /// its quad mask variant (`crate::pipeline::quad_pipeline`) when the quad
    /// sample mask leaves out pixels of the quad, with their bits for its
    /// pixel stage; `p` itself otherwise, and while the variant is being made
    /// or when it cannot be (drawn whole, as without the mask).
    fn quad_pipeline<'p>(&mut self, p: &'p HostPipeline) -> &'p HostPipeline {
        #[cfg(feature = "diagnostics")]
        if self.quad_mask.is_some() {
            self.quad_used();
        }
        let Quad::Pixels(pixels, _partial) = self.quad_class(p) else {
            return p;
        };
        #[cfg(feature = "diagnostics")]
        {
            quad_count(QuadN::Pixels0 as usize + pixels.count_ones() as usize, 1);
            if _partial {
                quad_count(QuadN::Partial, 1);
            }
        }
        match crate::pipeline::quad_pipeline(self.pipeline as This) {
            // (the same geometry stage, or none, as the draw was checked for)
            Some(v) if v.rects == p.rects && v.mesh == p.mesh => {
                #[cfg(feature = "diagnostics")]
                quad_count(QuadN::Variant, 1);
                self.quad_bits = pixels;
                v
            }
            _ => {
                #[cfg(feature = "diagnostics")]
                quad_count(QuadN::Whole, 1);
                p
            }
        }
    }

    /// Diagnostics: a draw used the quad sample mask set last.
    #[cfg(feature = "diagnostics")]
    fn quad_used(&mut self) {
        if std::mem::take(&mut self.quad_unused) {
            quad_count(QuadN::UsedSets, 1);
        }
    }

    pub(crate) fn set_heaps(&mut self, heaps: &[This]) {
        let mut next = [0usize; 2];
        for &h in heaps {
            if !h.is_null() {
                let samplers = crate::descriptor::heap(h).samplers();
                next[usize::from(samplers)] = h as usize;
            }
        }
        if self.heaps != next {
            forget_transient_tables(&mut self.transient_tables);
            forget_transient_tables_v2(&mut self.transient_tables_v2);
            self.heaps = next;
            self.heap_tables = Default::default();
            self.bind_cache[0].valid = false;
            self.bind_cache[1].valid = false;
        }
    }

    fn roots(&mut self, compute: bool) -> &mut Vec<Root> {
        if compute {
            &mut self.compute
        } else {
            &mut self.graphics
        }
    }

    /// The title binds the view table at `handle` at root parameter `slot`:
    /// the slot takes what describes it (`crate::tablefill`). A table the
    /// thread has just filled is a new table with that fill's layout,
    /// whatever the slot had. With no fill before it, the address the slot
    /// had last is the table it had (the title binds a table again with no
    /// fill only within the list it filled it in) and nothing changes;
    /// another address is a persistent table's or nothing described it,
    /// and a slot nothing described asks again at its next bind (the
    /// persistent tables are read once the title has made them).
    pub(crate) fn set_table(&mut self, compute: bool, slot: u32, handle: u64) {
        self.set_table_with(compute, slot, handle, crate::tablefill::noted(handle));
    }

    /// [`State::set_table`] with the layout of the table's fill given by the caller (`noted`; none: no fill of
    /// the thread's before this bind), not taken from the thread's note of its last fill.
    pub(crate) fn set_table_with(&mut self, compute: bool, slot: u32, handle: u64, noted: Option<u64>) {
        self.set_table_noted(compute, slot, handle, noted);
        // `crate::port`: with no translating thread the state is the title's thread's own: the words of a table
        // just filled are taken here, under the state's own place in the order of lists.
        if let Some(layout) = noted
            && crate::port::on()
        {
            let scope = self.live.begin();
            let mut words = std::mem::take(&mut self.port_scratch);
            words.clear();
            if crate::port::fill(self.heaps[0] as u64, handle, layout, scope, &mut words).is_some()
                && let Some(at) = self.table_slots[usize::from(compute)].get_mut(slot as usize)
                && at.table == handle
            {
                at.built.port.clear();
                at.built.port.extend_from_slice(&words);
                at.placed(&words);
            }
            self.port_scratch = words;
        }
    }

    /// Remake (`crate::port::Gather`): the list's view heap, with the state live from here: what a gather of a
    /// table's words reads with, before its first decode.
    pub(crate) fn gather_heap(&mut self) -> u64 {
        self.live.begin();
        self.heaps[0] as u64
    }

    /// Remake (`crate::port::Gather`, `LARP_REMAKE_WORDS`): the table at `handle`, filled just now as `layout`
    /// lays it out, bound at root parameter `slot` with the words its fill gathered (`words`, as
    /// [`crate::port::fill`] leaves them): [`State::set_table_with`] with the words given, not taken from the
    /// table's records.
    pub(crate) fn set_table_gathered(&mut self, compute: bool, slot: u32, handle: u64, layout: u64, words: &[u32]) {
        self.set_table_noted(compute, slot, handle, Some(layout));
        if let Some(at) = self.table_slots[usize::from(compute)].get_mut(slot as usize)
            && at.table == handle
        {
            at.built.port.clear();
            at.built.port.extend_from_slice(words);
            at.placed(words);
        }
    }

    /// [`State::set_table`] with the thread's fill note of the table as it was taken at the title's call
    /// (`crate::defer`), with no words taken (a list that writes its calls down notes them,
    /// [`State::port_words`]).
    pub(crate) fn set_table_noted(&mut self, compute: bool, slot: u32, handle: u64, noted: Option<u64>) {
        let ci = usize::from(compute);
        let slots = &mut self.table_slots[ci];
        let s = slot as usize;
        if slots.len() <= s {
            slots.resize_with(s + 1, SlotTable::default);
        }
        let at = &mut slots[s];
        at.used = true;
        let mut changed = false;
        if let Some(layout) = noted {
            // (Whether the list of the fill before stands: a build from it.)
            at.built.prior = at.built.made;
            (at.table, at.described, at.built.made) = (handle, Described::Transient(layout), false);
            // `crate::port`: the words of the fill before are not this one's.
            at.built.port.clear();
            at.native = None;
            changed = true;
        } else if at.table != handle || at.described == Described::None {
            (at.table, at.described, at.built.made) = (handle, crate::tablefill::unfilled(handle), false);
            at.built.port.clear();
            at.native = None;
            changed = true;
        }
        let roots = self.roots(compute);
        if !changed && roots.get(s) != Some(&Root::Table(handle)) {
            changed = true;
        }
        set(roots, slot, Root::Table(handle));
        if changed {
            self.bind_cache[ci].valid = false;
        }
    }

    /// `crate::port`: `words` are those of the table bound just now at root parameter `slot`, as its fill left
    /// them ([`crate::port::fill`]: they begin with the table's address): kept for the build of its list.
    /// `live`: the notes' place in the order of lists, live since before those words were taken; the state
    /// takes it for its own where it is the earlier (what the later held, the earlier holds), so the slots the
    /// words name stay with their views until this list's submission has run.
    pub(crate) fn port_words(&mut self, compute: bool, slot: u32, words: &[u32], live: &std::sync::Mutex<crate::descriptor::stage::Live>) {
        use crate::port::HEAD;
        let Some(at) = self.table_slots[usize::from(compute)].get_mut(slot as usize) else { return };
        let Some(head) = words.get(..HEAD) else { return };
        let table = u64::from(head[0]) | u64::from(head[1]) << 32;
        let len = HEAD + head[4].max(1) as usize + head[5] as usize + head[6] as usize;
        if at.table != table || at.built.made || !matches!(at.described, Described::Transient(_)) || words.len() < len {
            return;
        }
        at.built.port.clear();
        at.built.port.extend_from_slice(&words[..len]);
        at.placed(&words[..len]);
        let mut theirs = live.lock().unwrap_or_else(|e| e.into_inner());
        if theirs.serial() != 0 && (self.live.serial() == 0 || self.live.serial() > theirs.serial()) {
            std::mem::swap(&mut self.live, &mut *theirs);
            theirs.end();
        }
    }

    /// `crate::port`: `built` made the list of the table at root parameter as `described`, from the words
    /// `port` its fill left ([`crate::port::fill`]): every entry is one a list needs nothing of but its word,
    /// so no record is read, nothing is owed, and the list stands as one [`State::stand`] built. None if the
    /// words are not this table's with this heap (the walk builds the list); else what `stand` answers.
    /// (`tail`, `need_view`: as `stand` puts its list.)
    #[allow(clippy::too_many_arguments)]
    fn stand_ported(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        heap_key: usize,
        (table, described): (u64, Described),
        now: Counts,
        port: &[u32],
        (tail, need_view): (u64, bool),
        built: &mut Built,
    ) -> Option<Option<()>> {
        use crate::port::HEAD;
        use crate::tablefill::{self, N};
        let Described::Transient(layout) = described else { return None };
        let head = port.get(..HEAD)?;
        // The heap the words were read with is this bind's: its descriptor is the title's object.
        let heap0 = u64::from(head[2]) | u64::from(head[3]) << 32;
        if u64::from(head[0]) | u64::from(head[1]) << 32 != table || heap0 != self.heaps[0] as u64 {
            return None;
        }
        let (count, bytes) = (head[4], head[5] as usize);
        let len = count.max(1) as usize;
        debug_assert!(head[6] == 0, "a table with entries left to the walk built with none");
        built.made = false;
        built.prior = false;
        built.entries.clear();
        built.bytes.clear();
        let Some(read) = tablefill::entries(described, &mut built.entries) else { return Some(None) };
        if read != count || built.entries.len() != head[7] as usize || port.len() < HEAD + len + bytes {
            return None;
        }
        built.words.clear();
        built.words.extend_from_slice(&port[HEAD..HEAD + len]);
        built.promo_cache.clear();
        built.at.clear();
        built.at.resize(len, 0);
        built.records.clear();
        built.records.resize(built.entries.len(), None);
        for (i, e) in built.entries.iter_mut().enumerate() {
            let k = (*e & tablefill::INDEX) as usize;
            let word = built.words[k];
            let own = if word & PORT_PLACE != 0 { Own::Place } else { Own::None };
            built.at[k] = i as u16 + 1;
            *e = walked(*e, &Entry { word, owed: false, lasts: Lasts::List, own });
        }
        built.bytes.extend(port[HEAD + len..HEAD + len + bytes].iter().map(|&k| k as TableSlot));
        built.found.clear();
        built.owe();
        let Some(place) = self.put_tail(list, heap_key, host, &built.words, tail, need_view) else { return Some(None) };
        (built.chunk, built.offset, built.gpu, built.room) = place;
        built.rows = held_rows(built.words.len(), tail);
        (built.part, built.list, built.live, built.heap, built.writes) = (self.part, list.id(), self.live.serial(), heap_key, 0);
        built.title_null = host.title_null();
        (built.counts, built.count, built.layout, built.made) = (now, count, layout, true);
        built.ported = true;
        tablefill::add(N::BuiltTransient, 1);
        tablefill::add(N::Entries, built.entries.len() as u64);
        tablefill::add(N::Bytes, built.bytes.len() as u64);
        Some(Some(()))
    }

    pub(crate) fn set_view(&mut self, compute: bool, slot: u32, address: u64, size: u64) {
        let ci = usize::from(compute);
        let next = Root::View(address, size);
        let roots = self.roots(compute);
        if roots.get(slot as usize) != Some(&next) {
            set(roots, slot, next);
            self.bind_cache[ci].valid = false;
        }
    }

    pub(crate) fn set_constants(&mut self, compute: bool, slot: u32, values: &[u32], offset: u32) {
        let ci = usize::from(compute);
        let roots = self.roots(compute);
        let s = slot as usize;
        let mut changed = false;
        if !matches!(roots.get(s), Some(Root::Constants(_))) {
            set(roots, slot, Root::Constants(Vec::new()));
            changed = true;
        }
        if let Root::Constants(c) = &mut roots[s] {
            let start = offset as usize;
            let end = start + values.len();
            if c.len() < end {
                c.resize(end, 0);
                changed = true;
            }
            if c[start..end] != *values {
                c[start..end].copy_from_slice(values);
                changed = true;
            }
        }
        if changed {
            self.consts_gen[ci] = self.consts_gen[ci].wrapping_add(1);
        }
    }

    pub(crate) fn set_vertex_buffers(&mut self, start: u32, views: &[VertexView]) {
        self.input_vertex = None;
        for (i, v) in views.iter().enumerate() {
            if let Some(slot) = self.vertex.get_mut(start as usize + i) {
                *slot = *v;
            }
        }
    }

    pub(crate) fn clear_vertex_buffers(&mut self, start: u32, count: u32) {
        self.input_vertex = None;
        for slot in self.vertex.iter_mut().skip(start as usize).take(count as usize) {
            *slot = VertexView::default();
        }
    }

    pub(crate) fn set_index_buffer(&mut self, view: Option<&IndexView>) {
        self.input_index = None;
        self.index = view.copied().unwrap_or_default();
    }

    /// Render targets and depth, set on the host list at once.
    pub(crate) fn set_targets(&mut self, list: &HostList, handles: &[u64], depth: u64) {
        if crate::host::host().is_none() {
            return;
        }
        self.target_handles.clear();
        self.target_handles.extend_from_slice(handles);
        self.depth_handle = depth;
        self.targets_set = true;
        self.target_views.clear();
        for &h in handles {
            match crate::descriptor::rtv_record(h) {
                Some(record) => self.target_views.push(record),
                None => once!(
                    handle = format_args!("{h:#x}"),
                    "render target: no recorded view"
                ),
            }
        }
        self.depth_view = crate::descriptor::dsv_record(depth);
        if self.depth_view.is_some_and(|record| crate::resource::depth_and_unordered(record.resource)) {
            crate::resource::DEPTH_UNORDERED[1].fetch_add(1, Ordering::Relaxed);
        }
        self.targets_viewed(list);
    }

    /// `crate::defer`: [`State::set_targets`] with the view records as they were read at the
    /// title's call.
    pub(crate) fn set_targets_recorded(
        &mut self,
        list: &HostList,
        handles: &[u64],
        depth: u64,
        views: &[Option<crate::descriptor::RtvRecord>],
        depth_view: Option<crate::descriptor::RtvRecord>,
    ) {
        if crate::host::host().is_none() {
            return;
        }
        self.target_handles.clear();
        self.target_handles.extend_from_slice(handles);
        self.depth_handle = depth;
        self.targets_set = true;
        self.target_views.clear();
        self.target_views.extend(views.iter().flatten().copied());
        self.depth_view = depth_view;
        if self.depth_view.is_some_and(|record| crate::resource::depth_and_unordered(record.resource)) {
            crate::resource::DEPTH_UNORDERED[1].fetch_add(1, Ordering::Relaxed);
        }
        self.targets_viewed(list);
    }

    /// The targets the title set last, set on `list`: host views of the
    /// views its handles named then.
    fn targets_viewed(&mut self, list: &HostList) {
        let Some(host) = crate::host::host() else {
            return;
        };
        #[cfg(feature = "diagnostics")]
        CELLS_READ.with(|c| c.set((0, 0, 0)));
        self.targets_noted = None;
        self.bind_cache[0].valid = false;
        self.bind_cache[1].valid = false;
        // `LARP_HOST_DEDUPE=1`: the targets as their host textures and records; the same as the host list was given
        // last: not made and set again. (Not while the G-buffer is watched: it is noted in the loop below.)
        if hostcalls::dedupe() && !crate::gbuffer::watching() {
            let raw = |r: &crate::descriptor::RtvRecord| crate::resource::host_resource(r.resource).map_or(0, |t| t.as_raw() as usize);
            let f = self.fixed.at(list);
            let same = f.targets.as_ref().is_some_and(|(had, had_depth)| {
                had.len() == self.target_views.len()
                    && had.iter().zip(&self.target_views).all(|(h, r)| h.1 == *r && h.0 == raw(r))
                    && match (had_depth, &self.depth_view) {
                        (None, None) => true,
                        (Some(h), Some(r)) => h.1 == *r && h.0 == raw(r),
                        _ => false,
                    }
            });
            if same {
                return;
            }
            let (had, had_depth) = f.targets.get_or_insert_with(|| (Vec::new(), None));
            had.clear();
            had.extend(self.target_views.iter().map(|r| (raw(r), *r)));
            *had_depth = self.depth_view.map(|r| (raw(&r), r));
        }
        self.targets.clear();
        self.half_target = false;
        let mut rtvs = std::mem::take(&mut self.scratch.rtvs);
        rtvs.clear();
        let mut halves: [usize; 2] = [0, 0];
        let watch_gbuffer = crate::gbuffer::watching();
        let mut gbuffer = ([0u32; 9], [0usize; 8]);
        for record in &self.target_views {
            let Some((texture, bounds)) = crate::resource::host_resource_with_bounds(record.resource) else {
                // A typed null view (or a target without a host copy) still
                // takes its slot: left out, the next live target would move
                // into it and the pixel shader's outputs reach the wrong
                // targets.
                // shortcut: a view without a description or a format has no
                // null view to stand for it and is left out, as before.
                let null = record
                    .desc()
                    .filter(|d| d.Format.0 != 0 && d.ViewDimension.0 != 0);
                if let Some(desc) = null {
                    rtvs.push(host.rtv(rtvs.len() as u32, None, Some(&desc)));
                }
                continue;
            };
            halves[usize::from(crate::ui_half::is_halved(texture))] += 1;
            self.targets.push(record.resource as usize);
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            if watch_gbuffer && let Some(slot) = gbuffer.0.get_mut(rtvs.len()) {
                *slot = record
                    .desc()
                    .map(|d| d.Format)
                    .filter(|f| f.0 != 0)
                    .unwrap_or_else(|| unsafe { texture.GetDesc() }.Format)
                    .0 as u32;
                gbuffer.1[rtvs.len()] = record.resource as usize;
            }
            rtvs.push(host.rtv_with_bounds(rtvs.len() as u32, Some(texture), Some(bounds), record.desc().as_ref()));
        }
        self.depth = 0;
        self.depth_state = DEPTH_WRITE;
        let dsv = self.depth_view.and_then(|record| {
            let texture = crate::resource::host_resource(record.resource)?;
            let depth_desc = record.depth_desc();
            let handle = host.dsv(texture, depth_desc.as_ref())?;
            halves[usize::from(crate::ui_half::is_halved(texture))] += 1;
            self.depth = record.resource as usize;
            self.depth_state = depth_state(texture, depth_desc.as_ref());
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(record.resource);
            Some(handle)
        });
        if watch_gbuffer {
            gbuffer.0[8] = u32::from(self.depth != 0);
            crate::gbuffer::targets_bound(&gbuffer.0, &gbuffer.1);
        }
        self.half_target = crate::ui_half::rescales(halves);
        self.targets_key = self.targets.iter().fold(self.depth as u64, |key, &t| key.rotate_left(17) ^ t as u64) << 2 | 2;
        // SAFETY: an open list; the views were just made.
        unsafe {
            list.list.OMSetRenderTargets(
                rtvs.len() as u32,
                (!rtvs.is_empty()).then_some(rtvs.as_ptr()),
                false,
                dsv.as_ref().map(std::ptr::from_ref),
            )
        };
        self.scratch.rtvs = rtvs;
    }

    /// The bound targets for a zone's name (`crate::cardzones`): the size
    /// of the first one's texture (the depth texture's with none), and how
    /// many there are.
    fn targets_name(&self) -> std::borrow::Cow<'static, str> {
        let first = self.targets.first().copied().or((self.depth != 0).then_some(self.depth));
        let Some(texture) = first.and_then(|t| crate::resource::host_resource(t as crate::object::This)) else {
            return "draws, no target".into();
        };
        // SAFETY: a live host texture.
        let desc = unsafe { texture.GetDesc() };
        let depth = if self.depth != 0 { " and depth" } else { "" };
        match self.targets.len() {
            0 => format!("draws {}x{}, depth only", desc.Width, desc.Height).into(),
            1 => format!("draws {}x{}, 1 target{depth}", desc.Width, desc.Height).into(),
            n => format!("draws {}x{}, {n} targets{depth}", desc.Width, desc.Height).into(),
        }
    }

    /// Viewports, scissors, the blend factor, stencil ref, and depth bounds:
    /// skip redundant D3D12 setter calls while keeping cached values for [`State::replay`].
    fn cache_viewports(&mut self, viewports: &[D3D12_VIEWPORT]) -> bool {
        if !self.viewports.is_empty() && viewports_eq(&self.viewports, viewports) {
            return false;
        }
        self.viewports.clear();
        self.viewports.extend_from_slice(viewports);
        true
    }

    pub(crate) fn set_viewports(&mut self, list: &HostList, viewports: &[D3D12_VIEWPORT]) {
        if self.cache_viewports(viewports) {
            crate::draw::viewports(list, viewports);
        }
    }

    fn cache_scissors(&mut self, rects: &[RECT]) -> bool {
        if !self.scissors.is_empty() && rects_eq(&self.scissors, rects) {
            return false;
        }
        self.scissors.clear();
        self.scissors.extend_from_slice(rects);
        true
    }

    pub(crate) fn set_scissors(&mut self, list: &HostList, rects: &[RECT]) {
        if self.cache_scissors(rects) {
            crate::draw::scissors(list, rects);
        }
    }

    fn cache_blend_factor(&mut self, factor: Option<&[f32; 4]>) -> bool {
        if let (Some(prev), Some(next)) = (self.blend, factor)
            && f32_array_eq(&prev, next)
        {
            return false;
        }
        self.blend = factor.copied();
        true
    }

    pub(crate) fn set_blend_factor(&mut self, list: &HostList, factor: Option<&[f32; 4]>) {
        if self.cache_blend_factor(factor) {
            crate::draw::blend_factor(list, factor);
        }
    }

    fn cache_stencil_ref(&mut self, reference: u32) -> bool {
        if self.stencil == Some(reference) {
            return false;
        }
        self.stencil = Some(reference);
        true
    }

    pub(crate) fn set_stencil_ref(&mut self, list: &HostList, reference: u32) {
        if self.cache_stencil_ref(reference) {
            crate::draw::stencil_ref(list, reference);
        }
    }

    fn cache_depth_bounds(&mut self, min: f32, max: f32) -> bool {
        if let Some(prev) = self.depth_bounds
            && f32_array_eq(&prev, &[min, max])
        {
            return false;
        }
        self.depth_bounds = Some([min, max]);
        true
    }

    pub(crate) fn set_depth_bounds(&mut self, list: &HostList, min: f32, max: f32) {
        if self.cache_depth_bounds(min, max) {
            crate::draw::depth_bounds(list, min, max);
        }
    }

    /// Work of the layer's recorded on the host list set its own compute root signature and
    /// pipeline (`crate::rt`): the next dispatch sets the title's again.
    pub(crate) fn host_compute_lost(&mut self) {
        self.host_pipeline = 0;
        self.host_depth_bias = None;
        self.host_roots[1] = 0;
        self.bind_cache[1].valid = false;
    }

    /// `list` is a new host list that continues the title's list (it was
    /// cut at a wait for a memory value, `crate::list::cut`): a new host
    /// list has nothing set, so what the title set so far is set again.
    /// The pipeline, the root signatures and the heaps are set by the next
    /// draw or dispatch (`bind`, which is told here that the host list has
    /// none); root arguments, vertex and index buffers are set by every
    /// draw anyway. The dynamic descriptor slots and the lists that name
    /// them stay: the parts before the cut have not run yet, and they are
    /// given back when the title's list has run or is reset.
    pub(crate) fn replay(&mut self, list: &HostList) {
        crate::cardzones::own(list, crate::cardzones::START);
        self.part += 1;
        // (A block in mapped memory, `LARP_LIST_UPLOADS`, is read where it is by every part.)
        for block in self.upload_blocks.iter_mut().filter(|b| !b.native) {
            block.copy = None;
        }
        self.set_again(list);
    }

    /// Something not of ours recorded into `list` and left it in a state of
    /// its own (NGX, `crate::dlss`): as for a new list ([`Self::replay`]),
    /// the next draw or dispatch sets the heaps, root signatures and
    /// pipeline, and the fixed-function state the title set is set again.
    pub(crate) fn after_foreign(&mut self, list: &HostList) {
        self.set_again(list);
    }

    /// The host list has none of the state the title set: the pipeline, root
    /// signatures and heaps are set by the next bind, the rest here.
    fn set_again(&mut self, list: &HostList) {
        self.set_again_with(list, false);
    }

    fn set_again_with(&mut self, list: &HostList, heaps_kept: bool) {
        // The host list has none of what was sent before.
        self.fixed.forget();
        self.host_pipeline = 0;
        self.host_depth_bias = None;
        self.host_roots = [0; 2];
        if !heaps_kept {
            self.host_heaps = [0; 2];
            list.views_unbound();
        }
        self.bind_cache[0].valid = false;
        self.bind_cache[1].valid = false;
        self.input_vertex = None;
        self.input_index = None;
        self.host_input.clear();
        if self.topology_set {
            emit_topology(list, self.topology);
        }
        if self.targets_set {
            self.targets_viewed(list);
        } else {
            // The title set none: none of ours stays set (the depth target
            // of the pass that draws a twin into its depth plane).
            // SAFETY: an open list.
            unsafe { list.list.OMSetRenderTargets(0, None, false, None) };
        }
        if !self.viewports.is_empty() {
            crate::draw::viewports(list, &self.viewports);
        }
        if !self.scissors.is_empty() {
            crate::draw::scissors(list, &self.scissors);
        }
        if let Some(factor) = self.blend {
            crate::draw::blend_factor(list, Some(&factor));
        }
        if let Some(reference) = self.stencil {
            crate::draw::stencil_ref(list, reference);
        }
        if let Some([min, max]) = self.depth_bounds {
            crate::draw::depth_bounds(list, min, max);
        }
    }

    /// The user-data value of a root argument, as translated shaders read
    /// it: a table's byte offset in its heap, a constant's value.
    fn user_value(&self, compute: bool, slot: u8, root: RootType, dword: u32) -> u32 {
        match (self.roots_ref(compute).get(usize::from(slot)), root) {
            (Some(Root::Table(handle)), RootType::Table) => match self.heap_of(*handle) {
                Some(heap) => (handle - heap.start) as u32,
                None => {
                    once!(
                        handle = format_args!("{handle:#x}"),
                        "descriptor table: outside the bound heaps, read as 0"
                    );
                    0
                }
            },
            (Some(Root::Constants(c)), RootType::Constants) => {
                c.get(dword as usize).copied().unwrap_or(0)
            }
            // The host's own ([`Self::host_word`]): no root argument.
            (_, RootType::Other(_)) => 0,
            _ => {
                once!(
                    slot,
                    ?root,
                    "root argument: a shader reads one the title did not set, it reads 0"
                );
                0
            }
        }
    }

    /// The title address of the ray-tracing structure the view at dword `dword` of the
    /// descriptor table of root parameter `slot` names (`crate::bvh::structure_view`).
    fn structure_view_address(&self, compute: bool, slot: u8, dword: u32) -> Option<u64> {
        let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
            return None;
        };
        crate::descriptor::view(table + u64::from(dword) * 4).as_ref().and_then(crate::bvh::structure_view)
    }

    /// A user-data dword the host computes for a translated shader
    /// (`larp_shader::emit::USER_MEMORY_BASE`, `USER_VIEW_ADDRESS`).
    fn host_word(
        &self,
        compute: bool,
        kind: u32,
        slot: u8,
        dword: u32,
        memory: Option<&crate::memory::Ready>,
    ) -> u32 {
        use larp_shader::emit::{
            USER_GROUP_BASE, USER_MEMORY_BASE, USER_PROMO_DELTAS, USER_PROMO_DELTAS_WIDE,
            USER_QUAD_MASK, USER_VIEW_ADDRESS, USER_VIEW_BIAS, USER_ZERO,
        };
        if kind == USER_PROMO_DELTAS {
            return self.promo_deltas;
        }
        if kind == USER_PROMO_DELTAS_WIDE {
            return self.promo_deltas_wide.get(dword as usize).copied().unwrap_or(0);
        }
        // Set between the parts of a large dispatch (`group_base`).
        if kind == USER_GROUP_BASE {
            return 0;
        }
        // Added to the row of every other user-data read on NVIDIA graphics stages (`USER_ZERO`).
        if kind == USER_ZERO {
            return 0;
        }
        // The pixels of the quad the draw enables ([`State::quad_pipeline`]).
        if kind == USER_QUAD_MASK {
            return self.quad_bits;
        }
        if kind == USER_MEMORY_BASE {
            return memory.map_or(0, |m| m.base);
        }
        if kind == USER_VIEW_BIAS {
            // ([`view_bias`]; a bind takes it with the list's memo,
            // `State::bind`.)
            return view_bias(self.roots_ref(compute), &self.upload_blocks, slot, |a| {
                crate::descriptor::host::find_in_list(a, 1).map(|s| shadow_bias(&s, a))
            });
        }
        if kind.wrapping_sub(larp_shader::emit::sites::USER_RTAS) < u32::from(larp_shader::emit::sites::RTAS_VIEWS) {
            // The host structure view a ray query traces (`bind` binds it); the shader
            // does not read the dword.
            return 0;
        }
        if kind != USER_VIEW_ADDRESS && kind != USER_VIEW_ADDRESS + 1 {
            once!(kind, "host value: a shader reads one this build does not know, it reads 0");
            return 0;
        }
        // The title address of the buffer view at that dword of the table,
        // or of the ray-tracing structure a view names (the passes that walk
        // structures read the view's address dwords as numbers).
        let view = match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4),
            _ => None,
        };
        let address = view
            .as_ref()
            .and_then(|view| {
                crate::descriptor::host::buffer_range(view)
                    .map(|range| range.0)
                    .or_else(|| crate::bvh::structure_view(view))
            })
            .unwrap_or(0);
        if address == 0 {
            once!(slot, dword, view = ?view, "buffer view address: a shader takes it of a view that is not there, it reads 0");
        }
        if kind == USER_VIEW_ADDRESS {
            address as u32
        } else {
            (address >> 32) as u32
        }
    }

    /// For a shader that reads title memory by address
    /// ([`crate::memory`]): its directory, fault notes and view slots,
    /// with the pages of the root views the list has set made ready.
    fn memory_ready(
        &mut self,
        list: &HostList,
        compute: bool,
        writes: bool,
    ) -> Option<crate::memory::Ready> {
        let heap = match self.heaps[0] {
            0 => None,
            h => crate::descriptor::heap(h as This).host(),
        }?;
        let mut addresses = std::mem::take(&mut self.scratch.addresses);
        let mut constants = std::mem::take(&mut self.scratch.constants);
        addresses.clear();
        constants.clear();
        for root in self.roots_ref(compute) {
            match root {
                Root::View(address, _) => addresses.push(*address),
                Root::Constants(values) => constants.extend_from_slice(values),
                _ => {}
            }
        }
        let ready = crate::memory::ready(list, heap, &addresses, &constants, writes);
        self.scratch.addresses = addresses;
        self.scratch.constants = constants;
        ready
    }

    /// The bound heap holding `handle`.
    fn heap_of(&self, handle: u64) -> Option<&'static crate::descriptor::Heap> {
        self.heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| h.index(handle).is_some())
    }

    /// Brings the host list up to date for a draw; false if the draw cannot
    /// run on the host.
    fn prepare(&mut self, list: &HostList, indexed: bool) -> bool {
        self.prepare_for(list, indexed, false)
    }

    /// As [`State::prepare`], for draws (`mesh` false) or mesh dispatches.
    fn prepare_for(&mut self, list: &HostList, indexed: bool, mesh: bool) -> bool {
        // `LARP_PIPE_SKIP=wide`: a draw inside an occlusion query is never skipped.
        crate::pipeline::make_set_query_open(list.queries().open());
        if crate::pipeline::is_skipped(self.pipeline as This) {
            return false;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        if p.compute || p.mesh != mesh {
            once!(mesh, "draw: a draw or mesh dispatch with another kind of pipeline is dropped");
            return false;
        }
        self.prepare_with_pipeline(list, p, indexed)
    }

    fn prepare_with_pipeline(&mut self, list: &HostList, p: &HostPipeline, indexed: bool) -> bool {
        if p.rects && self.topology != RECTANGLES {
            // Its geometry stage would turn each triangle into a rectangle.
            once!("rectangle pipeline: drawn with another topology");
        }
        let p = self.quad_pipeline(p);
        if !self.bind(list, p, false) {
            return false;
        }
        if !self.input_buffers(list, p.slots, indexed) {
            return false;
        }
        self.targets_used(list);
        #[cfg(feature = "diagnostics")]
        {
            use std::hash::{Hash, Hasher};
            let mut key = std::collections::hash_map::DefaultHasher::new();
            (&self.target_handles, self.depth_handle).hash(&mut key);
            crate::barriers::drawn(list, key.finish());
        }
        true
    }

    /// The vertex buffers the pipeline's input layout reads (`slots`) and,
    /// for an indexed draw, the index buffer, on the host list, each brought
    /// up to date when the list is submitted. Recorded where the title set
    /// them anew or what a recording rests on moved ([`InputKey`]); a draw
    /// that finds both as recorded notes its use of the copies and records
    /// nothing. False if the index buffer has no host copy (the draw is
    /// dropped).
    fn input_buffers(&mut self, list: &HostList, slots: u32, indexed: bool) -> bool {
        let l = &list.list;
        // Before the finds: a change they do not see moves the count after.
        let at = (list.refresh_key(), crate::descriptor::stage::buffer_seq(), crate::frame::current());
        let vertex_key = (at.0, at.1, at.2, slots);
        let index_key = (at.0, at.1, at.2, 0);
        let vertex_stands = self.input_vertex == Some(vertex_key);
        let index_stands = !indexed || self.input_index == Some(index_key);
        // What stands: its copies' use noted.
        for (index, shadow, address, len) in &self.input_copies {
            let (stands, who) = if *index { (indexed && index_stands, Who::Index) } else { (vertex_stands, Who::Vertex) };
            if stands {
                shadow.used_by(list, *address, *len, Ask::sized(who, *len));
            }
        }
        #[cfg(feature = "diagnostics")]
        INPUT_SETS[usize::from(vertex_stands && index_stands)].fetch_add(1, Ordering::Relaxed);
        if !vertex_stands {
            self.input_vertex = None;
            self.input_copies.retain(|c| c.0);
            // Whether every slot the layout reads got its host copy (one
            // without is asked again by the next draw).
            let mut whole = true;
            let mut views = [D3D12_VERTEX_BUFFER_VIEW::default(); 32];
            let mut count = 0;
            for (slot, (view, &v)) in views.iter_mut().zip(&self.vertex).enumerate() {
                if slots & 1 << slot == 0 {
                    continue;
                }
                count = slot + 1;
                if v.address == 0 || v.size == 0 {
                    continue;
                }
                // A vertex buffer inside a piece of streamed geometry at the card address the find
                // below gives too, from the range kept for this list, held by it (`LARP_NATIVE_ADDRESSES`).
                if let Some(gpu) =
                    self.memo.geometry.address(list, crate::pieces::GeometryView::Vertex, v.address, u64::from(v.size))
                {
                    *view = D3D12_VERTEX_BUFFER_VIEW { BufferLocation: gpu, SizeInBytes: v.size, StrideInBytes: v.stride };
                    continue;
                }
                let Some(shadow) = self.memo.find(v.address, u64::from(v.size), Asker::Vertex) else {
                    whole = false;
                    continue;
                };
                shadow.refresh(list, v.address, u64::from(v.size), Ask::sized(Who::Vertex, u64::from(v.size)));
                *view = D3D12_VERTEX_BUFFER_VIEW {
                    BufferLocation: shadow.gpu(v.address),
                    SizeInBytes: v.size,
                    StrideInBytes: v.stride,
                };
                self.input_copies.push((false, shadow.clone(), v.address, u64::from(v.size)));
            }
            if count > 0
                && !vertex_views_match(
                    &self.host_input.vertex,
                    self.host_input.vertex_count,
                    &views[..count],
                )
            {
                // SAFETY: an open list; the views name live host buffers.
                unsafe {
                    l.IASetVertexBuffers(0, Some(&views[..count]));
                }
                self.host_input.vertex[..count].copy_from_slice(&views[..count]);
                self.host_input.vertex_count = count as u8;
            }
            if whole {
                self.input_vertex = Some(vertex_key);
            }
        }
        if !index_stands {
            self.input_index = None;
            self.input_copies.retain(|c| !c.0);
            let v = self.index;
            // A 16- or 32-bit index buffer inside a piece of streamed geometry at the card address the find
            // below gives too, from the range kept for this list (`LARP_NATIVE_ADDRESSES`).
            let format = DXGI_FORMAT(v.format as i32);
            let native = {
                use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R16_UINT, DXGI_FORMAT_R32_UINT};
                let len = u64::from(v.size);
                match format {
                    DXGI_FORMAT_R16_UINT => {
                        self.memo.geometry.address(list, crate::pieces::GeometryView::Index16, v.address, len)
                    }
                    DXGI_FORMAT_R32_UINT => {
                        self.memo.geometry.address(list, crate::pieces::GeometryView::Index32, v.address, len)
                    }
                    _ => None,
                }
            };
            let (gpu, copy) = match native {
                Some(gpu) => (gpu, None),
                None => {
                    let Some(shadow) = self.memo.find(v.address, u64::from(v.size), Asker::Index) else {
                        return false;
                    };
                    shadow.refresh(list, v.address, u64::from(v.size), Ask::sized(Who::Index, u64::from(v.size)));
                    (shadow.gpu(v.address), Some(shadow.clone()))
                }
            };
            let view = D3D12_INDEX_BUFFER_VIEW { BufferLocation: gpu, SizeInBytes: v.size, Format: format };
            if !index_view_match(self.host_input.index, view) {
                // SAFETY: an open list; the view names a live host buffer.
                unsafe { l.IASetIndexBuffer(Some(&view)) };
                self.host_input.index = Some(view);
            }
            if let Some(shadow) = copy {
                self.input_copies.push((true, shadow, v.address, u64::from(v.size)));
            }
            self.input_index = Some(index_key);
        }
        true
    }

    /// The render targets and the depth texture noted as the draw uses
    /// them (`HostList::uses`: the title's barriers have them in the
    /// layouts it needs), unless the list's last uses are as the last note
    /// of these targets left them.
    fn targets_used(&mut self, list: &HostList) {
        #[cfg(feature = "diagnostics")]
        use crate::descriptor::host::drawstat;
        const RENDER_TARGET: u32 = 0x4;
        let depth_state = if self.depth == 0 { 0 } else { self.depth_state };
        if self.targets_noted == Some((list.uses_key(), depth_state)) {
            #[cfg(feature = "diagnostics")]
            {
                drawstat::add(drawstat::TARGETS_SKIPPED, 1);
                self.check_targets(list, RENDER_TARGET, depth_state);
            }
            return;
        }
        for &t in &self.targets {
            crate::list::uses(list, t as This, RENDER_TARGET);
        }
        if self.depth != 0 {
            crate::list::uses(list, self.depth as This, depth_state);
        }
        self.targets_noted = Some((list.uses_key(), depth_state));
        #[cfg(feature = "diagnostics")]
        drawstat::add(drawstat::TARGETS_NOTED, 1);
    }

    /// Diagnostics builds, at skipped notes: each target and the
    /// depth texture looked up in the list's last uses; one whose last use
    /// is another than the draw's counted, the first 16 said.
    #[cfg(feature = "diagnostics")]
    fn check_targets(&self, list: &HostList, target_state: u32, depth_state: u32) {
        use crate::descriptor::host::drawstat;
        let wanted = self
            .targets
            .iter()
            .map(|&t| (t, target_state))
            .chain((self.depth != 0).then_some((self.depth, depth_state)));
        for (t, state) in wanted {
            let Some(copy) = crate::resource::host_copy_made(t as This) else { continue };
            drawstat::add(drawstat::TARGETS_COMPARED, 1);
            let want = crate::host::use_class(crate::host::legal_for(copy.flags(), state));
            let found = list.last_use(&copy);
            if found == Some(want) {
                continue;
            }
            drawstat::add(drawstat::TARGETS_DIFFERENT, 1);
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 16 {
                tracing::warn!(
                    texture = format_args!("{t:#x}"),
                    wanted = format_args!("{want:#x}"),
                    found = ?found,
                    key = ?list.uses_key(),
                    "bind path check: a draw skipped the note of its targets with a target last used otherwise (the \
                     first 16 are said)"
                );
            }
        }
    }

    /// A descriptor a shader reads through a table: its host slot made if
    /// it changed, constant data copied, textures made readable.
    /// What draws and dispatches share: heaps, our root signature, the
    /// pipeline, and per stage the user data, root views and the
    /// descriptors its tables hold.
    /// False if the draw or dispatch must not run: a root SRV it reads
    /// could not be given a view.
    pub(crate) fn bind(&mut self, list: &HostList, p: &HostPipeline, compute: bool) -> bool {
        self.bind_with_dispatch_scope(list, p, compute, false)
    }

    // `resource_free` (a dispatch whose shaders read and write no resource, known from the
    // translator's store provenance) and the provenance uses below only with
    // `LARP_STORE_PROVENANCE=1`.
    fn bind_with_dispatch_scope(&mut self, list: &HostList, p: &HostPipeline, compute: bool, resource_free: bool) -> bool {
        let use_provenance = crate::perf_flags::store_provenance();
        if crate::uber_guard::enabled() && p.stages.iter().any(|stage| {
            let t = stage.translated();
            if use_provenance {
                t.host.store_provenance.writes_any_unknown_buffer()
            } else {
                t.stores_by_address || t.replaced
                    || (t.stores && stage.plan.tables.iter().any(|table| !table.indexed.is_empty()))
            }
        }) {
            list.uber_unknown_write();
        }
        if crate::t4::enabled() {
            let &(prep, unproven) = p.t4_shader_facts.get_or_init(|| {
                use crate::pipeline::replaced::{Stores, classify};
                let prep = p.compute && p.stages.iter().any(|stage| crate::t4::preparation(&stage.shader.hash));
                let unproven = p.stages.iter().any(|stage| {
                    let t = stage.translated();
                    if use_provenance {
                        let stores = &t.host.store_provenance;
                        // Keep the buffer-writer veto for the separate T4 queue.
                        // The exact destinations serve single-queue copyback.
                        stores.writes_any_unknown_buffer()
                            || stores.writes_root_uav()
                            || stores.store_flags & larp_shader::emit::StoreProvenance::STORES_FIXED_TABLE_BUF != 0
                    } else if t.replaced {
                        t.dxil_bytes(&stage.shader).and_then(|bytes| classify(&bytes)) != Some(Stores::Image)
                    } else {
                        t.stores_by_address || t.stores
                    }
                });
                (prep, unproven)
            });
            list.t4_note_shader(prep, unproven);
        }
        let _zone = larp_tracy::zone_fine!("draw: bind (pipeline, roots, tables)");
        // flush pending title/RT/copy barriers right before GPU work.
        // Compute dispatches narrow pure-shading SyncAfter to SYNC_COMPUTE_SHADING
        // and defer graphics shading sync until the next draw/copy/close.
        if compute {
            crate::barriers::flush_for_shader_dispatch(list, resource_free);
        } else {
            crate::barriers::flush(list);
        }
        // Scope thread-local weak shadow lookups (`descriptor::host::find_in_list`)
        // to this list while binding this draw/dispatch (zero TLS traffic when off).
        let _memo = crate::descriptor::host::copy_memo()
            .then(|| crate::descriptor::host::memo_scope(std::ptr::from_ref(list) as usize));
        // The pass that gave a depth plane what shaders wrote to its twin
        // (`HostList::twin_out`) left the list with state of its own.
        match list.pass_state_left() {
            crate::host::PassLeft::Nothing => {}
            left => self.set_again_with(list, left == crate::host::PassLeft::HeapsKept),
        }
        // (bandaid `LARP_CARD_MARKS=lists`: no mark at a draw or dispatch.)
        if crate::cardzones::lists_only() {
        } else if compute || crate::cardzones::draws_by_pipeline() {
            crate::cardzones::mark(list, p.pso.as_raw() as u64, || crate::cardzones::pipeline(p));
        } else {
            crate::cardzones::mark(list, self.targets_key | 2, || self.targets_name());
        }
        let ci = usize::from(compute);
        #[cfg(not(feature = "diagnostics"))]
        let fast_bind = fast_bind_enabled() && p.fast_bind_const_only && p.stages.len() <= 2;
        #[cfg(not(feature = "diagnostics"))]
        if fast_bind {
            let pso = p.pso.as_raw() as usize;
            let root = p.root.as_raw() as usize;
            let c = &mut self.bind_cache[ci];
            if c.valid
                && c.pso == pso
                && (!crate::perf_flags::resident_pso() || c.host == std::ptr::from_ref(p) as usize)
                && c.root == root
                && self.host_pipeline == pso
                && self.host_roots[ci] == root
                && self.host_heaps == self.heaps
                && c.heaps == self.heaps
                && c.quad_bits == self.quad_bits
                && c.list_id == list.id()
                && c.refresh_key == list.refresh_key()
                && c.texture_writes == list.texture_writes()
                && c.live_serial == self.live.serial()
                && c.moved == crate::descriptor::stage::moved()
                && c.opened == crate::bufobj::opened()
                && c.seq == crate::descriptor::stage::seq()
                && c.table_writes == crate::tablefill::any_writes()
                && c.frame == crate::frame::current()
            {
                if let Some(bias) = p.depth_bias {
                    if self.host_depth_bias != Some(bias)
                        && let Some(list9) = list.list9.as_ref()
                    {
                        // SAFETY: the bound PSO was created with dynamic depth bias on this device.
                        unsafe { list9.RSSetDepthBias(bias[0], bias[1], bias[2]) };
                        self.host_depth_bias = Some(bias);
                    }
                } else {
                    self.host_depth_bias = None;
                }
                let cur_gen = self.consts_gen[ci];
                if c.consts_gen != cur_gen {
                    let roots = if compute { &self.compute } else { &self.graphics };
                    for (stage_i, stage) in p.stages.iter().enumerate() {
                        if let Some((param, _)) = stage.user_data
                            && !stage.const_user_data.is_empty()
                        {
                            let cached = &mut c.stage_values[stage_i];
                            for &(idx, slot, dword) in &stage.const_user_data {
                                cached[idx as usize] = match roots.get(usize::from(slot)) {
                                    Some(Root::Constants(vals)) => vals.get(dword as usize).copied().unwrap_or(0),
                                    _ => 0,
                                };
                            }
                            // SAFETY: an open list; `cached` covers `param`.
                            unsafe { self.sent.constants(list, compute, param, cached) };
                        }
                    }
                    c.consts_gen = cur_gen;
                }
                if larp_core::phase::parity_active() {
                    self.record_parity_bind(p, compute);
                }
                return true;
            }
        }
        #[cfg(not(feature = "diagnostics"))]
        let snap = if fast_bind {
            Some((
                list.id(),
                list.refresh_key(),
                list.texture_writes(),
                crate::descriptor::stage::moved(),
                crate::bufobj::opened(),
                crate::descriptor::stage::seq(),
                crate::tablefill::any_writes(),
                crate::frame::current(),
            ))
        } else {
            None
        };
        self.bind_cache[ci].valid = false;
        let l = &list.list;
        CAST_USE.with_borrow_mut(CastUse::clear);
        #[cfg(feature = "diagnostics")]
        self.watch_picks(p, compute);
        // Heaps first: a root signature with directly indexed heaps must be
        // set after them.
        let heaps_reset = self.host_heaps != self.heaps;
        if heaps_reset {
            let mut heaps: [Option<ID3D12DescriptorHeap>; 2] = [None, None];
            let mut n = 0usize;
            let mut ring = None;
            for &h in &self.heaps {
                if h != 0
                    && let Some(host_heap) = crate::descriptor::heap(h as This).host()
                {
                    list.keep(&host_heap.heap);
                    if ring.is_none() {
                        ring = host_heap.plane_ring();
                    }
                    if n < heaps.len() {
                        heaps[n] = Some(host_heap.heap.clone());
                        n += 1;
                    }
                }
            }
            // SAFETY: an open list and shader-visible heaps.
            unsafe { l.SetDescriptorHeaps(&heaps[..n]) };
            list.note_views_bound(ring);
            self.host_heaps = self.heaps;
            self.host_roots = [0; 2];
        }
        let root = p.root.as_raw() as usize;
        if self.host_roots[usize::from(compute)] != root {
            // SAFETY: an open list and a live root signature.
            unsafe {
                if compute {
                    l.SetComputeRootSignature(&p.root);
                } else {
                    crate::pipeline::gfx_canon::root_set(self.host_roots[0], heaps_reset, p.gfx_canon);
                    l.SetGraphicsRootSignature(&p.root);
                }
            }
            self.host_roots[usize::from(compute)] = root;
            self.sent.begin(compute);
        }
        // By host object: a title pipeline released and another made at its
        // address is another host pipeline (the list keeps the old one).
        let changed_pipeline = self.host_pipeline != p.pso.as_raw() as usize;
        if changed_pipeline {
            // SAFETY: an open list and a live pipeline.
            unsafe { l.SetPipelineState(&p.pso) };
            self.host_pipeline = p.pso.as_raw() as usize;
            self.host_depth_bias = None;
            // `LARP_BIND_LEAN=1`: once per host list and pipeline (the list's own sets do the same with a lock at
            // every change: thousands a frame).
            let told = bind_lean() && {
                let id = list.id();
                if self.pipes_told.0 != id {
                    self.pipes_told.0 = id;
                    self.pipes_told.1.clear();
                }
                !self.pipes_told.1.insert(p.pso.as_raw() as usize)
            };
            if !told {
                // The title may release the pipeline before it submits the list.
                list.keep_pipeline(&p.pso, &p.root, &p.name);
            }
        }
        // Binding a PSO resets its bias; two title variants can also share the bound PSO.
        if let Some(bias) = p.depth_bias
            && (changed_pipeline || self.host_depth_bias != Some(bias))
            && let Some(list9) = list.list9.as_ref()
        {
            // SAFETY: the bound PSO was created with dynamic depth bias on this device.
            unsafe { list9.RSSetDepthBias(bias[0], bias[1], bias[2]) };
            self.host_depth_bias = Some(bias);
        }
        let planned = bind_plan();
        for (stage_i, stage) in p.stages.iter().enumerate() {
            // `LARP_BIND_PLAN`: the stage's steps, with which the bind reads its user-data values and root
            // views from one block, not from the program's translation and the stage's vectors.
            let steps = if planned != 0 { Some(stage.steps()).filter(|s| s.usable) } else { None };
            // The translator's store provenance (`LARP_STORE_PROVENANCE=1` only).
            let provenance = crate::perf_flags::store_provenance().then(|| &stage.translated().host.store_provenance);
            // The translation is read only where the steps do not answer: T12, 1.3 ms a frame of the
            // builders went to reaching it at every stage of every bind.
            let (stores, stores_by_address, packed_shifts) = match steps {
                Some(s) => (s.stores, s.stores_by_address, s.packed_shifts),
                None => {
                    let t = stage.translated();
                    (t.stores, t.stores_by_address, t.packed_shifts)
                }
            };
            let plan = &stage.plan;
            // Diagnostics, with the fed heap's check: what the stage's roots
            // and tables ask of the fed heap is this program's.
            #[cfg(feature = "diagnostics")]
            let _fed = crate::heapfeed::Binding::stage(stage.shader.stage, &stage.shader.hash);
            #[cfg(feature = "diagnostics")]
            if plan.memory || plan.structures {
                crate::bvh::walker_bound(&stage.shader.hash);
            }
            if stage.walks_listed {
                crate::rt::walks_bound(&stage.shader.hash);
            }
            // Structures it picks from the view heap: kept for the list, or the dispatch is
            // dropped before the host side is ready.
            if stage.heap_structures && !crate::rt::heap_structures(list, &stage.shader.hash) {
                return false;
            }
            // A program that reads title memory by address and traces no host structure walks
            // the console's structures, which nothing builds.
            if plan.memory && !plan.structures {
                crate::rt::walks_unbuilt(&stage.shader.hash);
            }
            STORES.set(stores);
            #[cfg(feature = "diagnostics")]
            crate::nullviews::begin();
            // A stage that reads a view descriptor through a table reads
            // its view tables through lists (`t<SLOT_TABLES>` and/or `space3`/`space2`).
            let mut made = std::mem::take(&mut self.scratch.made);
            let mut flat_vas = std::mem::take(&mut self.scratch.flat_vas);
            let mut table_ats = std::mem::take(&mut self.scratch.table_ats);
            let mut promo_vas = std::mem::take(&mut self.scratch.promo_vas);
            made.clear();
            flat_vas.clear();
            table_ats.clear();
            promo_vas.clear();
            self.native_used = false;
            let list_view = if plan.lists {
                match self.table_lists(list, (stage, packed_shifts), plan, compute, &mut made, &mut flat_vas, &mut table_ats) {
                    Some(view) => view,
                    None => {
                        made.clear();
                        made.push((0, u32::MAX));
                        None
                    }
                }
            } else {
                #[cfg(feature = "diagnostics")]
                if !plan.table_used.is_empty() {
                    crate::descriptor::host::drawstat::add(crate::descriptor::host::drawstat::LIST_NONE, 1);
                }
                self.sampler_tables(list, &plan.table_used, compute, provenance);
                None
            };
            #[cfg(feature = "diagnostics")]
            crate::nullviews::end(stage.shader.stage, &stage.shader.hash);
            STORES.set(true);
            if made.iter().any(|m| m.1 == u32::MAX) {
                self.scratch.made = made;
                self.scratch.flat_vas = flat_vas;
                self.scratch.table_ats = table_ats;
                self.scratch.promo_vas = promo_vas;
                once!(
                    "draw: dropped, its tables' lists could not be made (a table nothing described, no scratch memory or \
                     no free slot)"
                );
                return false;
            }
            self.promo_deltas = 0;
            self.promo_deltas_wide = [0; 4];
            if !stage.promo_cbvs.is_empty() {
                let wide = stage.promo_window;
                let max_delta = if wide { 4096u32 } else { 16u32 };
                let fast_use_at = self.promo_fast_use_at.0;
                let mut ok = true;
                for &(cbv, param) in &stage.promo_cbvs {
                    let resolved = if self.native_used {
                        self.resolve_promo_native(list, compute, cbv, param, wide)
                    } else {
                        self.resolve_promo_cbv(list, compute, &table_ats, cbv, param, wide, fast_use_at)
                    };
                    let Some((va, delta)) = resolved else {
                        ok = false;
                        break;
                    };
                    if va == 0 || !va.is_multiple_of(PROMO_ALIGN) || delta >= max_delta {
                        once!(cbv.reg, va, delta, wide, "space2 promo CBV VA is null/misaligned or delta out of range; draw dropped");
                        ok = false;
                        break;
                    }
                    if wide {
                        pack_promo_delta_wide(&mut self.promo_deltas_wide, cbv.reg, delta);
                    } else {
                        self.promo_deltas = pack_promo_delta(self.promo_deltas, cbv.reg, delta);
                    }
                    promo_vas.push((param, va));
                }
                if !ok {
                    self.scratch.made = made;
                    self.scratch.flat_vas = flat_vas;
                    self.scratch.table_ats = table_ats;
                    self.scratch.promo_vas = promo_vas;
                    return false;
                }
            }
            self.scratch.table_ats = table_ats;
            // What the shader stores through root views and raw addresses is copied back into title memory afterwards.
            // With `LARP_STORE_PROVENANCE=1` the translator's store provenance says
            // exactly whether root UAVs and raw memory are written.
            let writes = provenance.map_or(stores, |p| p.writes_root_uav());
            // Title memory by address: what the shader finds it by.
            let memory = if plan.memory {
                // A shader that stores only through its views declares no copy of title memory
                // by address written (every one was, each list: GBs a frame compared on the
                // CPU).
                let writes = provenance.map_or(stores && stores_by_address, |p| p.stores_raw_memory());
                let Some(ready) = self.memory_ready(list, compute, writes) else {
                    once!("draw: dropped, its shader reads title memory by address and no view heap holds its views");
                    return false;
                };
                Some(ready)
            } else {
                None
            };
            if let Some((param, dwords)) = stage.user_data {
                let mut values = std::mem::take(&mut self.scratch.values);
                values.clear();
                values.resize(dwords as usize, 0);
                // The values as the program's translation lists them.
                let listed_values = |this: &mut Self, values: &mut [u32]| {
                    for u in &stage.translated().host.user_data {
                        if u.root == RootType::Other(larp_shader::emit::USER_VIEW_BIAS) {
                            let roots = if compute { &this.compute } else { &this.graphics };
                            values[u.index as usize] = view_bias(roots, &this.upload_blocks, u.slot, |a| {
                                this.memo.find(a, 1, Asker::ViewBias).map(|s| shadow_bias(s, a))
                            });
                            continue;
                        }
                        if let RootType::Other(kind) = u.root {
                            values[u.index as usize] =
                                this.host_word(compute, kind, u.slot, u.dword, memory.as_ref());
                            continue;
                        }
                        let listed = made
                            .iter()
                            .find(|m| m.0 == u.slot && u.root == RootType::Table);
                        values[u.index as usize] = match listed {
                            Some(&(_, offset)) => offset,
                            None => this.user_value(compute, u.slot, u.root, u.dword),
                        };
                    }
                };
                match steps {
                    Some(s) => {
                        use crate::pipeline::host::Step;
                        for op in s.values() {
                            let value = match op.kind {
                                Step::TABLE => match made.iter().find(|m| m.0 == op.slot) {
                                    Some(&(_, offset)) => offset,
                                    None => self.user_value(compute, op.slot, RootType::Table, op.dword),
                                },
                                Step::CONSTANT => match self.roots_ref(compute).get(usize::from(op.slot)) {
                                    Some(Root::Constants(c)) => c.get(op.dword as usize).copied().unwrap_or(0),
                                    _ => self.user_value(compute, op.slot, RootType::Constants, op.dword),
                                },
                                // (There is no wide bias: the step's `extra` is not asked.)
                                Step::BIAS => {
                                    let roots = if compute { &self.compute } else { &self.graphics };
                                    view_bias(roots, &self.upload_blocks, op.slot, |a| {
                                        self.memo.find(a, 1, Asker::ViewBias).map(|s| shadow_bias(s, a))
                                    })
                                }
                                _ => self.host_word(compute, op.extra, op.slot, op.dword, memory.as_ref()),
                            };
                            values[usize::from(op.at)] = value;
                        }
                        if planned == 2 {
                            let mut theirs = vec![0; dwords as usize];
                            listed_values(self, &mut theirs);
                            let checked = PLAN_CHECKED[0].fetch_add(1, Ordering::Relaxed) + 1;
                            if checked.is_power_of_two() && checked >= 1 << 16 {
                                tracing::info!(
                                    checked,
                                    differed = PLAN_CHECKED[1].load(Ordering::Relaxed),
                                    "LARP_BIND_PLAN=check: stages whose user data by their steps was compared with what their translation gives"
                                );
                            }
                            if theirs != values {
                                if PLAN_CHECKED[1].fetch_add(1, Ordering::Relaxed) < 16 {
                                    tracing::error!(
                                        shader = %stage.shader.hash,
                                        ours = ?values,
                                        theirs = ?theirs,
                                        "LARP_BIND_PLAN=check: a stage's user data by its steps is not what its translation gives (the first 16 are said)"
                                    );
                                }
                                values.copy_from_slice(&theirs);
                            }
                        }
                    }
                    None => listed_values(self, &mut values),
                }
                // SAFETY: an open list; `values` covers the parameter.
                unsafe { self.sent.constants(list, compute, param, &values) };
                #[cfg(not(feature = "diagnostics"))]
                if fast_bind {
                    let dst = &mut self.bind_cache[ci].stage_values[stage_i];
                    dst.clear();
                    dst.extend_from_slice(&values);
                }
                self.scratch.values = values;
            }
            if let Some(param) = stage.layer_constants {
                let values = crate::tonemap::constants();
                crate::tonemap::DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if crate::hdr::join_asked() {
                    // `LARP_HDR_JOIN=1`: the root CBV `pipeline::host::hdr_layer_cbv` makes, its constants in
                    // the list's scratch.
                    let bytes = std::mem::size_of_val(&values);
                    let Some((gpu, mapped)) = list.scratch(bytes as u64) else {
                        once!("draw: dropped, no scratch space for the HDR layer CBV");
                        return false;
                    };
                    // SAFETY: the list owns this aligned upload allocation until GPU completion.
                    unsafe {
                        std::ptr::copy_nonoverlapping(values.as_ptr().cast::<u8>(), mapped, bytes);
                        self.sent.set(list, compute, param, Arg::Cbv, gpu);
                    }
                } else {
                    // SAFETY: an open list; `values` covers the parameter.
                    unsafe { self.sent.constants(list, compute, param, &values) };
                }
            }
            self.scratch.made = made;
            if !stage.flat_tables.is_empty() {
                let mut ok = true;
                for &(slot, param) in &stage.flat_tables {
                    let gpu = match flat_vas.iter().find(|m| m.0 == slot) {
                        Some(&(_, va)) => va,
                        None => match self.null_flat_table_gpu() {
                            Some(va) => va,
                            None => {
                                ok = false;
                                break;
                            }
                        },
                    };
                    if gpu == 0 || !gpu.is_multiple_of(PROMO_ALIGN) {
                        once!(slot, gpu, "space3 flat-table Root CBV VA is null or misaligned; draw dropped");
                        ok = false;
                        break;
                    }
                    // SAFETY: an open list; `gpu` is 256B aligned with >= 64 KiB scratch backing.
                    unsafe { self.sent.set(list, compute, param, Arg::Cbv, gpu) };
                }
                if !ok {
                    self.scratch.flat_vas = flat_vas;
                    self.scratch.promo_vas = promo_vas;
                    return false;
                }
            }
            self.scratch.flat_vas = flat_vas;
            for &(param, gpu) in &promo_vas {
                // SAFETY: an open list; `gpu` is 256B aligned with live backing held by `list`.
                unsafe { self.sent.set(list, compute, param, Arg::Cbv, gpu) };
            }
            self.scratch.promo_vas = promo_vas;
            if !stage.canon_unused_cbvs.is_empty() && (p.gfx_canon || !cs_canon_skip_zero_fill_enabled()) {
                let mut zero_va = 0u64;
                for &param in &stage.canon_unused_cbvs {
                    if self.sent.current_cbv(compute, param).is_some() {
                        if p.gfx_canon {
                            crate::pipeline::gfx_canon::unused_skipped(1);
                        }
                        continue;
                    }
                    if zero_va == 0 {
                        let Some(&(_, va)) = zero_cb() else {
                            return false;
                        };
                        zero_va = va;
                    }
                    // SAFETY: an open list; `zero_cb` lives for the process.
                    unsafe { self.sent.set(list, compute, param, Arg::Cbv, zero_va) };
                }
            }
            // The instance arrays of the top levels bound to the structure views (`crate::rt`).
            let mut arrays = [None; larp_shader::emit::sites::RTAS_VIEWS as usize];
            // `LARP_BIND_PLAN`: the views in the steps' order (the stage's, as below), each with whether it is a
            // raw view and whether the shader adds its early bytes.
            let planned_views = steps.map(|s| {
                s.views().iter().map(|v| {
                    use crate::pipeline::host::Step;
                    (v.kind != Step::VIEW_CBV, v.slot, v.dword, v.kind == Step::VIEW_SRV && v.extra != 0)
                })
            });
            let stage_views = steps.is_none().then(|| {
                [(&stage.root_cbvs, false), (&stage.root_srvs, true)]
                    .into_iter()
                    .flat_map(|(views, srv)| views.iter().map(move |&(slot, param)| (srv, slot, param, srv && plan.biased(slot))))
            });
            for (srv, slot, param, biased) in planned_views.into_iter().flatten().chain(stage_views.into_iter().flatten()) {
                if srv && slot == larp_shader::emit::SLOT_MEMORY {
                    list.note_open_picks();
                    // Ours: the directory of title memory by address.
                    if let Some(m) = &memory {
                        // SAFETY: an open list; the directory lives as
                        // long as the process and the list holds it.
                        unsafe { self.sent.set(list, compute, param, Arg::Srv, m.directory) };
                    }
                    continue;
                }
                if srv && larp_shader::emit::sites::is_rtas_slot(slot) {
                    // Ours: the host top level of the structure view the shader's
                    // query traces (`crate::rt`).
                    let k = u32::from(slot - larp_shader::emit::sites::SLOT_RTAS);
                    let title = plan.structure_user[k as usize]
                        .and_then(|(slot, dword)| self.structure_view_address(compute, slot, dword));
                    let Some((gpu, array)) = crate::rt::structure(list, title, &stage.shader.hash, k) else {
                        return false;
                    };
                    // (its instance array, from the same look-up, for `u<SLOT_INSTANCES + k>`)
                    arrays[k as usize] = Some(array);
                    // SAFETY: an open list; the structure lives while the list holds it.
                    unsafe { self.sent.set(list, compute, param, Arg::Srv, gpu) };
                    continue;
                }
                if srv && slot == larp_shader::emit::SLOT_TABLES {
                    // Ours: the stage's table lists, a one-view table of
                    // the scratch chunk that holds them.
                    if let Some(handle) = list_view {
                        // SAFETY: an open list; the slot is in the bound
                        // view heap and the list holds the chunk.
                        unsafe { self.sent.set(list, compute, param, Arg::Table, handle.ptr) };
                    }
                    continue;
                }
                if srv && slot == larp_shader::emit::SLOT_STRIDES {
                    list.note_open_picks();
                    // Ours, not the title's: the shader picks buffers
                    // from the view heap by an index it computes.
                    match self.heap_buffers(list) {
                        // SAFETY: an open list; the table lives as long
                        // as the heap the list holds.
                        Some(gpu) => unsafe { self.sent.set(list, compute, param, Arg::Srv, gpu) },
                        None => once!("view heap: a shader picks buffers from one that is not set"),
                    }
                    continue;
                }
                if srv && slot == larp_shader::emit::SLOT_SHIFTS {
                    list.note_open_picks();
                    // Ours, not the title's: the bytes each raw buffer
                    // view of the bound view heap begins before the
                    // title's view, which the shader adds to its offsets.
                    match self.view_shifts(list) {
                        // SAFETY: an open list; the list holds the table.
                        Some(gpu) => unsafe { self.sent.set(list, compute, param, Arg::Srv, gpu) },
                        None => once!("view heap: a shader reads buffers through one that is not set"),
                    }
                    continue;
                }
                let Some(&Root::View(address, size)) = self.roots_ref(compute).get(usize::from(slot))
                else {
                    once!(slot, "root view: a shader reads one the title did not set");
                    // A root view left unset is undefined: zeros.
                    if srv && !root_srv_at(&mut self.sent, list, None, param, compute) {
                        return false;
                    }
                    continue;
                };
                if srv {
                    #[cfg(feature = "diagnostics")]
                    crate::nullviews::clear();
                    // The shader adds the bytes a raw view begins early by.
                    let gpu = self.root_srv(list, address, size, biased);
                    if !root_srv_at(&mut self.sent, list, gpu, param, compute) {
                        return false;
                    }
                    #[cfg(feature = "diagnostics")]
                    crate::nullviews::root_made(stage.shader.stage, &stage.shader.hash);
                    continue;
                }
                // A constant buffer view inside a block the list handed
                // out: the block's bytes (on 256 bytes of it only).
                let block = self
                    .upload_view(list, address)
                    .map(|(_, gpu)| gpu)
                    .filter(|gpu| gpu % 256 == 0);
                let Some(gpu) = block.or_else(|| root_view(list, &mut self.memo, address, size)) else {
                    continue;
                };
                // SAFETY: an open list; the address is in live memory.
                unsafe { self.sent.set(list, compute, param, Arg::Cbv, gpu) };
            }
            for &(slot, param) in &stage.root_uavs {
                if crate::rt::is_positions_slot(slot) {
                    // Ours: the positions' pool, or the instance array of the top level bound
                    // to structure view k (`crate::rt`; a replacement that declares positions).
                    let gpu = match crate::rt::instances_view(slot) {
                        Some(k) => arrays[k],
                        None => crate::rt::pool(),
                    };
                    let Some(gpu) = gpu else {
                        once!(slot, "dispatch: dropped, its shader reads positions the host side does not have (or its structure view is not bound)");
                        return false;
                    };
                    // SAFETY: an open list; the pool lives as long as the process, the array
                    // while the list holds it.
                    unsafe { self.sent.set(list, compute, param, Arg::Uav, gpu) };
                    continue;
                }
                if slot == larp_shader::emit::sites::SLOT_RT_COUNTS {
                    // Ours: comparison mode's counters (`crate::rt`).
                    let Some(gpu) = crate::rt::counters() else { return false };
                    // SAFETY: an open list; the buffer lives as long as the process.
                    unsafe { self.sent.set(list, compute, param, Arg::Uav, gpu) };
                    continue;
                }
                if slot == larp_shader::emit::SLOT_FAULTS {
                    // Ours: where shaders note the pages they found empty.
                    if let Some(m) = &memory {
                        // SAFETY: an open list; the buffer lives as long as
                        // the process and the list holds it.
                        unsafe { self.sent.set(list, compute, param, Arg::Uav, m.faults) };
                    }
                    continue;
                }
                let address = match self.roots_ref(compute).get(usize::from(slot)) {
                    Some(&Root::View(address, _)) => Some(address),
                    _ => {
                        once!(slot, "root view: a shader writes through one the title did not set");
                        None
                    }
                };
                #[cfg(feature = "diagnostics")]
                crate::nullviews::clear();
                if !self.root_uav(list, address, param, compute, writes) {
                    return false;
                }
                #[cfg(feature = "diagnostics")]
                crate::nullviews::root_made(stage.shader.stage, &stage.shader.hash);
            }
        }
        #[cfg(feature = "diagnostics")]
        if CAST_USE.with_borrow(|c| c.both) {
            crate::formatviews::both_ways(&p.name);
        }
        #[cfg(not(feature = "diagnostics"))]
        if let Some((list_id, refresh_key, texture_writes, moved, opened, seq, table_writes, frame)) = snap {
            // Only populate cache if none of the snapshots drifted during this bind
            // (e.g. a newly created copy bumped `seq` or `list.refresh_key()`).
            if list_id == list.id()
                && refresh_key == list.refresh_key()
                && texture_writes == list.texture_writes()
                && moved == crate::descriptor::stage::moved()
                && opened == crate::bufobj::opened()
                && seq == crate::descriptor::stage::seq()
                && table_writes == crate::tablefill::any_writes()
                && frame == crate::frame::current()
            {
                let c = &mut self.bind_cache[ci];
                c.pso = p.pso.as_raw() as usize;
                c.host = std::ptr::from_ref(p) as usize;
                c.root = p.root.as_raw() as usize;
                c.heaps = self.heaps;
                c.quad_bits = self.quad_bits;
                c.list_id = list_id;
                c.refresh_key = refresh_key;
                c.texture_writes = texture_writes;
                c.live_serial = self.live.serial();
                c.moved = moved;
                c.opened = opened;
                c.seq = seq;
                c.table_writes = table_writes;
                c.frame = frame;
                c.consts_gen = self.consts_gen[ci];
                c.valid = true;
            }
        }
        if larp_core::phase::parity_active() {
            self.record_parity_bind(p, compute);
        }
        true
    }

    #[cold]
    #[inline(never)]
    fn record_parity_bind(&self, p: &HostPipeline, compute: bool) {
        let ci = usize::from(compute);
        let roots = if compute { &self.compute } else { &self.graphics };

        let mut shader_hash: u64 = 0xcbf2_9ce4_8422_2325;
        for stage in &p.stages {
            for &b in stage.shader.stage.as_bytes() {
                shader_hash ^= u64::from(b);
                shader_hash = shader_hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            for &b in stage.shader.hash.as_bytes() {
                shader_hash ^= u64::from(b);
                shader_hash = shader_hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }

        let mut root_mask: u64 = 0;
        let mut const_hash: u64 = 0xcbf2_9ce4_8422_2325;
        for (i, r) in roots.iter().enumerate() {
            let non_empty = match r {
                Root::None => false,
                Root::Table(addr) => *addr != 0,
                Root::View(addr, _) => *addr != 0,
                Root::Constants(vals) => {
                    for &v in vals {
                        const_hash ^= u64::from(v);
                        const_hash = const_hash.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    !vals.is_empty()
                }
            };
            if non_empty && i < 64 {
                root_mask |= 1u64 << i;
            }
        }

        let title_null = if self.heaps[0] != 0 {
            crate::descriptor::heap(self.heaps[0] as This)
                .host()
                .map(|h| h.title_null())
        } else {
            None
        };
        let null_const = self.list_views.get(&(self.heaps[0], 0)).copied();

        let mut null_root_views: u32 = 0;
        let mut null_table_entries: u32 = 0;
        for stage in &p.stages {
            for tp in &stage.plan.tables {
                let slot = usize::from(tp.slot);
                match roots.get(slot) {
                    Some(Root::Table(addr)) if *addr != 0 => {
                        if let Some(st) = self.table_slots[ci].get(slot) {
                            let built = match st.described {
                                Described::Transient(_) => Some(st.built.as_ref()),
                                Described::Persistent(idx) => self.persistent.get(&idx).map(|b| b.as_ref()),
                                Described::None => None,
                            };
                            if let Some(b) = built {
                                for (k, named) in tp.named.iter().enumerate() {
                                    if named.is_some() {
                                        let is_null_word = b.words.get(k).is_some_and(|&w| {
                                            title_null == Some(w) || null_const == Some(w)
                                        });
                                        let is_refused = b.at.get(k).copied().unwrap_or(0)
                                            .checked_sub(1)
                                            .and_then(|ei| b.entries.get(ei as usize))
                                            .is_some_and(|&e| Own::of(e) == Own::Refused);
                                        if is_null_word || is_refused {
                                            null_table_entries += 1;
                                            if larp_core::phase::parity_role() == 2 {
                                                static LOGGED: AtomicU64 = AtomicU64::new(0);
                                                if LOGGED.fetch_add(1, Ordering::Relaxed) < 32 {
                                                    tracing::info!(
                                                        shader = %stage.shader.hash,
                                                        stage = stage.shader.stage,
                                                        root_slot = slot,
                                                        entry = k,
                                                        kind = ?named,
                                                        is_null_word,
                                                        is_refused,
                                                        "PARITY_NULL_TBL_ENTRY"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            } else {
                                null_root_views += 1;
                            }
                        }
                    }
                    _ => {
                        null_root_views += 1;
                    }
                }
            }
            for &(slot, _) in &stage.root_cbvs {
                if !matches!(roots.get(usize::from(slot)), Some(Root::View(a, _)) if *a != 0) {
                    null_root_views += 1;
                }
            }
            for &(slot, _) in &stage.root_srvs {
                if slot == larp_shader::emit::SLOT_MEMORY
                    || slot == larp_shader::emit::SLOT_TABLES
                    || slot == larp_shader::emit::SLOT_STRIDES
                    || slot == larp_shader::emit::SLOT_SHIFTS
                    || larp_shader::emit::sites::is_rtas_slot(slot)
                {
                    continue;
                }
                if !matches!(roots.get(usize::from(slot)), Some(Root::View(a, _)) if *a != 0) {
                    null_root_views += 1;
                }
            }
            for &(slot, _) in &stage.root_uavs {
                if slot == larp_shader::emit::SLOT_FAULTS
                    || slot == larp_shader::emit::sites::SLOT_RT_COUNTS
                    || crate::rt::is_positions_slot(slot)
                {
                    continue;
                }
                if !matches!(roots.get(usize::from(slot)), Some(Root::View(a, _)) if *a != 0) {
                    null_root_views += 1;
                }
            }
        }

        let (vp_w, vp_h) = self
            .viewports
            .first()
            .map(|v| (v.Width as u32, v.Height as u32))
            .unwrap_or((0, 0));

        larp_core::phase::parity_record(larp_core::phase::ParityDraw {
            role: 0,
            marker: 0,
            compute,
            rt_count: self.targets.len() as u8,
            has_dsv: self.depth != 0,
            shader_hash,
            vp_w,
            vp_h,
            root_mask,
            null_roots: (null_root_views << 16) | (null_table_entries & 0xFFFF),
            const_hash,
        });
    }

    /// Binds a root UAV: a raw unordered access view of the title buffer's
    /// host copy from `address` on, as a one-view table (a null view
    /// without an address, without a host copy shaders can write, or at an
    /// address not on 16 bytes). With `writes`, what the shader stored is copied
    /// back into title memory when the list has run. False if the draw
    /// must be dropped.
    /// shortcut: a root view has no size: the view, the refresh and the
    /// copy back cover all that is left of the title's buffer.
    fn root_uav(&mut self, list: &HostList, address: Option<u64>, param: u32, compute: bool, writes: bool) -> bool {
        const UNORDERED: i32 = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS.0;
        let find = |a: u64| {
            let s = crate::descriptor::host::find_in_list(a, 1)?;
            let flags = s.host_shape().1;
            if flags.0 & UNORDERED == 0 {
                once!("root UAV: of a buffer whose host copy shaders cannot write");
                return None;
            }
            Some(s)
        };
        let ready = |a: u64, s: &std::sync::Arc<crate::shadow::Shadow>| {
            let len = s.left(a);
            #[cfg(feature = "diagnostics")]
            crate::rootsize::used(true, a, 0, len, s.left(a));
            s.refresh(list, a, len, Ask::sizeless(Who::RootUav));
            if writes {
                s.gpu_writes(list, a, len);
            }
        };
        let heap = match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        };
        let Some((heap, host)) = heap.and_then(|h| Some((h, h.host()?))) else {
            once!("draw: dropped, a root UAV without a bound view heap");
            return false;
        };
        let key = (std::ptr::from_ref(heap) as usize, address.unwrap_or(0), 0);
        let index = if let Some((index, shadow)) = self.root_uav_slots.get(&key) {
            if let (Some(a), Some(s)) = (address, shadow) {
                ready(a, s);
            }
            *index
        } else {
            let shadow = address.and_then(|a| find(a).map(|s| (a, s)));
            let Some(index) = host.dynamic(1) else {
                return false;
            };
            #[cfg(feature = "diagnostics")]
            crate::descriptor::host::drawstat::add(crate::descriptor::host::drawstat::SLOTS_ROOT_UAVS, 1);
            self.dynamic.push((key.0, index, 1));
            if let Some((a, s)) = &shadow {
                let offset = s.buffer_offset(*a);
                // Raw views start on 16 bytes: from the 16 bytes
                // below, and the shader adds the rest to its offsets
                // (`larp_shader::emit::USER_VIEW_BIAS`).
                let bias = offset & 15;
                let len = s.left(*a);
                host.raw_uav_at(index, &s.buffer, offset - bias, len + bias);
                ready(*a, s);
            }
            if shadow.is_none() {
                host.null_raw_uav_at(index);
                #[cfg(feature = "diagnostics")]
                if let Some(a) = address {
                    use crate::descriptor::host::buffer_null as w;
                    crate::nullviews::path(crate::nullviews::PATH_ROOT);
                    crate::nullviews::made_null(if crate::shadow::find(a, 1).is_some() { w::NOT_WRITABLE } else { w::NO_COPY });
                }
            }
            self.root_uav_slots
                .insert(key, (index, shadow.map(|(_, s)| s)));
            index
        };
        let handle = host.gpu_handle(index);
        // SAFETY: an open list; the slot is in the bound view heap.
        unsafe { self.sent.set(list, compute, param, Arg::Table, handle.ptr) };
        true
    }

    /// The host address a root SRV at `address` is bound at
    /// ([`root_srv_at`]): of its bytes in a block the list handed out
    /// (`UploadBlock`: the block's bytes in this host list's upload memory,
    /// no copy of title memory, nothing to bring up to date), or in the
    /// title buffer's host copy, brought up to date and held by the list
    /// ([`refresh_root_srv`]); from the 16 bytes below for a shader that
    /// adds the rest (`larp_shader::emit::USER_VIEW_BIAS`). None, for
    /// zeros: a null address, no host copy, or an address not on 16 bytes
    /// of a shader that adds nothing (its every read would be shifted).
    ///
    /// A root descriptor, not a view: the title binds a root SRV at every
    /// draw by its address alone, and a descriptor is that address in the
    /// host copy, with no slot taken and no view made for a bind. Nothing
    /// bounds the shader's reads; the copy reaches to its buffer's end.
    /// shortcut: a root view has no size; without the engine's
    /// (`crate::rootsize`) all that is left of its buffer is brought up to
    /// date. (Root views were taken as 1 MiB: 1,452 of the 2,021 mesh vertex
    /// streams of a cutscene frame reach further, and what lay past the
    /// first megabyte was never brought up to date - meshes without bodies,
    /// exploded triangles.)
    fn root_srv(&mut self, list: &HostList, address: u64, size: u64, biased: bool) -> Option<u64> {
        #[cfg(feature = "diagnostics")]
        let null = |why: u8| {
            crate::nullviews::path(crate::nullviews::PATH_ROOT);
            crate::nullviews::made_null(why);
        };
        #[cfg(feature = "diagnostics")]
        use crate::descriptor::host::buffer_null;
        if crate::shadow::in_null_page(address) {
            return None;
        }
        let (gpu, offset) = if self.in_upload_block(address) {
            let Some((offset, gpu)) = self.upload_view(list, address) else {
                #[cfg(feature = "diagnostics")]
                null(buffer_null::NO_COPY);
                return None;
            };
            (gpu, offset)
        } else if let Some(gpu) = self.memo.geometry.address(list, crate::pieces::GeometryView::Root, address, size) {
            // A root view inside a piece of streamed geometry, on 16 bytes and with a size that ends inside
            // the piece's buffer, at the card address the plain path below finds too, from the range kept for
            // this list (`LARP_NATIVE_ADDRESSES`). On 16 bytes, it reads from its first byte biased or not.
            #[cfg(feature = "diagnostics")]
            {
                crate::rootsize::used(false, address, size, size, size);
                crate::finals::view_bound(address as usize, size as usize);
            }
            return Some(gpu);
        } else if let Some(prepared) = self.memo.prepared_root(list, address, RootRead::Shader(size)) {
            // Asked again in the same list with nothing changed (`LARP_ADDRESS_CACHE`).
            prepared
        } else {
            let Some(s) = self.memo.find(address, 1, Asker::RootSrv) else {
                #[cfg(feature = "diagnostics")]
                null(buffer_null::NO_COPY);
                return None;
            };
            refresh_root_srv(list, s, address, size, s.left(address));
            (s.gpu(address), s.buffer_offset(address))
        };
        match (biased, offset & 15) {
            (true, bias) => Some(gpu - bias),
            (false, 0) => Some(gpu),
            (false, _) => {
                once!(address = format_args!("{address:#x}"), "root SRV: not on 16 bytes, it reads zeros");
                #[cfg(feature = "diagnostics")]
                null(buffer_null::ROOT_OFF_16);
                None
            }
        }
    }

    /// `LARP_FAST_HEAP_TABLES=0` disables the early `(list.id(), heaps)` cache
    /// check in `heap_buffers` and `view_shifts` (default: on).
    #[inline]
    fn fast_heap_tables() -> bool {
        crate::perf_flags::fast_heap_tables()
    }

    /// For a shader that reads buffers through descriptors from tables or
    /// the view heap: the GPU address of the bound view heap's table of raw
    /// view shifts by host slot (`larp_shader::emit::SLOT_SHIFTS`), held
    /// by `list`.
    fn view_shifts(&mut self, list: &HostList) -> Option<u64> {
        let id = list.id();
        if Self::fast_heap_tables()
            && self.heap_tables[1].0 == id
            && self.heap_tables[1].1 == self.heaps
            && self.heap_tables[1].2 != 0
        {
            return Some(self.heap_tables[1].2);
        }
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        let host = heap.host()?;
        let gpu = host.shifts_gpu()?;
        let asked = (id, self.heaps, gpu);
        if self.heap_tables[1] == asked {
            return Some(gpu);
        }
        self.heap_tables[1] = asked;
        // The list may outlive the title's heap object, which owns the table.
        if let Some(buffer) = host.shifts_buffer()
            && list.first_use(buffer.as_raw() as usize)
        {
            list.keep(buffer);
        }
        Some(gpu)
    }

    /// For a shader that picks buffers from the view heap by an index it
    /// computes (SM 6.6 dynamic resources): the GPU address of the heap's
    /// table of element strides, with every buffer view of the heap given
    /// its host slot and its memory brought up to date when `list` is
    /// submitted. Tables tell us which views a draw reads; nothing tells
    /// us which of the heap's a computed index names, so all of them are
    /// made ready, once per list.
    /// shortcut: the buffers are read, not written: what such a shader
    /// writes through a picked unordered access view stays in the host
    /// copy. A list refreshes them where it first runs such a shader;
    /// title writes recorded later in the same list are not seen.
    fn heap_buffers(&mut self, list: &HostList) -> Option<u64> {
        let _zone = larp_tracy::zone_fine!("draw: heap buffer views pass");
        let id = list.id();
        if Self::fast_heap_tables()
            && self.heap_tables[0].0 == id
            && self.heap_tables[0].1 == self.heaps
            && self.heap_tables[0].2 != 0
        {
            return Some(self.heap_tables[0].2);
        }
        let (object, heap) = self
            .heaps
            .iter()
            .copied()
            .filter(|&h| h != 0)
            .map(|h| (h, crate::descriptor::heap(h as This)))
            .find(|(_, h)| !h.samplers())?;
        let host = heap.host()?;
        let gpu = host.strides_gpu()?;
        let asked = (id, self.heaps, gpu);
        if self.heap_tables[0] == asked {
            return Some(gpu);
        }
        self.heap_tables[0] = asked;
        // The sweep is once per list, but every bound table must live until
        // execution, including a second heap bound after the first sweep.
        if let Some(buffer) = host.strides_buffer() {
            list.keep(buffer);
        }
        // One key per list, as textures have: no title resource is there.
        const ONCE: usize = crate::heapahead::ASKED;
        if !list.first_use(ONCE) {
            return Some(gpu);
        }
        // `LARP_HEAP_AHEAD=1`: the frame's pass was started ahead of the frame on our background thread and
        // its list will be submitted before us. The slots the title wrote since that pass looked are caught up
        // into this list (`crate::heapahead::catch_up_at_record`; the cause of the one-frame T-poses).
        if crate::heapahead::serves(object) {
            crate::heapahead::catch_up_at_record(heap, host, list);
            return Some(gpu);
        }
        // The pass itself once per frame: per list it ran up to 51 times a
        // frame over 81,000 views and 4,100 host copies, 18 s of every
        // frame.
        // shortcut: what the title writes into such buffers between lists
        // of one frame is seen a frame late.
        // Publish `DONE_FRAME` / `COMPLETED_FRAME` only after mirroring changed
        // buffer descriptors and queueing shadow refreshes under `HEAP_PICKS`,
        // so concurrent recording threads cannot record `BatchCullMeshlets`
        // against stale descriptors while another thread is mid-pass.
        // With `LARP_HEAP_PASS_CLAIM` (default ON), the winning
        // recorder atomically claims `stamp = frame.saturating_add(1)` before
        // acquiring `HEAP_PICKS`, so the other 7 subrender workers return
        // immediately instead of stalling behind the mutex.
        static DONE_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
        static CLAIMED_FRAME: AtomicU64 = AtomicU64::new(0);
        static COMPLETED_FRAME: AtomicU64 = AtomicU64::new(0);
        let frame = crate::frame::current();
        if crate::heapahead::made_in_order(heap, host, frame) {
            return Some(gpu);
        }
        if crate::perf_flags::heap_pass_claim() {
            let stamp = frame.saturating_add(1);
            if CLAIMED_FRAME.load(Ordering::Acquire) >= stamp {
                return Some(gpu);
            }
            let completed = COMPLETED_FRAME.load(Ordering::Acquire);
            if DEFER_HEAP_PASS.with(|d| d.get())
                && completed > 0
                && frame <= (completed - 1).saturating_add(1)
            {
                return Some(gpu);
            }
            if CLAIMED_FRAME.fetch_max(stamp, Ordering::AcqRel) >= stamp {
                return Some(gpu);
            }
            Self::heap_buffers_pass_with_done(list, heap, host, frame, Some((&COMPLETED_FRAME, stamp)));
        } else {
            let last = DONE_FRAME.load(Ordering::Acquire);
            if last == frame {
                return Some(gpu);
            }
            if DEFER_HEAP_PASS.with(|d| d.get()) && last != u64::MAX && frame <= last.saturating_add(1) {
                return Some(gpu);
            }
            Self::heap_buffers_pass_with_done(list, heap, host, frame, Some((&DONE_FRAME, u64::MAX)));
        }
        Some(gpu)
    }

    /// With the pass made ahead of the frame (`LARP_HEAP_AHEAD=1`), a buffer view the
    /// title writes after the pass took its look was read by index with its old view, or none, and its memory not
    /// brought up to date for one frame: a pedestrian's new bone buffer drew the bind pose, the one-frame T-pose
    /// (F12). Here the slots written since the last look, and only those, are made and their pick kept as the pass
    /// keeps it, and their copies held and refreshed in `list` as the pass does. The number of slots looked at;
    /// `None` when nothing was done: the heap has had no pass yet (its first looks at every slot), or `wait` is false
    /// and a pass holds the picks now (the slots stay for later).
    pub(crate) fn heap_catch_up(
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        list: &HostList,
        wait: bool,
    ) -> Option<usize> {
        let mut kept = if wait {
            HEAP_PICKS.lock().unwrap_or_else(|e| e.into_inner())
        } else {
            match HEAP_PICKS.try_lock() {
                Ok(kept) => kept,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => return None,
            }
        };
        let picks = kept.as_mut()?.get_mut(&(std::ptr::from_ref(host) as usize))?;
        if picks.passes == 0 {
            return None;
        }
        // Taken under the picks' lock, as the pass takes them.
        let mut slots = host.buffer_changes();
        if slots.is_empty() {
            return Some(0);
        }
        slots.sort_unstable();
        slots.dedup();
        #[cfg(not(feature = "diagnostics"))]
        let fast = fast_heap_pass();
        let lean = looks_lean();
        let mut asks: Vec<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> = Vec::new();
        for &index in &slots {
            if lean {
                PASS_MAKING.set((std::ptr::from_ref(host) as usize, index.wrapping_add(1)));
            }
            let now = heap.handle(index).and_then(|handle| {
                let view = host.mirror(index, handle, true)?;
                crate::descriptor::host::buffer_copy_watched(&view).map(|(found, watch)| {
                    let copy = found.map(|((shadow, address, len), _)| (shadow.shared(), address, address + len));
                    Picked { copy, watch, entry: crate::descriptor::entry_at(handle) }
                })
            });
            if let Some(Picked { copy: Some((shadow, from, to)), .. }) = &now {
                asks.push((shadow.clone(), *from, *to));
            }
            #[cfg(feature = "diagnostics")]
            {
                drop(picks.take(index));
                if let Some(now) = now {
                    picks.put(index, now);
                }
            }
            #[cfg(not(feature = "diagnostics"))]
            if fast {
                picks.replace(index, now);
            } else {
                drop(picks.take(index));
                if let Some(now) = now {
                    picks.put(index, now);
                }
            }
        }
        PASS_MAKING.set((0, 0));
        // As the pass ends: with the held set (`LARP_HEAP_HELD_SNAP`, on), the list holds the picks' copies and
        // refreshes those the layer does not own; else the copies of the slots made here are refreshed.
        // `LARP_HEAP_AHEAD_CATCHUP_LEAN=1` (off by default): only the copies of the slots made here are
        // refreshed or held (`Shadow::refresh`: a layer-owned copy only held, another refreshed). The pass's own
        // list already holds and refreshed the rest of the held set this frame, so walking all of it again (and
        // rebuilding its snapshot after `replace`) at every catch-up was ~0.8 ms of processor a frame (BW1).
        #[cfg(not(feature = "diagnostics"))]
        if fast && heap_held_snap_enabled() && !crate::heapahead::catch_up_lean() {
            let snap = picks.held_snapshot();
            list.refresh_heap_held(&snap, crate::frame::current());
            drop(kept);
            return Some(slots.len());
        }
        drop(kept);
        for (shadow, from, to) in asks {
            shadow.refresh(list, from, to - from, Ask::sized(Who::HeapViews, to - from));
        }
        Some(slots.len())
    }

    /// Cold once-per-frame body of [`State::heap_buffers`], kept out-of-line so
    /// [`State::bind`] stays compact in I-cache.
    #[inline(never)]
    pub(crate) fn heap_buffers_pass(
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        frame: u64,
    ) {
        Self::heap_buffers_pass_with_done(list, heap, host, frame, None);
    }

    #[inline(never)]
    fn heap_buffers_pass_with_done(
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        frame: u64,
        done_gate: Option<(&AtomicU64, u64)>,
    ) {
        let started = std::time::Instant::now();
        let fast = fast_heap_pass();
        // Diagnostics: the pass is a phase of its own (`crate::vmcalls`).
        let _phase = crate::vmcalls::enter(crate::vmcalls::Phase::HeapPass);
        // Per host heap: what each slot's buffer view reads, kept from pass
        // to pass ([`Picks`]; to look at all 83,000 slots takes 0.1 s at
        // best). A pass looks again at the slots something named since the
        // last one: the title wrote the slot (`HostHeap::buffer_changes`),
        // a release ended its view (`descriptor::ended_in`), or the host
        // copies of its memory changed (`descriptor::stage::changes_in`).
        // At a heap's first pass, and after more releases or changes than
        // their logs keep, it looks at all of them.
        let mut kept = HEAP_PICKS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((d, stamp)) = done_gate {
            let done = if stamp == u64::MAX {
                d.load(Ordering::Acquire) == frame
            } else {
                d.load(Ordering::Acquire) >= stamp
            };
            if done {
                return;
            }
        }
        let picks = kept
            .get_or_insert_with(Default::default)
            .entry(std::ptr::from_ref(host) as usize)
            .or_default();
        // The counts before anything is resolved: what this pass finds
        // shows every change and release up to them, and a later one names
        // its slots at the next pass.
        let seq = crate::descriptor::stage::seq();
        let ended = crate::descriptor::ended_count();
        let changes = crate::descriptor::stage::changes_in(picks.seq, seq);
        let entries = crate::descriptor::ended_in(picks.ended, ended);
        let mut slots = host.buffer_changes();
        let mut why = [0u64; 5];
        let all = match (picks.passes, changes, entries) {
            (1.., Some(changes), Some(entries)) => {
                let written = slots.len();
                for entry in entries {
                    if let Some(at) = picks.by_entry.get(&entry) {
                        at.extend_to(&mut slots);
                    }
                }
                let released = slots.len();
                if !changes.is_empty() {
                    let changes = joined(changes);
                    if fast {
                        picks.by_watch.collect_meeting(&changes, &mut slots);
                    } else {
                        picks.by_watch.collect_meeting_linear(&changes, &mut slots);
                    }
                }
                why[0] = written as u64;
                why[1] = (released - written) as u64;
                why[2] = (slots.len() - released) as u64;
                false
            }
            _ => {
                slots.extend(host.buffer_slots());
                slots.extend(picks.slots.keys().copied());
                true
            }
        };
        slots.sort_unstable();
        slots.dedup();
        if all {
            why[3] = slots.len() as u64;
        }
        picks.seq = seq;
        picks.ended = ended;
        picks.passes += 1;
        // In a diagnostics build, the sweep: a share of the heap's buffer
        // slots at every pass, named or not, so that each is looked at once
        // in `SWEEP_PASSES` passes. It checks the events above: a slot it
        // finds changed that none of them named is counted and said
        // (`HEAP_SWEEP_FOUND`), and brought up to date as a named one is.
        // (One run: none found in 45 reports, 16,000 slots swept a frame.)
        // Without it a slot is looked at when an event names it, and at no
        // other time.
        #[cfg(feature = "diagnostics")]
        let named = slots.len();
        #[cfg(feature = "diagnostics")]
        if !all {
            let share = host.buffer_slot_count().div_ceil(SWEEP_PASSES);
            let swept = host.buffer_slots_from(picks.cursor, share);
            picks.cursor = match swept.last() {
                Some(&last) if swept.len() == share => last.saturating_add(1),
                _ => 0,
            };
            for slot in swept {
                if slots[..named].binary_search(&slot).is_err() {
                    slots.push(slot);
                }
            }
            why[4] = (slots.len() - named) as u64;
        }
        for (count, n) in HEAP_PASS_WHY.iter().zip(why) {
            count.fetch_add(n, Ordering::Relaxed);
        }
        // Whether the device was there before the pass: a view that removes
        // it is named below.
        static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let mut alive = !GONE.load(Ordering::Relaxed) && crate::descriptor::host::device_removed().is_none();
        // `LARP_HEAP_LOOKS=lean`: the slot this pass is making now, for `HostHeap::note_buffer`.
        let lean = looks_lean();
        for (n, &index) in slots.iter().enumerate() {
            if lean {
                PASS_MAKING.set((std::ptr::from_ref(host) as usize, index.wrapping_add(1)));
            }
            #[cfg(feature = "diagnostics")]
            let _before = picks.take(index);
            // For a slot of the sweep's share: whether the title wrote it
            // since the pass began, and the counts now. Taken before the
            // look, which may make a copy itself.
            #[cfg(feature = "diagnostics")]
            let swept = (n >= named)
                .then(|| (host.buffer_changed(index), crate::descriptor::stage::seq(), crate::descriptor::ended_count()));
            let handle = heap.handle(index);
            let view = handle.and_then(|handle| host.mirror(index, handle, true));
            let now = match (&view, handle) {
                (Some(view), Some(handle)) => {
                    // Every 64 views while the device lives (a cheap query).
                    if alive
                        && n % 64 == 63
                        && let Some(why) = crate::descriptor::host::device_removed()
                    {
                        alive = false;
                        GONE.store(true, Ordering::Relaxed);
                        let last: Vec<String> = slots[n - 63..=n]
                            .iter()
                            .filter_map(|&i| crate::descriptor::view(heap.handle(i)?).map(|v| format!("{i}: {v:?}")))
                            .map(|s| s.chars().take(200).collect())
                            .collect();
                        tracing::error!(why, slot = index, "host device: removed while buffer views of the heap were made; one of: {last:#?}");
                        crate::host::log_removal_context();
                    }
                    // The copy the slot shows (`buffer_copy`), not the one
                    // the view's range alone would find.
                    crate::descriptor::host::buffer_copy_watched(view).map(|(found, watch)| {
                        let copy = found.map(|((shadow, address, len), _)| {
                            #[cfg(feature = "diagnostics")]
                            if host.shows(index, &shadow.buffer) == Some(false) {
                                HEAP_VIEWS_ELSEWHERE.fetch_add(1, Ordering::Relaxed);
                            }
                            (shadow.shared(), address, address + len)
                        });
                        Picked { copy, watch, entry: crate::descriptor::entry_at(handle) }
                    })
                }
                _ => None,
            };
            #[cfg(feature = "diagnostics")]
            if let Some((written, seq_then, ended_then)) = swept
                && let before = &_before
                && let Some(what) = Picks::unheard(before.as_ref(), view.is_some(), now.as_ref())
                && !written
            {
                // Named since the pass began, for the next pass: by a
                // change of the copies of its memory, or by a release that
                // ended its view. (A log that lost some counts as naming.)
                let watches = [before.as_ref().map(|p| p.watch), now.as_ref().map(|p| p.watch)];
                let changed = crate::descriptor::stage::changes_in(seq, seq_then).is_none_or(|told| {
                    let told = joined(told);
                    watches.iter().flatten().any(|watch| meets(&told, *watch))
                });
                let released = crate::descriptor::ended_in(ended, ended_then).is_none_or(|gone| {
                    before.as_ref().and_then(|p| p.entry).is_some_and(|entry| gone.contains(&entry))
                });
                if !changed && !released {
                    HEAP_SWEEP_FOUND[what].fetch_add(1, Ordering::Relaxed);
                    static SAID: AtomicU64 = AtomicU64::new(0);
                    if SAID.fetch_add(1, Ordering::Relaxed) < 32 {
                        const WHAT: [&str; 5] = [
                            "its view had ended",
                            "its memory has no copy any more",
                            "its memory has a copy where it had none",
                            "its memory has another copy",
                            "its view reads another range of the same copy",
                        ];
                        let text: String =
                            view.as_ref().map(|v| format!("{v:?}")).unwrap_or_default().chars().take(200).collect();
                        tracing::warn!(
                            slot = index,
                            found = WHAT[what],
                            watched = ?before.as_ref().map(|p| format!("{:#x}..{:#x}", p.watch.0, p.watch.1)),
                            entry = ?before.as_ref().and_then(|p| p.entry),
                            view = %text,
                            "buffer views picked by index: the sweep found a slot changed that no event had named (the \
                             first 32 are said)"
                        );
                    }
                }
            }
            #[cfg(feature = "diagnostics")]
            if let Some(now) = now {
                picks.put(index, now);
            }
            #[cfg(not(feature = "diagnostics"))]
            if fast {
                picks.replace(index, now);
            } else {
                picks.take(index);
                if let Some(now) = now {
                    picks.put(index, now);
                }
            }
        }
        PASS_MAKING.set((0, 0));
        // Per host copy, the span its picked views cover ([`Picks`]' own).
        let views = picks.views;
        let (spans_len, bytes): (usize, u64) = if fast {
            let bytes = if tracing::enabled!(tracing::Level::DEBUG) {
                picks.spans_vec.iter().map(|s| s.2 - s.1).sum()
            } else {
                0
            };
            let len = picks.spans_vec.len();
            #[cfg(not(feature = "diagnostics"))]
            if heap_held_snap_enabled() {
                let snap = picks.held_snapshot();
                list.refresh_heap_held(&snap, frame);
                if let Some((d, stamp)) = done_gate {
                    if stamp == u64::MAX {
                        d.store(frame, Ordering::Release);
                    } else {
                        d.fetch_max(stamp, Ordering::Release);
                    }
                }
                drop(kept);
            } else {
                list.refresh_heap_spans(&picks.spans_vec, frame);
                if let Some((d, stamp)) = done_gate {
                    if stamp == u64::MAX {
                        d.store(frame, Ordering::Release);
                    } else {
                        d.fetch_max(stamp, Ordering::Release);
                    }
                }
                drop(kept);
            }
            #[cfg(feature = "diagnostics")]
            {
                list.refresh_heap_spans(&picks.spans_vec, frame);
                if let Some((d, stamp)) = done_gate {
                    if stamp == u64::MAX {
                        d.store(frame, Ordering::Release);
                    } else {
                        d.fetch_max(stamp, Ordering::Release);
                    }
                }
                drop(kept);
            }
            (len, bytes)
        } else {
            let spans = match picks.spans_cache.as_ref() {
                Some(cached) => std::sync::Arc::clone(cached),
                None => {
                    let rebuilt: Vec<(std::sync::Arc<crate::shadow::Shadow>, u64, u64)> = picks
                        .spans
                        .values()
                        .filter_map(|span| Some((span.shadow.clone(), *span.from.keys().next()?, *span.to.keys().next_back()?)))
                        .collect();
                    let arc = std::sync::Arc::new(rebuilt);
                    picks.spans_cache = Some(std::sync::Arc::clone(&arc));
                    arc
                }
            };
            let bytes: u64 = if tracing::enabled!(tracing::Level::DEBUG) {
                spans.iter().map(|s| s.2 - s.1).sum()
            } else {
                0
            };
            // Memory that is not write-watched is copied whole by every refresh.
            // It was once refreshed only every 120 frames (unmapped pages read
            // one by one cost 14 GB a frame in one run, before they were
            // remembered): streamed geometry then drew from stale buffers, and
            // the garbage ended runs (the card stopped answering 14-90 frames
            // into the opening cutscene; with every frame it ran on). The pass
            // costs some 30 ms a frame this way.
            if crate::perf_flags::whole_atomic() {
                for (shadow, from, to) in spans.iter() {
                    const EVERY: u64 = 1;
                    if shadow.unwatched() {
                        shadow.refresh_whole_once(frame, EVERY, || {
                            shadow.refresh(list, *from, to - from, Ask::sized(Who::HeapViews, to - from));
                        });
                    } else {
                        shadow.refresh(list, *from, to - from, Ask::sized(Who::HeapViews, to - from));
                    }
                }
            } else {
                static WHOLE: std::sync::Mutex<Option<crate::host::FastMap<usize, u64>>> = std::sync::Mutex::new(None);
                let mut whole_guard = WHOLE.lock().unwrap_or_else(|e| e.into_inner());
                let whole = whole_guard.get_or_insert_with(Default::default);
                for (shadow, from, to) in spans.iter() {
                    if shadow.unwatched() {
                        // By the copy's number: a copy made where one let go was
                        // (`shadow::let_go_idle`) has never been refreshed.
                        let key = shadow.id() as usize;
                        // At most one whole refresh of it a frame.
                        const EVERY: u64 = 1;
                        match whole.get(&key) {
                            Some(&last) if frame < last + EVERY => continue,
                            _ => {
                                whole.insert(key, frame);
                            }
                        }
                    }
                    shadow.refresh(list, *from, to - from, Ask::sized(Who::HeapViews, to - from));
                }
            }
            if let Some((d, stamp)) = done_gate {
                if stamp == u64::MAX {
                    d.store(frame, Ordering::Release);
                } else {
                    d.fetch_max(stamp, Ordering::Release);
                }
            }
            drop(kept);
            (spans.len(), bytes)
        };
        HEAP_PASS_VIEWS[0].fetch_add(slots.len() as u64, Ordering::Relaxed);
        HEAP_PASS_VIEWS[1].fetch_add(spans_len as u64, Ordering::Relaxed);
        HEAP_BUFFER_PASSES.fetch_add(1, Ordering::Relaxed);
        HEAP_BUFFER_MICROS.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        // The first pass and every growth of the set by half.
        let seen = LOGGED.load(Ordering::Relaxed);
        if u64::from(views) > seen + seen / 2 {
            LOGGED.store(u64::from(views), Ordering::Relaxed);
            tracing::debug!(
                slots = slots.len(),
                views,
                copies = spans_len,
                mb = bytes >> 20,
                ms = started.elapsed().as_millis(),
                "buffer views picked by index: those of the heap made ready"
            );
        }
    }

    /// For the frame listing, after a dropped dispatch's line: its group
    /// counts and the compute root arguments it was recorded with (root
    /// constants as hex dwords, root views with the title buffer they
    /// point into). A program that does not translate has no bindings to
    /// list; these say which memory it would have read and written.
    #[cfg(feature = "diagnostics")]
    fn list_dropped_roots(&self, groups: [u32; 3]) {
        crate::capture::op(0, || {
            use std::fmt::Write;
            let [x, y, z] = groups;
            let mut text = format!("  its roots ({x}x{y}x{z}):");
            for (slot, root) in self.compute.iter().enumerate() {
                match root {
                    Root::None => {}
                    Root::Table(a) => {
                        let _ = write!(text, " {slot}=table {a:#x}");
                    }
                    Root::Constants(v) => {
                        let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                    }
                    Root::View(a, size) => {
                        let _ = write!(text, " {slot}=view {a:#x}");
                        if *size != 0 {
                            let _ = write!(text, " of {size} bytes");
                        }
                        match crate::shadow::extent(*a) {
                            Some((start, len)) => {
                                let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                            }
                            None => text.push_str(" in no buffer"),
                        }
                    }
                }
            }
            text
        });
    }

    /// Diagnostics: a draw, dispatch or indirect execution was recorded
    /// into `list` (`compute`: with the compute roots). Its unordered access
    /// views ([`State::view_keys`]) are compared with those bound earlier in
    /// the host list (`crate::barriers` counts):
    /// - `indirect`, an indirect execution of the title's record: `None`
    ///   when clamped, else the record's range. As
    ///   [`crate::barriers::Execution`] has it: the record in a view bound
    ///   earlier in the list, and
    ///   whether a title barrier ordering execute-indirect stands after the
    ///   last such bind; or bound nowhere earlier in it.
    /// - Whether a command that may store bound one of the views earlier in
    ///   the list with no barrier call since: on the host nothing orders the
    ///   two (texture transitions the layer records at binds are not
    ///   counted as barrier calls: an upper bound).
    #[cfg(feature = "diagnostics")]
    fn note_views(&mut self, list: &HostList, compute: bool, indirect: Option<Option<(u64, u64)>>) {
        let (calls, ordering) = crate::barriers::epochs(list);
        let id = list.id();
        let mut views = std::mem::take(&mut self.views);
        if views.list != id {
            views.bound.clear();
            views.indirect = false;
            views.list = id;
        }
        views.keys.clear();
        let stores = self.view_keys(compute, &mut views.keys);
        if let Some(record) = indirect {
            use crate::barriers::Execution;
            let first = !std::mem::replace(&mut views.indirect, true);
            let e = match record {
                None => Execution::Clamped,
                Some((at, len)) => {
                    let r = ViewKey::Range(at, at.saturating_add(len.max(1)));
                    match views.bound.iter().filter(|b| b.key.meets(&r)).map(|b| b.ordering).max() {
                        Some(last) => Execution::Bound(last < ordering),
                        None => Execution::Elsewhere,
                    }
                }
            };
            crate::barriers::execution(e, first);
        }
        if views.keys.iter().any(|k| views.bound.iter().any(|b| b.stored == Some(calls) && b.key.meets(k))) {
            crate::barriers::unordered(indirect.is_some());
        }
        let Views { bound, keys, .. } = &mut views;
        for k in keys.iter() {
            match bound.iter_mut().find(|b| b.key == *k) {
                Some(b) => {
                    b.ordering = ordering;
                    if stores {
                        b.stored = Some(calls);
                    }
                }
                None => bound.push(Bound { key: *k, ordering, stored: stores.then_some(calls) }),
            }
        }
        self.views = views;
    }

    /// Diagnostics: the unordered access views the bound pipeline's stages
    /// name, into `keys`: root views by the title's address and the size
    /// its setter stored (4 bytes when none), the first view of each table
    /// entry the program reads as unordered access (buffers by the range
    /// they view, textures by resource); the layer's own slots and the views
    /// a program picks from the heap by index are not seen. Whether a stage
    /// may store.
    #[cfg(feature = "diagnostics")]
    fn view_keys(&self, compute: bool, keys: &mut Vec<ViewKey>) -> bool {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        let roots = self.roots_ref(compute);
        let mut stores = false;
        for stage in &p.stages {
            let t = stage.translated();
            stores |= t.stores || t.stores_images;
            for &(slot, _) in &stage.root_uavs {
                if slot >= larp_shader::emit::sites::SLOT_RTAS {
                    continue;
                }
                if let Some(&Root::View(address, size)) = roots.get(usize::from(slot)) {
                    keys.push(ViewKey::Range(address, address.saturating_add(size.max(4))));
                }
            }
            for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind == ResourceType::Uav) {
                let Some(&Root::Table(table)) = roots.get(usize::from(u.slot)) else {
                    continue;
                };
                let Some(view) = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) else {
                    continue;
                };
                let key = match (crate::descriptor::host::buffer_range(&view), &view) {
                    (Some((at, len)), _) => ViewKey::Range(at, at.saturating_add(len.max(1))),
                    (None, View::Unordered(r, _, desc)) => match crate::resource::buffer_bytes(*r as This) {
                        Some((base, size)) if desc.is_none() => {
                            ViewKey::Range(base as u64, (base as u64).saturating_add(size.max(1)))
                        }
                        _ => ViewKey::Texture(*r),
                    },
                    (None, View::Placed(true, _, desc)) => {
                        ViewKey::Texture((u64::from(desc[10]) | u64::from(desc[11]) << 32) as usize)
                    }
                    _ => continue,
                };
                keys.push(key);
            }
        }
        stores
    }

    /// Runs a dispatch on the host. `threads`: x, y and z count threads
    /// (`DispatchX` with the hardware's `USE_THREAD_DIMENSIONS`), else
    /// thread groups.
    pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, threads: bool) {
        if x == 0 || y == 0 || z == 0 {
            return;
        }
        if crate::pipeline::is_skipped(self.pipeline as This) {
            note_dropped();
            #[cfg(feature = "diagnostics")]
            crate::pipeline::note_drop(self.pipeline as This);
            return;
        }
        // The console's structure builder never runs (`crate::bvh`): reached only with its
        // calls not hooked.
        if crate::pipeline::is_builder(self.pipeline as This) {
            note_dropped();
            once!("ray-tracing structure builder: a stage of the console's is dispatched (its calls are not hooked), not run");
            #[cfg(feature = "diagnostics")]
            crate::pipeline::note_why_of(
                self.pipeline as This,
                "a stage of the console's ray-tracing structure builder, which never runs".to_owned(),
            );
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "dispatch: dropped, no host pipeline"
            );
            note_dropped();
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_drop(self.pipeline as This);
                self.list_dropped_roots([x, y, z]);
            }
            return;
        };
        if !p.compute {
            once!("dispatch: dropped, with a graphics pipeline");
            return;
        }
        // A dispatch whose shaders store nothing (read-only), and of those one that touches no resource at all, known
        // from the translator's store provenance (`LARP_STORE_PROVENANCE=1`; both false without it).
        let read_only = crate::perf_flags::store_provenance() && p.uber.is_none() && !p.stages.is_empty()
            && p.stages.iter().all(|s| s.translated().host.store_provenance.is_read_only());
        let resource_free = read_only && p.stages.iter().all(|s| !s.translated().host.store_provenance.accesses_resources);
        if !self.bind_with_dispatch_scope(list, p, true, resource_free) {
            note_dropped();
            return;
        }
        let asked = [x, y, z];
        let [x, y, z] = if threads { groups_of(p, asked) } else { asked };
        #[cfg(feature = "diagnostics")]
        if threads {
            let all = |n: [u32; 3]| n.iter().map(|n| u64::from(*n)).product();
            crate::list::note_dispatch_x(all(asked), all([x, y, z]));
        }
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
        #[cfg(not(feature = "diagnostics"))]
        list.note_program(|| self.program_text("dispatch"));
        #[cfg(feature = "diagnostics")]
        let recorded = self.record_before(list, true, || format!("dispatch {x}x{y}x{z}"));
        if p.exposure_wait {
            crate::barriers::compute_uav(list);
        }
        crate::barriers::mark_dispatch(list, read_only, resource_free);
        if x > crate::indirect::PART && let Some((param, dword)) = p.group_base {
            // More than the host runs in one dimension: in parts.
            // SAFETY: an open list with everything set; the parameter
            // and dword are the pipeline's.
            unsafe {
                let mut base = 0;
                while base < x {
                    list.list.SetComputeRoot32BitConstant(param, base, dword);
                    list.list.Dispatch((x - base).min(crate::indirect::PART), y, z);
                    base += crate::indirect::PART;
                }
                list.list.SetComputeRoot32BitConstant(param, 0, dword);
            }
            self.sent.forget(true, param);
            self.bind_cache[1].valid = false;
        } else {
            self.run_uber(list, Some(p), true, || unsafe { list.list.Dispatch(x, y, z) });
        }
        #[cfg(feature = "diagnostics")]
        crate::passrec::after(list, recorded);
        #[cfg(feature = "diagnostics")]
        self.note_views(list, true, None);
        self.local_dispatched += 1;
    }

    fn run_uber(&self, list: &HostList, p: Option<&HostPipeline>, compute: bool, command: impl Fn()) {
        if let Some(p) = p
            && self.host_pipeline == p.pso.as_raw() as usize
            && self.record_uber(list, p, compute, &command)
        {
            return;
        }
        command();
    }

    fn record_uber(
        &self,
        list: &HostList,
        p: &HostPipeline,
        compute: bool,
        command: &impl Fn(),
    ) -> bool {
        use crate::uber_guard::{ConstKind, Outcome, count};
        let Some(twin) = &p.uber else { return false };
        if list.queries().open() {
            count(Outcome::Unmapped);
            return false;
        }
        let mut sources = Vec::new();
        for &word in twin.assumptions.as_slice() {
            match word.kind {
                ConstKind::Ud => match self.roots_ref(compute).get(usize::from(word.table_slot)) {
                    Some(Root::Constants(words)) if words.get(word.byte_off as usize) == Some(&word.value) => {}
                    Some(Root::Constants(_)) => {
                        count(Outcome::Mismatch);
                        return false;
                    }
                    _ => {
                        count(Outcome::Unmapped);
                        return false;
                    }
                },
                ConstKind::Cbv => {
                    let Some(source) = self.uber_source(list, compute, word) else {
                        count(Outcome::Unmapped);
                        return false;
                    };
                    sources.push(source);
                }
            }
        }
        let Some((slot, offset)) = list.uber_predicate(sources) else {
            count(Outcome::Unmapped);
            return false;
        };
        list.keep_pipeline(&twin.pso, &p.root, &p.name);
        // SAFETY: the twin was created with the same root signature and
        // verified guard profile. The aligned predicate slot remains live.
        unsafe {
            list.list.SetPredication(&slot, offset, D3D12_PREDICATION_OP_NOT_EQUAL_ZERO);
            list.list.SetPipelineState(&twin.pso);
            command();
            list.list.SetPredication(&slot, offset, D3D12_PREDICATION_OP_EQUAL_ZERO);
            list.list.SetPipelineState(&p.pso);
            command();
            list.list.SetPredication(None::<&ID3D12Resource>, 0, D3D12_PREDICATION_OP_EQUAL_ZERO);
        }
        true
    }

    fn uber_source(&self, list: &HostList, compute: bool, word: crate::uber_guard::ConstAssumption) -> Option<crate::uber_guard::Source> {
        let slot = usize::from(word.table_slot);
        let Some(&Root::Table(handle)) = self.roots_ref(compute).get(slot) else { return None };
        let table = self.table_slots[usize::from(compute)].get(slot)?;
        if handle == 0 || table.table != handle {
            return None;
        }
        let built = match table.described {
            Described::Transient(_) => table.built.as_ref(),
            Described::Persistent(idx) => self.persistent.get(&idx)?.as_ref(),
            Described::None => return None,
        };
        if built.list != list.id() {
            return None;
        }
        let index = usize::from(word.entry_idx);
        let at = usize::from(*built.at.get(index)?).checked_sub(1)?;
        let view = crate::descriptor::host::view_of_record(built.records.get(at).copied().flatten()?)?;
        let (word_addr, _) = crate::uber_dump::resolve(&view, word.byte_off)?;
        if crate::regions::touches_owned(word_addr as usize, 4) || *built.words.get(index)? == built.title_null {
            return None;
        }
        let (buffer, offset) = match &view {
            View::Constant(..) => {
                let (_, cached) = built.promo_cache.iter().find(|(idx, _)| *idx == word.entry_idx)?;
                let BuiltPromo::At { buffer, offset, raw_bytes, shadow, .. } = cached else { return None };
                if u64::from(word.byte_off) + 4 > *raw_bytes
                    || shadow.as_ref().is_some_and(|(s, _)| s.owned() || s.fed() || s.carded())
                {
                    return None;
                }
                (buffer.clone(), offset.checked_add(u64::from(word.byte_off))?)
            }
            _ => {
                // A raw buffer view may be read from the same host copy
                // the descriptor builder selected. Refuse GPU-owned, fed
                // and card-backed copies, for which CPU reads cannot prove
                // the bytes this command will see.
                let (shadow, first, size) = crate::descriptor::host::buffer_copy(&view)?;
                if shadow.owned() || shadow.fed() || shadow.carded()
                    || word_addr < first || word_addr.checked_add(4)? > first.checked_add(size)?
                {
                    return None;
                }
                (shadow.buffer.clone(), shadow.offset_in(word_addr)?)
            }
        };
        Some(crate::uber_guard::Source { buffer, offset, word_addr, expected: word.value })
    }

    /// With the pass recorder on (`crate::passrec`), before an execution of
    /// the bound pipeline (`what`: the command as recorded): what it reads
    /// is recorded, and what [`crate::passrec::after`] copies of what it
    /// writes.
    #[cfg(feature = "diagnostics")]
    fn record_before(&self, list: &HostList, compute: bool, what: impl FnOnce() -> String) -> Option<crate::passrec::Token> {
        if !crate::passrec::on() {
            return None;
        }
        let p = crate::pipeline::host_pipeline(self.pipeline as This)?;
        let (targets, depth): (&[usize], _) =
            if compute { (&[], None) } else { (&self.targets, Some((self.depth, self.depth_state != DEPTH_READ))) };
        crate::passrec::before(list, p, what, || self.record_views(p, compute), targets, depth)
    }

    /// The views the tables of `p`'s stages name, as the title's records
    /// have them now: each table's entries the stage names and those it
    /// picks by a root constant (a range of several views is named by its
    /// first; a view the program reaches by a heap index it computes is not
    /// here).
    #[cfg(feature = "diagnostics")]
    fn record_views(&self, p: &HostPipeline, compute: bool) -> Vec<crate::passrec::Named> {
        let roots = self.roots_ref(compute);
        let mut out = Vec::new();
        for stage in &p.stages {
            for table_plan in &stage.plan.tables {
                let Some(&Root::Table(table)) = roots.get(usize::from(table_plan.slot)) else {
                    continue;
                };
                let mut entries: Vec<u32> = table_plan
                    .named
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| n.is_some())
                    .map(|(k, _)| k as u32)
                    .collect();
                for index in &table_plan.indexed {
                    let constant = self.user_value(compute, index.constant_slot, RootType::Constants, index.constant_dword);
                    entries.push(index.byte_offset.wrapping_add(constant << index.shift) / 32);
                }
                entries.sort_unstable();
                entries.dedup();
                for k in entries.into_iter().filter(|&k| k < LIST_MOST) {
                    if let Some(view) = crate::descriptor::view(table + u64::from(k) * 32) {
                        out.push(crate::passrec::Named { stage: stage.shader.stage, slot: table_plan.slot, entry: k, view });
                    }
                }
            }
        }
        out
    }

    /// Before a draw in a frame whose targets are dumped: the grid of
    /// pixels of its first target (`capture::probe_cells`), read now or as
    /// the draw before it on this list left it. With the draw's line in the
    /// frame's operations, for [`State::cells_after`].
    #[cfg(feature = "diagnostics")]
    fn cells_before(&self, list: &HostList) -> Option<(u64, usize, u64)> {
        let target = *self.targets.first()?;
        let texture = crate::resource::host_made(target as This)?;
        let (on, of, slot) = CELLS_READ.with(std::cell::Cell::get);
        let before = if on == std::ptr::from_ref(list) as usize && of == target {
            slot
        } else {
            crate::capture::probe_cells(&list.list, texture)?
        };
        Some((crate::capture::last_op(), target, before))
    }

    /// After the draw [`State::cells_before`] was called for: reads the
    /// grid again and notes the two for the frame's `frame-<n>-cells.txt`.
    #[cfg(feature = "diagnostics")]
    fn cells_after(&self, list: &HostList, before: Option<(u64, usize, u64)>) {
        CELLS_READ.with(|c| c.set((0, 0, 0)));
        let Some((op, target, before)) = before else { return };
        let Some(texture) = crate::resource::host_made(target as This) else { return };
        let Some(after) = crate::capture::probe_cells(&list.list, texture) else { return };
        crate::capture::cells_of_draw(op, target, before, after);
        CELLS_READ.with(|c| c.set((std::ptr::from_ref(list) as usize, target, after)));
    }

    /// With `LARP_DUMP_DRAW_BYTES`, in a frame whose targets are dumped,
    /// after the draw's line in the frame's operations and before the draw:
    /// for each stage whose hash the switch names, the views its program
    /// reads, with where the host holds each one's bytes, to
    /// `capture::draw_bytes` (`frame-<n>-bytes.txt`).
    ///
    /// `arguments`: an indirect execution's record, read with the first
    /// named stage. Of a dispatch only that is read.
    #[cfg(feature = "diagnostics")]
    fn draw_bytes(&self, list: &HostList, arguments: Option<crate::capture::ByteView>) {
        let Some(wanted) = crate::capture::bytes_wanted() else { return };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        let mut arguments = arguments;
        // (The draw's line: the dump's own wait adds one.)
        let op = crate::capture::last_op();
        for stage in &p.stages {
            let hash = stage.shader.hash.to_ascii_lowercase();
            let mut entries = wanted.iter().filter(|w| hash.starts_with(w.hash.as_str())).peekable();
            if entries.peek().is_none() {
                continue;
            }
            let follows: Vec<&crate::capture::Follow> = entries.flat_map(|w| &w.follows).collect();
            let (notes, mut views) = if p.compute {
                (vec!["a dispatch: only its arguments are read".to_owned()], Vec::new())
            } else {
                self.bytes_of(stage, &follows)
            };
            if let Some(arguments) = arguments.take() {
                views.insert(0, arguments);
            }
            crate::capture::draw_bytes(list, op, stage.shader.hash.clone(), notes, views);
        }
    }

    /// [`State::draw_bytes`] for one stage of a draw: lines for what is not
    /// read, and the views to read (each with its name in the op record,
    /// its title address, and the host buffer and offset holding its bytes
    /// as the bind found them, or why none is read). Then, per follow, the
    /// source's word and the target's bytes at the offset it gives, or the
    /// bytes of the view its heap pick names.
    #[cfg(feature = "diagnostics")]
    fn bytes_of(
        &self,
        stage: &crate::pipeline::host::Stage,
        follows: &[&crate::capture::Follow],
    ) -> (Vec<String>, Vec<crate::capture::ByteView>) {
        use crate::capture::ByteView;
        // The host buffer, the offset in it, what it is, and the bytes of
        // it from there that hold the view's memory; or why none is read.
        type Host = Result<(ID3D12Resource, u64, String, u64), String>;
        let t = stage.translated();
        let mut notes = Vec::new();
        if t.host.root_srvs.contains(&larp_shader::emit::SLOT_MEMORY) {
            notes.push("reads title memory by address too: those reads are not listed".to_owned());
        }
        if t.host.root_srvs.contains(&larp_shader::emit::SLOT_STRIDES) {
            notes.push("picks buffers from the view heap by index too: only those user data names are listed".to_owned());
        }
        // A host copy at a title address: its buffer and the address's
        // offset there.
        let copy_at = |s: &crate::shadow::Shadow, address: u64| -> (ID3D12Resource, u64, String, u64) {
            let what = format!("copy {} {}", s.id(), s.placement());
            (s.buffer.clone(), s.buffer_offset(address), what, s.left(address))
        };
        // A buffer view's host bytes: the copy the slot's making finds.
        let buffer_view = |view: &View| -> Option<(u64, u64, Host)> {
            let (address, len) = crate::descriptor::host::buffer_range(view)?;
            let host = match crate::descriptor::host::buffer_copy(view) {
                Some((s, a, _)) => Ok(copy_at(&s, a)),
                None if len == 0 => Err("an empty view".to_owned()),
                None => Err("no host copy".to_owned()),
            };
            Some((address, len, host))
        };
        // (name, title address, view bytes if known, host)
        let mut base: Vec<(String, u64, Option<u64>, Host)> = Vec::new();
        for (views, what) in [(&stage.root_cbvs, "cbv"), (&stage.root_srvs, "srv"), (&stage.root_uavs, "uav")] {
            for &(slot, _) in views {
                if slot >= larp_shader::emit::sites::SLOT_RTAS {
                    continue;
                }
                let name = format!("root{slot} {what}");
                let Some(&Root::View(address, size)) = self.roots_ref(false).get(usize::from(slot)) else {
                    notes.push(format!("{name}: not set"));
                    continue;
                };
                if crate::shadow::in_null_page(address) {
                    notes.push(format!("{name} {address:#x}: a null address (a buffer of zeros)"));
                    continue;
                }
                let block = self
                    .upload_blocks
                    .iter()
                    .find(|b| b.start <= address && address - b.start < b.len);
                let host: Host = match block {
                    // A view inside a block the list handed out: the
                    // block's bytes in the list's upload memory.
                    Some(UploadBlock { start, len, copy: Some((buffer, offset, gpu)), .. })
                        if what != "uav" && (what == "srv" || (gpu + address - start) % 256 == 0) =>
                    {
                        let into = address - start;
                        Ok((buffer.clone(), offset + into, "list upload block".to_owned(), len - into))
                    }
                    Some(UploadBlock { copy: None, .. }) if what != "uav" => {
                        Err("in a list upload block not yet copied".to_owned())
                    }
                    _ => match crate::shadow::find(address, 1) {
                        None => Err("no host copy".to_owned()),
                        // A root constant view not on 256 bytes of a copy
                        // the GPU does not own: filled in scratch (`root_view`).
                        Some(s) if what == "cbv" && s.gpu(address) % 256 != 0 && !s.owned() => Err(
                            "constants not on 256 bytes of their copy: filled from title memory into list scratch at \
                             submission"
                                .to_owned(),
                        ),
                        Some(s) => Ok(copy_at(&s, address)),
                    },
                };
                base.push((name, address, (size != 0).then_some(size), host));
            }
        }
        for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
            let kind = format!("{:?}", u.kind).to_ascii_lowercase();
            let name = format!("s{}+{} {kind}", u.slot, u.table_offset_dwords);
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                notes.push(format!("{name}: table not set"));
                continue;
            };
            match crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) {
                None => notes.push(format!("{name}: no view in the title's slot")),
                Some(View::Constant(address, size)) => {
                    let len = u64::from(size);
                    let on_card = crate::shadow::find(address, len).filter(|s| {
                        let (a, end) = (address as usize, (address + len) as usize);
                        (crate::host::late()
                            && crate::host::flights_write(a, end)
                            && !s.writes_stay()
                            && crate::host::flights_write_only(s, a, end))
                            || ((crate::regions::owned(a, size as usize) || crate::pieces::holds(address, len))
                                && s.owned())
                    });
                    let host = match on_card {
                        // Copied on the card from its host copy, on the list.
                        Some(s) => Ok(copy_at(&s, address)),
                        None => Err("constants: filled from title memory into list scratch at submission".to_owned()),
                    };
                    base.push((name, address, Some(len), host));
                }
                Some(view) => {
                    if let Some((address, len, host)) = buffer_view(&view) {
                        base.push((name, address, Some(len), host));
                    }
                }
            }
        }
        // User data that names a slot of the view heap holding a buffer
        // view (as the op record reads them).
        let heap = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This));
        for u in &t.host.user_data {
            if let RootType::Other(_) = u.root {
                continue;
            }
            let v = self.user_value(false, u.slot, u.root, u.dword);
            let index = if u.root == RootType::Table { v / 32 } else { v };
            let Some(view) = heap.and_then(|h| h.handle(index)).and_then(crate::descriptor::view) else {
                continue;
            };
            if let Some((address, len, host)) = buffer_view(&view) {
                // The title's user-data register is `sparse` (dense packing).
                base.push((format!("u{} heap slot {index}", u.sparse), address, Some(len), host));
            }
        }
        // The host side of the bytes `by` past a view's first.
        let shift = |host: &Host, by: u64| -> Host {
            match host.clone()? {
                (_, _, what, left) if by >= left => Err(format!("{what}: {by:#x} is past the bytes it holds ({left:#x})")),
                (buffer, offset, what, left) => Ok((buffer, offset + by, what, left - by)),
            }
        };
        let mut views: Vec<ByteView> = base
            .iter()
            .map(|(name, address, len, host)| ByteView {
                label: name.clone(),
                address: *address,
                // A view of unknown length: its first 128 bytes.
                len: len.unwrap_or(128).min(crate::capture::BYTES_SLOT),
                note: len.map(|l| format!("view {l:#x}")).unwrap_or_default(),
                host: host.clone(),
            })
            .collect();
        let named = |n: &str| base.iter().find(|b| b.0.split(' ').next() == Some(n));
        // `len` bytes of a view from byte `by`, in pieces of what one read
        // holds.
        let pieces = |views: &mut Vec<ByteView>, label: &str, note: String, address: u64, host: &Host, by: u64, len: u64| {
            const PIECE: u64 = 128;
            for at in (0..len).step_by(PIECE as usize) {
                views.push(ByteView {
                    label: if at == 0 { label.to_owned() } else { format!("{label} +{at:#x}") },
                    address: address.wrapping_add(by + at),
                    len: (len - at).min(PIECE),
                    note: if at == 0 { note.clone() } else { String::new() },
                    host: shift(host, by + at),
                });
            }
        };
        for f in follows {
            if let Some(pick) = &f.pick {
                let spec = format!("heap@{}", f.source);
                let Some(u) = t
                    .host
                    .user_data
                    .iter()
                    // The title's user-data register is `sparse` (dense packing).
                    .find(|u| u.sparse == pick.user && !matches!(u.root, RootType::Other(_)))
                else {
                    notes.push(format!("{spec}: the program has no such user data"));
                    continue;
                };
                let v = u64::from(self.user_value(false, u.slot, u.root, u.dword));
                let slot = v & pick.slot_mask;
                let picked = heap
                    .and_then(|h| h.handle(slot as u32))
                    .and_then(crate::descriptor::view)
                    .and_then(|view| buffer_view(&view));
                let Some((address, len, host)) = picked else {
                    notes.push(format!("{spec}: value {v:#x}, heap slot {slot} holds no buffer view"));
                    continue;
                };
                let by = ((v >> pick.shift) & pick.element_mask).wrapping_mul(f.scale);
                let note = format!(
                    "value {v:#x}: heap slot {slot}, view {address:#x} of {len:#x} bytes, from byte {by:#x}{}",
                    if by >= len { ", past its end" } else { "" }
                );
                pieces(&mut views, &spec, note, address, &host, by, f.len);
                continue;
            }
            let mut spec = format!("{}@{}.{}", f.target, f.source, f.word);
            if f.shift != 0 {
                spec.push_str(&format!(">>{}", f.shift));
            }
            if f.mask != u64::from(u32::MAX) {
                spec.push_str(&format!("&{}", f.mask));
            }
            spec.push_str(&format!("*{}", f.scale));
            if f.count != 1 {
                spec.push_str(&format!("^{}/{}", f.count, f.stride));
            }
            let Some(source) = named(&f.source) else {
                notes.push(format!("{spec}: the program reads no such view"));
                continue;
            };
            // `None`: the heap slot the value names (`slot@`).
            let target = if f.target == "slot" {
                None
            } else {
                let Some(target) = named(&f.target) else {
                    notes.push(format!("{spec}: the program reads no such view"));
                    continue;
                };
                Some(target)
            };
            // Per heap slot named, the elements that name it.
            let mut slots: std::collections::BTreeMap<u64, Vec<u64>> = std::collections::BTreeMap::new();
            let (mut spent, mut unreadable) = (0u64, 0u64);
            for e in 0..f.count {
                let at = e * f.stride + f.word * 4;
                let past = source.2.is_some_and(|l| at + 4 > l);
                if past && f.count > 1 {
                    notes.push(format!("{spec}: element {e} on is past the source view's end"));
                    break;
                }
                if f.count == 1 && target.is_some() {
                    views.push(ByteView {
                        label: format!("{} word {}", f.source, f.word),
                        address: source.1 + at,
                        len: 4,
                        note: if past { "past the view's end".to_owned() } else { String::new() },
                        host: shift(&source.3, at),
                    });
                }
                let mut word = [0u8; 4];
                if !crate::host::read_title((source.1 + at) as *const u8, &mut word) {
                    unreadable += 1;
                    continue;
                }
                let word = u64::from(u32::from_le_bytes(word));
                let by = ((word >> f.shift) & f.mask).wrapping_mul(f.scale);
                let Some(target) = target else {
                    slots.entry(by).or_default().push(e);
                    continue;
                };
                if spent + f.len > crate::capture::FOLLOW_MOST {
                    notes.push(format!("{spec}: elements from {e} on not read (more than the bytes one follow reads)"));
                    break;
                }
                spent += f.len;
                let note = format!(
                    "word {word:#x} -> {by:#x} into the view{}",
                    if target.2.is_some_and(|l| by >= l) { ", past its end" } else { "" }
                );
                let label = if f.count == 1 {
                    format!("{}@{}.{}", f.target, f.source, f.word)
                } else {
                    format!("{}@{}.{}[{e}]", f.target, f.source, f.word)
                };
                pieces(&mut views, &label, note, target.1, &target.3, by, f.len);
            }
            if unreadable > 0 {
                notes.push(format!("{spec}: the source's word is unreadable in {unreadable} element(s)"));
            }
            let view_heap = self
                .heaps
                .iter()
                .filter(|&&h| h != 0)
                .map(|&h| crate::descriptor::heap(h as This))
                .find(|h| !h.samplers());
            for (index, elements) in &slots {
                let mut named_by: Vec<String> = elements.iter().take(8).map(u64::to_string).collect();
                if elements.len() > 8 {
                    named_by.push(format!("and {} more", elements.len() - 8));
                }
                let what = match (u32::try_from(*index), view_heap) {
                    (Err(_), _) => "past any heap".to_owned(),
                    (_, None) => "no view heap set".to_owned(),
                    (Ok(index), Some(h)) => match h.host() {
                        Some(host) => host.describe_pick(index, h.handle(index)),
                        None => "the view heap has no host heap".to_owned(),
                    },
                };
                notes.push(format!(
                    "{spec}: heap slot {index} (named by {} element(s): {}): {what}",
                    elements.len(),
                    named_by.join(" ")
                ));
            }
        }
        (notes, views)
    }

    /// What a draw or dispatch runs, for the device-removed report of a
    /// build without diagnostics (`HostList::note_program`): its kind and
    /// the pipeline, whose name is its programs'.
    #[cfg(not(feature = "diagnostics"))]
    fn program_text(&self, kind: &str) -> String {
        match crate::pipeline::host_pipeline(self.pipeline as This) {
            Some(p) => format!("{kind} {}", p.name),
            None => kind.to_owned(),
        }
    }

    /// What a draw or dispatch runs, for the device-removed report
    /// (diagnostics): the pipeline, then per stage the user data it gets
    /// (with the view at that heap index, if one is), the host addresses
    /// of its root views and the views its tables name.
    #[cfg(feature = "diagnostics")]
    fn op_text(&self, kind: String, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return kind;
        };
        let mut text = format!("{kind} {}", p.name);
        // What it draws into (a dispatch writes through its views below).
        if !compute {
            let described = |t: usize| {
                crate::resource::host_made(t as This).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
                })
            };
            let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
            let _ = write!(text, " targets {targets:?} depth {:?} state [{}]", described(self.depth), p.state);
            // The title's scissor and viewport at this draw (the first of
            // each): the title draws what it sees through a
            // portal (a window, from inside a room) under the portal's
            // rectangle, and the listing did not say which draws those are.
            if let Some(r) = self.scissors.first() {
                let _ = write!(text, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
            }
            if let Some(v) = self.viewports.first() {
                let _ = write!(
                    text,
                    " viewport [{} {} {} {} depth {}..{}]",
                    v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
                );
            }
        }
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}:", stage.shader.hash);
            for u in &t.host.user_data {
                let v = match u.root {
                    RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                    _ => self.user_value(compute, u.slot, u.root, u.dword),
                };
                // The title's user-data register is `sparse` (dense packing).
                let _ = write!(text, " u{}={v:#x}", u.sparse);
                let index = if u.root == RootType::Table { v / 32 } else { v };
                if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                    let _ = write!(text, " [heap {index}: {slot}]");
                }
            }
            for &(slot, _) in stage.root_cbvs.iter().chain(&stage.root_srvs).chain(&stage.root_uavs) {
                if let Some(Root::View(address, _)) = self.roots_ref(compute).get(usize::from(slot)) {
                    let host = crate::shadow::find(*address, 1)
                        .map(|s| (s.gpu(*address), s.left(*address)));
                    let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
                }
            }
        }
        let _ = write!(text, " tables {:?}", self.reads(compute));
        let _ = write!(text, " {{mem {}}}", self.placements(&kind, compute).join(","));
        // The timing run's slowest programs: everything they bind, said in
        // the report (`crate::copystat::where_wanted`).
        if crate::host::timing_run()
            && let Some(key) = crate::copystat::where_wanted(&text)
        {
            crate::copystat::where_note(key, self.where_text(&kind, compute));
        }
        text
    }

    /// `LARP_WATCH_PICKS` (`crate::pickwatch`): for a stage of `p` that
    /// is the watched program, the slots it picks by the indices in its
    /// table, each with what the host heap holds there now, and the four
    /// floats of its constants.
    #[cfg(feature = "diagnostics")]
    fn watch_picks(&self, p: &HostPipeline, compute: bool) {
        use crate::pickwatch;
        let Some(w) = pickwatch::wanted() else { return };
        if self.heaps[0] == 0 {
            return;
        }
        let heap = crate::descriptor::heap(self.heaps[0] as This);
        let Some(host) = heap.host() else { return };
        // The view the listing names `s<slot>+<dword>`.
        let named = |(slot, dword): pickwatch::Named| match self.roots_ref(compute).get(usize::from(slot)) {
            Some(&Root::Table(table)) => crate::descriptor::view(table + u64::from(dword) * 4),
            _ => None,
        };
        for stage in &p.stages {
            let program = stage.shader.hash.to_string();
            if !program.starts_with(&w.hash) {
                continue;
            }
            let t = stage.translated();
            // The title's user-data register is `sparse` (dense packing).
            let Some(u) = t.host.user_data.iter().find(|u| u.sparse == w.user) else { continue };
            let offset = match u.root {
                RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None),
                _ => self.user_value(compute, u.slot, u.root, u.dword),
            };
            let Some(View::Placed(_, _, desc)) = named(w.heap_view) else { continue };
            let table = (u64::from(desc[10]) | u64::from(desc[11]) << 32) + u64::from(offset);
            for &at in &w.offsets {
                let Some(slot) = pickwatch::peek::<u32>(table + u64::from(at)) else { continue };
                let handle = heap.handle(slot);
                if pickwatch::pick_changed(table, at, slot, host.pick_key(slot, handle)) {
                    pickwatch::say_pick(&program, table, at, slot, &host.describe_pick(slot, handle));
                }
            }
            // The floats' view: constants, or a buffer view (the glass reads
            // them from the first record of a buffer view of its draw).
            let floats_at = w.constants.and_then(|(view, byte)| {
                let address = match named(view)? {
                    View::Constant(address, _) => address,
                    view => crate::descriptor::host::buffer_range(&view)?.0,
                };
                Some(address + u64::from(byte))
            });
            if let Some(at) = floats_at
                && let Some(values) = pickwatch::peek::<[f32; 4]>(at)
            {
                pickwatch::floats(&program, table, values);
            }
        }
    }

    /// The heap of the element stride table of the bound view heap
    /// ([`larp_shader::emit::SLOT_STRIDES`]; diagnostics).
    #[cfg(feature = "diagnostics")]
    fn strides_heap(&self) -> Option<String> {
        let heap = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())?;
        Some(crate::host::heap_kind(heap.host()?.strides_buffer()?))
    }

    /// Everything a command binds, for the timing run's report on the
    /// slowest programs (diagnostics): the command (group counts of a
    /// dispatch; an indirect one's arguments are the card's, written
    /// before it runs, and are not read here), then per stage its root
    /// views and the views its tables name, each with the title range, the
    /// host copy's range and placement ([`crate::shadow::Shadow::placement`])
    /// and the heap its buffer was made in, whether the program may write
    /// it, textures with their size and heap; our directory of title memory
    /// by address with what it numbers, our fault notes and stride table;
    /// a draw's vertex and index buffers.
    #[cfg(feature = "diagnostics")]
    fn where_text(&self, kind: &str, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return format!("{kind}: no host pipeline");
        };
        let copy = |s: &crate::shadow::Shadow| {
            let (start, len) = s.span();
            format!(
                "copy {start:#x}+{len:#x} {} {}{}",
                s.placement(),
                crate::host::heap_kind(&s.buffer),
                if s.writes_pending() { " (shader writes pending)" } else { "" }
            )
        };
        let texture = |r: This| {
            crate::resource::host_made(r).map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!(
                    "texture dim {} {}x{}x{} mips {} f{} {}",
                    d.Dimension.0,
                    d.Width,
                    d.Height,
                    d.DepthOrArraySize,
                    d.MipLevels,
                    d.Format.0,
                    crate::host::heap_kind(t)
                )
            })
        };
        let mut text = format!("{kind} {}", p.name);
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}: stores {} stores-by-address {}", stage.shader.hash, t.stores, t.stores_by_address);
            if t.host.root_srvs.contains(&larp_shader::emit::SLOT_MEMORY) {
                let _ = write!(text, "; reads title memory by address: {}", crate::memory::where_text());
            }
            if t.host.root_srvs.contains(&larp_shader::emit::SLOT_STRIDES) {
                let _ = write!(
                    text,
                    "; picks buffers from the view heap by index (any buffer view of the heap; not listed), stride table {}",
                    self.strides_heap().unwrap_or_else(|| "none".into())
                );
            }
            for (views, what) in [(&stage.root_cbvs, "cbv"), (&stage.root_srvs, "srv"), (&stage.root_uavs, "uav (written)")] {
                for &(slot, _) in views {
                    if slot >= larp_shader::emit::sites::SLOT_RTAS {
                        continue;
                    }
                    match self.roots_ref(compute).get(usize::from(slot)) {
                        Some(&Root::View(address, size)) => {
                            let host = crate::shadow::find(address, 1).map(|s| copy(&s)).unwrap_or_else(|| "no copy".into());
                            let _ = write!(text, "; root {slot} {what} {address:#x} size {size:#x}: {host}");
                        }
                        _ => {
                            let _ = write!(text, "; root {slot} {what} not set");
                        }
                    }
                }
            }
            for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
                let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
                    let _ = write!(text, "; table {}+{} {:?} not set", u.slot, u.table_offset_dwords, u.kind);
                    continue;
                };
                let view = crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4);
                let what = match &view {
                    None => "no view".to_owned(),
                    Some(View::Constant(address, size)) => format!("constants {address:#x} size {size:#x} (scratch: up)"),
                    Some(v) => match crate::descriptor::host::buffer_copy(v) {
                        Some((s, address, len)) => format!("buffer {address:#x} size {len:#x}: {}", copy(&s)),
                        None => match v {
                            View::Shader(r, _) | View::Unordered(r, ..) => {
                                texture(*r as This).unwrap_or_else(|| describe(Some(v)))
                            }
                            _ => describe(Some(v)),
                        },
                    },
                };
                let written = matches!(view, Some(View::Unordered(..)) | Some(View::Placed(true, ..)));
                let _ = write!(
                    text,
                    "; table {}+{} {:?}{}: {what}",
                    u.slot,
                    u.table_offset_dwords,
                    u.kind,
                    if written { " (written)" } else { "" }
                );
            }
        }
        if !compute {
            for (slot, v) in self.vertex.iter().enumerate() {
                if p.slots & 1 << slot != 0 && v.address != 0 {
                    let host = crate::shadow::find(v.address, u64::from(v.size.max(1)))
                        .map(|s| copy(&s))
                        .unwrap_or_else(|| "no copy".into());
                    let _ = write!(text, "; vertex {slot} {:#x} size {:#x}: {host}", v.address, v.size);
                }
            }
            if kind.starts_with("indexed") {
                let host = crate::shadow::find(self.index.address, u64::from(self.index.size.max(1)))
                    .map(|s| copy(&s))
                    .unwrap_or_else(|| "no copy".into());
                let _ = write!(text, "; index {:#x} size {:#x}: {host}", self.index.address, self.index.size);
            }
            for &t in &self.targets {
                if let Some(d) = texture(t as This) {
                    let _ = write!(text, "; target {d}");
                }
            }
            if let Some(d) = texture(self.depth as This) {
                let _ = write!(text, "; depth {d}");
            }
        }
        text
    }

    /// Where the buffer memory a command reads lives (diagnostics, for the
    /// timing run's sums by placement, `crate::copystat`): for its root
    /// views, vertex and index buffers and the buffer views of its tables,
    /// each host copy's [`crate::shadow::Shadow::placement`], and "up" for
    /// constant buffer views of tables (filled in scratch memory, or on the
    /// card behind flights). Views picked by index from the heap are not
    /// looked at.
    #[cfg(feature = "diagnostics")]
    fn placements(&self, kind: &str, compute: bool) -> Vec<&'static str> {
        let mut out: Vec<&'static str> = Vec::new();
        let mut add = |what: &'static str| {
            if !out.contains(&what) {
                out.push(what);
            }
        };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return Vec::new();
        };
        for stage in &p.stages {
            // Our own buffers of a program that reads title memory by
            // address or picks buffers from the heap by index.
            let host = &stage.translated().host;
            if host.root_srvs.contains(&larp_shader::emit::SLOT_MEMORY) {
                match crate::memory::directory_in_pc() {
                    Some(true) => add("dir-pc"),
                    Some(false) => add("dir-card"),
                    None => {}
                }
            }
            if host.root_uavs.contains(&larp_shader::emit::SLOT_FAULTS) {
                add("faults-pc");
            }
            if host.root_srvs.contains(&larp_shader::emit::SLOT_STRIDES)
                && self.strides_heap().is_some_and(|h| h.contains("PC memory"))
            {
                add("strides-pc");
            }
            for &(slot, _) in stage.root_cbvs.iter().chain(&stage.root_srvs).chain(&stage.root_uavs) {
                if let Some(Root::View(address, _)) = self.roots_ref(compute).get(usize::from(slot))
                    && let Some(s) = crate::shadow::find(*address, 1)
                {
                    add(s.placement());
                }
            }
            for u in stage.translated().used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
                let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
                    continue;
                };
                match crate::descriptor::view(table + u64::from(u.table_offset_dwords) * 4) {
                    Some(View::Constant(..)) => add("up"),
                    Some(view) => {
                        if let Some((s, _, _)) = crate::descriptor::host::buffer_copy(&view) {
                            add(s.placement());
                        }
                    }
                    None => {}
                }
            }
        }
        if !compute {
            for (slot, v) in self.vertex.iter().enumerate() {
                if p.slots & 1 << slot != 0
                    && v.address != 0
                    && let Some(s) = crate::shadow::find(v.address, u64::from(v.size.max(1)))
                {
                    add(s.placement());
                }
            }
            if kind.starts_with("indexed")
                && let Some(s) = crate::shadow::find(self.index.address, u64::from(self.index.size.max(1)))
            {
                add(s.placement());
            }
        }
        out
    }

    /// Runs a mesh dispatch of `x` groups on the host (the title's mesh
    /// programs are one-dimensional).
    pub(crate) fn dispatch_mesh(&mut self, list: &HostList, x: u32) {
        if x == 0 {
            return;
        }
        if self.masked_out() {
            return;
        }
        // More than 65,535 groups in a dimension is undefined on the host
        // (D3D12's limit); cut to that, said once.
        let x = if x > 65_535 {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::warn!(groups = x, "a mesh dispatch over 65,535 groups is cut to 65,535"));
            65_535
        } else {
            x
        };
        #[cfg(feature = "diagnostics")]
        self.trace("mesh", x, 0);
        let ran = if self.prepare_for(list, false, true) {
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("mesh {x}"), false));
            #[cfg(not(feature = "diagnostics"))]
            list.note_program(|| self.program_text("mesh"));
            #[cfg(feature = "diagnostics")]
            self.draw_bytes(list, None);
            #[cfg(feature = "diagnostics")]
            let cells = self.cells_before(list);
            #[cfg(feature = "diagnostics")]
            let recorded = self.record_before(list, false, || format!("mesh {x}"));
            list.mark_work();
            // (A mesh draw that stands 20 ms or more in the driver is said, with its
            // pipeline, `pipeline::make::mesh_draw_took`.)
            let t0 = std::time::Instant::now();
            // SAFETY: an open list with everything set; `list7` inherits `ID3D12GraphicsCommandList6`.
            unsafe { list.list7.DispatchMesh(x, 1, 1) };
            let took = t0.elapsed().as_micros() as u64;
            if took >= 20_000 {
                let name = crate::pipeline::host_pipeline_peek(self.pipeline as This).map(|p| p.name.to_string()).unwrap_or_default();
                crate::pipeline::make::mesh_draw_took(took, &name);
            }
            #[cfg(feature = "diagnostics")]
            crate::passrec::after(list, recorded);
            #[cfg(feature = "diagnostics")]
            self.cells_after(list, cells);
            #[cfg(feature = "diagnostics")]
            self.note_views(list, false, None);
            self.local_drawn += 1;
            true
        } else {
            false
        };
        self.queried(list, ran);
        if !ran {
            note_dropped();
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    fn roots_ref(&self, compute: bool) -> &Vec<Root> {
        if compute {
            &self.compute
        } else {
            &self.graphics
        }
    }

    /// The host slot of the title's slot that the table entry `u` names,
    /// made from the title's record, and the memory of its view made
    /// readable for the draw.
    // `provenance` given only with `LARP_STORE_PROVENANCE=1`.
    fn table_entry(&self, list: &HostList, u: &UsedResource, compute: bool, provenance: Option<&larp_shader::emit::StoreProvenance>) {
        let Some(Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
            return;
        };
        let handle = table + u64::from(u.table_offset_dwords) * 4;
        let Some(heap) = self.heap_of(handle) else {
            return;
        };
        let (Some(host), Some(index)) = (heap.host(), heap.index(handle)) else {
            return;
        };
        #[cfg(feature = "diagnostics")]
        crate::nullviews::clear();
        if let Some(view) = host.mirror(index, handle, true) {
            // Why the slot reads nothing: as made now, or as made before.
            #[cfg(feature = "diagnostics")]
            {
                let now = crate::nullviews::last();
                let why = if now != 0 { now } else { host.null_why(index) };
                crate::nullviews::note(why, u.slot, u.table_offset_dwords, &view);
            }
            let writes = TableWrites { provenance, slot: u.slot };
            readable(list, u.kind, &view, None, writes.at(u.table_offset_dwords / 8, u.kind));
            #[cfg(feature = "diagnostics")]
            if crate::descriptor::host::is_texture_view(&view) {
                crate::texlevels::bind(std::ptr::from_ref(list) as usize, handle);
            }
        }
    }

    /// Whether the table entry `u` names lies at or past the host heap's
    /// count: the title's slot there has no host slot of its own.
    fn past_host(&self, u: &UsedResource, compute: bool) -> bool {
        let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
            return false;
        };
        let end = table + u64::from(u.table_offset_dwords) * 4;
        let Some(heap) = self.heap_of(table) else {
            return false;
        };
        let (Some(host), Some(index)) = (heap.host(), heap.index(end)) else {
            return false;
        };
        index >= host.count()
    }

    /// For a stage that reads no table through lists: the host slots of
    /// the entries `used` names in sampler tables, made from the title's
    /// records. (The translator reads every view descriptor of a table
    /// through the stage's lists; such a stage reads samplers alone through
    /// its tables.)
    fn sampler_tables(&self, list: &HostList, used: &[UsedResource], compute: bool, provenance: Option<&larp_shader::emit::StoreProvenance>) {
        #[cfg(feature = "diagnostics")]
        let _whole = {
            use crate::descriptor::host::drawstat;
            drawstat::span(drawstat::TABLES, drawstat::TABLES_T)
        };
        // (The plan's entries read through tables.)
        for u in used {
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(u.slot)) else {
                continue;
            };
            if self.heap_of(table).is_some_and(|h| h.samplers()) && !self.past_host(u, compute) {
                self.table_entry(list, u, compute, provenance);
            }
        }
    }

    /// The view tables the stage of `t` reads, as lists of host view slots
    /// in the host list's scratch memory ([`Built`]). Returns the handle of
    /// the raw view of the scratch chunk that holds them (`t<SLOT_TABLES>`)
    /// and puts into `made`, by root parameter, each table's user-data
    /// dword: its list's byte offset in the chunk times 8. None if the stage
    /// cannot run (no view heap, a table nothing described, no scratch
    /// memory, no single slot); `made` is then as it was. `plan`: the
    /// stage's tables, as its host pipeline laid them out.
    fn null_flat_table_gpu(&mut self) -> Option<u64> {
        let heap = match self.heaps[0] {
            0 => return None,
            h => crate::descriptor::heap(h as This),
        };
        let null_word = heap.host()?.title_null();
        if self.null_flat_table.0 == null_word && self.null_flat_table.1 != 0 {
            return Some(self.null_flat_table.1);
        }
        let gpu = null_flat_cb(null_word)?;
        self.null_flat_table = (null_word, gpu);
        Some(gpu)
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_promo_cbv(
        &mut self,
        list: &HostList,
        compute: bool,
        table_ats: &[(u8, At)],
        cbv: larp_shader::emit::PromoCbv,
        param: u32,
        wide_window: bool,
        fast_use_at: bool,
    ) -> Option<(u64, u32)> {
        let zero = || zero_cb().map(|&(_, va)| (va, 0u32));
        if cbv.reg >= 8 || cbv.max_bytes == 0 || cbv.max_bytes > larp_shader::emit::PROMO_CBV_MAX_BYTES {
            return None;
        }
        let Some(&(_, at)) = table_ats.iter().find(|&&(slot, _)| slot == cbv.table_slot) else {
            return zero();
        };
        let reach = promoted_reach(cbv.max_bytes);
        let k = usize::from(cbv.entry_idx);
        let built: &mut Built = match at {
            At::Slot(slot) => &mut self.table_slots[usize::from(compute)][usize::from(slot)].built,
            At::Persistent(i) => match self.persistent.get_mut(&i) {
                Some(b) => b,
                None => return zero(),
            },
        };
        if k >= built.words.len() {
            return zero();
        }
        let word = built.words[k];
        if (word & larp_shader::emit::CONSTANTS_IN_HEAP) != 0 {
            let units = word & 0x0FFF_FFFF;
            let (card_va, width, len) = card_geometry()?;
            let offset = u64::from(units) * PROMO_ROW;
            if heap_promotion_fits(offset, cbv.max_bytes, len, width) {
                let (va, delta) = if wide_window {
                    let current_va = self.sent.current_cbv(compute, param);
                    promoted_window_va(card_va, offset, reach, width, current_va)
                } else {
                    promoted_va(card_va + offset)
                };
                if u64::from(delta) * PROMO_ROW + reach <= ZERO_CB_BYTES {
                    return Some((va, delta));
                }
            }
            let raw_end = len.min(larp_shader::emit::CONSTANTS_REACH);
            let raw = raw_end.checked_sub(offset)?;
            let bytes = cbv_copy_bytes(offset, reach, raw, width)?;
            let (buffer, card_title_start, _) = crate::heapfeed::card_buffer()?;
            let va = stage_card_cbv(list, &buffer, offset, bytes, reach)?;
            if let Some(title_addr) = card_title_start.checked_add(offset)
                && let Some(shadow) = crate::heapfeed::copy_holding(title_addr, bytes)
            {
                list.note_card_read(shadow, title_addr, bytes);
            }
            return Some((va, 0));
        }
        match built.promo_cache.iter_mut().find(|(idx, _)| *idx == cbv.entry_idx) {
            Some((_, BuiltPromo::Zero)) => zero(),
            None if word == built.title_null => zero(),
            None => resolve_non_heap_miss(word, built.title_null, cbv, zero),
            Some((
                _,
                BuiltPromo::At {
                    buffer,
                    offset,
                    raw_bytes,
                    width,
                    in_scratch,
                    shadow,
                    staged,
                    direct_va,
                    kept_list_id,
                },
            )) => {
                if at_promotion_fits(*offset, cbv.max_bytes, *raw_bytes, *width) {
                    let va = resolve_direct_at(
                        fast_use_at,
                        list.id(),
                        buffer.as_raw() as usize,
                        *offset,
                        kept_list_id,
                        direct_va,
                        &mut self.promo_kept,
                        || list.keep(buffer),
                        || unsafe { buffer.GetGPUVirtualAddress() },
                    );
                    return Some((va, 0));
                }
                let bytes = cbv_copy_bytes(*offset, reach, *raw_bytes, *width)?;
                if !*in_scratch
                    && let Some((sh, title_addr)) = shadow.as_ref()
                {
                    list.note_card_read(sh, *title_addr, bytes);
                }
                resolve_staged_at(list.id(), *in_scratch, staged, reach, || {
                    stage_card_cbv(list, buffer, *offset, bytes, reach)
                })
            }
        }
    }

    /// `LARP_FLAT_NATIVE`: [`Self::resolve_promo_cbv`] for a stage bound natively: the entry's word from the
    /// processor's copy of the frame's words where the native bind found the table; constants in the fed heap
    /// as the walk takes them, a raw view made once of constants by its card address.
    fn resolve_promo_native(
        &mut self,
        list: &HostList,
        compute: bool,
        cbv: larp_shader::emit::PromoCbv,
        param: u32,
        wide_window: bool,
    ) -> Option<(u64, u32)> {
        let zero = || zero_cb().map(|&(_, va)| (va, 0u32));
        if cbv.reg >= 8 || cbv.max_bytes == 0 || cbv.max_bytes > larp_shader::emit::PROMO_CBV_MAX_BYTES {
            return None;
        }
        let Some(&(_, at, len, _)) = self.native_lies.iter().find(|l| l.0 == cbv.table_slot) else {
            return zero();
        };
        let k = u32::from(cbv.entry_idx);
        if k >= len {
            return zero();
        }
        let heap = crate::descriptor::heap(self.heaps[0] as crate::object::This);
        let host = heap.host()?;
        let mirror = host.words_copy(self.native_version as usize)?;
        // SAFETY: a dword of the copy within the table's words.
        let word = unsafe { mirror.add((at + k) as usize).read() };
        if word == host.title_null() {
            return zero();
        }
        let reach = promoted_reach(cbv.max_bytes);
        if (word & larp_shader::emit::CONSTANTS_IN_HEAP) != 0 {
            let units = word & 0x0FFF_FFFF;
            let (card_va, width, len) = card_geometry()?;
            let offset = u64::from(units) * PROMO_ROW;
            if heap_promotion_fits(offset, cbv.max_bytes, len, width) {
                let (va, delta) = if wide_window {
                    let current_va = self.sent.current_cbv(compute, param);
                    promoted_window_va(card_va, offset, reach, width, current_va)
                } else {
                    promoted_va(card_va + offset)
                };
                if u64::from(delta) * PROMO_ROW + reach <= ZERO_CB_BYTES {
                    return Some((va, delta));
                }
            }
            let raw_end = len.min(larp_shader::emit::CONSTANTS_REACH);
            let raw = raw_end.checked_sub(offset)?;
            let bytes = cbv_copy_bytes(offset, reach, raw, width)?;
            let (buffer, card_title_start, _) = crate::heapfeed::card_buffer()?;
            let va = stage_card_cbv(list, &buffer, offset, bytes, reach)?;
            if let Some(title_addr) = card_title_start.checked_add(offset)
                && let Some(shadow) = crate::heapfeed::copy_holding(title_addr, bytes)
            {
                list.note_card_read(shadow, title_addr, bytes);
            }
            return Some((va, 0));
        }
        let (va, bytes) = crate::port::once_va(word)?;
        (reach <= bytes).then_some((va, 0))
    }

    #[allow(clippy::too_many_arguments)]
    fn table_lists(
        &mut self,
        list: &HostList,
        t: (&crate::pipeline::host::Stage, bool),
        plan: &crate::pipeline::host::Plan,
        compute: bool,
        made: &mut Vec<(u8, u32)>,
        flat_vas: &mut Vec<(u8, u64)>,
        table_ats: &mut Vec<(u8, At)>,
    ) -> Option<Option<D3D12_GPU_DESCRIPTOR_HANDLE>> {
        #[cfg(feature = "diagnostics")]
        use crate::descriptor::host::drawstat;
        #[cfg(feature = "diagnostics")]
        let _whole = (drawstat::span(drawstat::TABLES, drawstat::TABLES_T), drawstat::span(drawstat::LIST_BINDS, drawstat::LIST_T));
        let mut words = std::mem::take(&mut self.scratch.words);
        let mut starts = std::mem::take(&mut self.scratch.starts);
        let mut selected = std::mem::take(&mut self.scratch.selected);
        words.clear();
        starts.clear();
        let lists = (&mut words, &mut starts, &mut selected);
        let handle = self.stage_lists(list, t, plan, compute, made, flat_vas, table_ats, lists);
        self.scratch.words = words;
        self.scratch.starts = starts;
        self.scratch.selected = selected;
        #[cfg(feature = "diagnostics")]
        if handle.is_none() {
            drawstat::add(drawstat::LIST_DROPPED, 1);
        }
        handle
    }

    /// `LARP_TABLE_NATIVE`, `crate::port::native`: the stage's view tables read through the frame's version of
    /// the heap's words (`HostHeap::words`), one view for every stage of the frame. A table whose fill wrote
    /// its words at the table's own place there is read as the title made it: its user-data dword is its own
    /// offset in the title's heap, with no record read, no list built, nothing copied. Any other table has its
    /// list built as ever ([`State::stand`], under the counts `now`) and that list's words put once into the
    /// version's spare dwords. Not where the program reads what a table's list alone does not hold (an unsigned
    /// twin, an entry selected by a constant or past the table's size, an entry named by its bytes' place taken
    /// as a slot alone): then the index of why in `crate::port::STAGES`, and `made` as it was. Also
    /// not (index 1, "unused") for a stage that reads its tables otherwise than through
    /// `t<SLOT_TABLES>` alone, with words as they are packed: flat tables (`plan.flat_tables`), promoted
    /// constant views (`plan.promo_cbvs`), a program that takes the words' slots unpacked (`packed_shifts`
    /// false).
    #[allow(clippy::too_many_arguments)]
    fn native_lists(
        &mut self,
        list: &HostList,
        heap: &crate::descriptor::Heap,
        host: &crate::descriptor::host::HostHeap,
        (heap_key, staged_here, now): (usize, bool, Counts),
        (plan, packed_shifts): (&crate::pipeline::host::Plan, bool),
        compute: bool,
        made: &mut Vec<(u8, u32)>,
    ) -> Result<(D3D12_GPU_DESCRIPTOR_HANDLE, u32), usize> {
        let flat = !plan.flat_tables.is_empty();
        let flat_ok = flat && crate::port::flat_native() != 0;
        let promo = !plan.promo_cbvs.is_empty();
        let promo_ok = promo && crate::port::flat_native() == 1;
        // A program that takes the words' slots unpacked (a replaced shader) reads the frame's words as they are
        // where none of its tables' words carries a packed shift: checked below on the words themselves, not
        // refused by the program.
        if (!plan.needs_t252 && !flat_ok && !promo_ok) || (flat && !flat_ok) || (promo && !promo_ok) || (!packed_shifts && !crate::port::unpacked_native()) {
            // Why, each counted (which of their layouts sends a stage to the walk): no
            // `t252`, flat tables, promoted constant views, words unpacked.
            for (k, why) in [!plan.needs_t252, flat, !plan.promo_cbvs.is_empty(), !packed_shifts].into_iter().enumerate() {
                if why {
                    crate::port::bump(&crate::port::REFUSED[k]);
                }
            }
            return Err(1);
        }
        // `LARP_FLAT_NATIVE`: where each table's words lie in the version's words and how many, for the
        // flat tables' copies below.
        let mut lie: [(u8, u32, u32, u8); 8] = [(u8::MAX, 0, 0, 0); 8];
        let mut lies = 0usize;
        let mut note_lie = |slot: u8, at: u32, len: u32, kind: u8| {
            if lies < lie.len() {
                lie[lies] = (slot, at, len, kind);
                lies += 1;
            }
        };
        let heap0 = self.heaps[0] as u64;
        let takes_slots = |p: &crate::pipeline::host::TablePlan| p.every_slot || p.slot_bits.iter().any(|&w| w != 0);
        // What the plan alone rules out, and the version the tables read in place lie in: the stage's.
        let mut version = None;
        for table_plan in &plan.tables {
            let slot = usize::from(table_plan.slot);
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(slot) else { continue };
            if heap.index(table).is_none() {
                continue;
            }
            if !table_plan.indexed.is_empty() || table_plan.halves.last().is_some_and(|&k| k >= LIST_MOST) {
                let why = if !table_plan.indexed.is_empty() { 0 } else { 2 };
                crate::port::bump(&crate::port::BESIDE[why]);
                return Err(4);
            }
            // The entries the program moves halves through: read as the table has them unless one's view has an
            // unsigned twin to show in its place (a 16-bit float or signed view), which a list alone holds.
            if !table_plan.half_dwords.is_empty() {
                if !half_twins(heap, &self.live, table, &table_plan.half_dwords).is_empty() {
                    crate::port::bump(&crate::port::BESIDE[1]);
                    return Err(4);
                }
                crate::port::bump(&crate::port::PAST[0]);
            }
            let s = self.table_slots[usize::from(compute)].get(slot).filter(|s| s.table == table);
            if let Some((with, p)) = s.and_then(|s| s.native)
                && with == heap0
            {
                if *version.get_or_insert(p.version) != p.version {
                    return Err(7);
                }
                if p.bytes != 0 && takes_slots(table_plan) && s.is_none_or(|s| s.placed_taken(table_plan)) {
                    crate::port::bump(&crate::port::TAKEN_AT[0]);
                    return Err(3);
                }
            }
        }
        let Some(version) = version.or_else(|| crate::port::version().map(|v| v as u32)) else { return Err(8) };
        let Some((_, view, _)) = host.words(version as usize, heap.count()) else { return Err(8) };
        let start = made.len();
        for table_plan in &plan.tables {
            let slot = table_plan.slot;
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
                continue;
            };
            // (A table of the sampler heap: below.)
            let Some(first) = heap.index(table) else { continue };
            let reach = (table_plan.named.len() as u32).max(table_plan.halves.last().map_or(0, |&k| k + 1));
            let s = self.table_slots[usize::from(compute)].get(usize::from(slot)).filter(|s| s.table == table);
            let described = s.map_or(Described::None, |s| s.described);
            // Read in place: the table of a fill that wrote its words there.
            if let Some((with, p)) = s.and_then(|s| s.native)
                && with == heap0
            {
                if reach > p.len {
                    made.truncate(start);
                    crate::port::bump(&crate::port::PAST[1]);
                    return Err(4);
                }
                made.push((slot, first * 32));
                note_lie(slot, first, p.len, 0);
                continue;
            }
            // A persistent table whose every entry is plain: its words, made once for every list of the frame
            // until the title writes into it again (`crate::port::persistent_placed`).
            if let Described::Persistent(i) = described
                && crate::port::shared_on()
                && let Some(p) = crate::port::persistent_placed(list, &self.live, heap, host, heap0, table, i, version)
            {
                if p.bytes != 0 && takes_slots(table_plan) {
                    made.truncate(start);
                    crate::port::bump(&crate::port::TAKEN_AT[1]);
                    return Err(3);
                }
                if reach > p.len {
                    made.truncate(start);
                    crate::port::bump(&crate::port::BESIDE[3]);
                    return Err(4);
                }
                made.push((slot, p.at * 32));
                note_lie(slot, p.at, p.len, 1);
                continue;
            }
            // Its list, built or found as the bind's general path does, then put in the version's spare dwords.
            let at = match described {
                Described::None => {
                    made.truncate(start);
                    return Err(5);
                }
                Described::Transient(_) => At::Slot(slot),
                Described::Persistent(i) => At::Persistent(i),
            };
            let reads = Reads { named: &table_plan.named, bits: &table_plan.named_bits, picks: &table_plan.halves, writes: Default::default() };
            let standing = crate::port::on() && matches!(at, At::Slot(_)) && {
                let b = self.built_ref(compute, at);
                b.made
                    && b.owed == 0
                    && b.counts == now
                    && b.part == self.part
                    && b.list == list.id()
                    && b.live == self.live.serial()
                    && b.heap == heap_key
                    && b.writes == 0
                    && b.found.is_empty()
                    && b.port.is_empty()
            };
            if !standing {
                if crate::port::counts_on() {
                    let why = if !crate::port::on() { 0 } else if !matches!(at, At::Slot(_)) { 1 } else {
                        let b = self.built_ref(compute, at);
                        if !b.made { 2 } else if b.owed != 0 { 3 }
                        else if b.counts != now { 4 } else if b.part != self.part { 5 } else if b.list != list.id() { 6 }
                        else if b.live != self.live.serial() { 7 } else if b.heap != heap_key { 8 } else if b.writes != 0 { 9 }
                        else if !b.found.is_empty() { 10 } else { 11 }
                    };
                    crate::port::PROBE2[8 + why].fetch_add(1, Ordering::Relaxed);
                }
                let lent = self.lent.take().unwrap_or_default();
                let mut built = std::mem::replace(self.built_mut(compute, at), lent);
                let stood = self.stand(
                    list,
                    host,
                    heap,
                    heap_key,
                    staged_here,
                    (table, first, described),
                    now,
                    reads,
                    slot,
                    &plan.promo_cbvs,
                    0,
                    plan.needs_t252,
                    &mut built,
                    single_read_stand(),
                );
                self.lent = Some(std::mem::replace(self.built_mut(compute, at), built));
                if stood.is_none() {
                    made.truncate(start);
                    return Err(6);
                }
            }
            let built = self.built_mut(compute, at);
            let takes = |k: u32| {
                (table_plan.every_slot || table_plan.slot_bits.get(k as usize / 64).is_some_and(|w| w & 1 << (k % 64) != 0)) && reads.has(k)
            };
            let viewed = takes_slots(table_plan) && built.bytes.iter().any(|&k| takes(u32::from(k)));
            if reach as usize > built.words.len() {
                made.truncate(start);
                crate::port::bump(&crate::port::BESIDE[4]);
                return Err(4);
            }
            let key = [built.chunk as u64, built.offset, built.list, built.live];
            let placed = match built.native {
                // An entry by place that this stage's program takes as a slot alone: its word in the words
                // placed for this stage names a view made once of the same bytes (`port::bytes_once`, as a fill
                // gives an entry its layout has learnt), which every program reads; the layout learns it.
                _ if viewed => {
                    let mut words = built.words.clone();
                    let mut left = 0;
                    let mut all = true;
                    for &k in built.bytes.iter() {
                        let k = u32::from(k);
                        if !takes(k) {
                            left += 1;
                            continue;
                        }
                        if let Described::Transient(layout) = described {
                            crate::port::take(layout, false, k);
                        }
                        // SAFETY: an entry of the table in the view heap, 32 bytes (the list was built of it).
                        let r = unsafe { ((table + u64::from(k) * 32) as *const [u64; 4]).read_unaligned() };
                        let view = match crate::descriptor::stage::fast(&r, false, false) {
                            Some(crate::descriptor::stage::Fast::Bytes(a, len)) => crate::port::bytes_once(host, &r, a, len),
                            _ => None,
                        };
                        match (view, words.get_mut(k as usize)) {
                            (Some(view), Some(word)) => *word = view,
                            _ => all = false,
                        }
                    }
                    if !all {
                        made.truncate(start);
                        crate::port::bump(&crate::port::BESIDE[5]);
                        return Err(3);
                    }
                    crate::port::bump(&crate::port::PAST[1]);
                    crate::port::spare(heap, host, &words, left, version)
                }
                Some((was, p)) if was == key && p.version == version => Some(p),
                _ => {
                    let p = crate::port::spare(heap, host, &built.words, built.bytes.len() as u32, version);
                    built.native = p.map(|p| (key, p));
                    p
                }
            };
            let Some(p) = placed else {
                made.truncate(start);
                return Err(6);
            };
            made.push((slot, p.at * 32));
            note_lie(slot, p.at, p.len, 2);
        }
        if made.len() == start {
            return Err(8);
        }
        // (Words unpacked, above: each table's words, from the processor's copy of the version's, carry no packed
        // shift; a table whose place is not kept, or no copy, goes to the walk as before.)
        if !packed_shifts {
            let shifted = match host.words_copy(version as usize) {
                None => true,
                Some(mirror) => made[start..].iter().any(|m| match lie[..lies].iter().find(|l| l.0 == m.0) {
                    None => true,
                    // SAFETY: the table's words in the copy of the version's words (as the flat copy below).
                    Some(&(_, at, len, _)) => has_packed_shift(unsafe { std::slice::from_raw_parts(mirror.add(at as usize), len as usize) }),
                }),
            };
            if shifted {
                made.truncate(start);
                crate::port::bump(&crate::port::REFUSED[3]);
                return Err(1);
            }
        }
        // `LARP_FLAT_NATIVE`: each flat table's words, from the processor's copy of the version's words, put
        // at a 256-byte place of the list's scratch with the room a flat view reads (as the walk's copy of a
        // list it placed elsewhere). Check mode: kept for the walk to compare, nothing bound.
        if flat_ok {
            let Some(mirror) = host.words_copy(version as usize) else {
                made.truncate(start);
                return Err(8);
            };
            self.flat_native.clear();
            for &(slot, _) in &plan.flat_tables {
                let Some(&(_, at, len, kind)) = lie[..lies].iter().find(|l| l.0 == slot) else {
                    if made[start..].iter().any(|m| m.0 == slot) {
                        // Placed but its place not kept (more tables than kept): the walk binds it.
                        made.truncate(start);
                        self.flat_native.clear();
                        return Err(8);
                    }
                    // A flat table of the sampler heap or one not bound: the walk's null flat table.
                    continue;
                };
                // SAFETY: `len` dwords at `at` of the copy, which has a dword for every slot and the spare ones.
                let from = unsafe { std::slice::from_raw_parts(mirror.add(at as usize), len.max(1) as usize) };
                if crate::port::flat_native() == 2 {
                    // The card's words at the same place too (read back slowly: check mode only), and the size
                    // by where the table lies.
                    let n = len.max(1) as usize;
                    let card = host.words(version as usize, heap.count()).map(|(w, _, _)| unsafe { std::slice::from_raw_parts(w.add(at as usize), n) }.to_vec());
                    let bucket = match n { 0..=16 => 0, 17..=64 => 1, 65..=256 => 2, 257..=1024 => 3, _ => 4 };
                    crate::port::FLAT_SIZES[usize::from(kind) * 5 + bucket].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    crate::port::FLAT_SIZES[15 + usize::from(kind)].fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
                    if card.as_deref().is_some_and(|c| c != from) {
                        crate::port::FLAT_SIZES[18].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    self.flat_check.push((slot, from.to_vec(), card.unwrap_or_default(), kind));
                    continue;
                }
                // A list placed in the spare dwords (on 256 bytes, with 64 KiB after the last): read where it lies.
                // A table read in place (a few words, at any dword): its words copied to the list's scratch.
                let lies_at = (kind != 0)
                    .then(|| host.words_gpu(version as usize))
                    .flatten()
                    .map(|base| base + u64::from(at) * 4)
                    .filter(|va| va.is_multiple_of(PROMO_ALIGN));
                let gpu = match lies_at {
                    Some(va) => {
                        crate::port::bump(&crate::port::FLAT[3]);
                        va
                    }
                    None => {
                        // A probe with the counts on: the copy repeats one made in this list for the same place
                        // of the same version, with the same words or others; by size.
                        if crate::port::counts_on() {
                            use std::hash::{Hash, Hasher};
                            let mut h = std::collections::hash_map::DefaultHasher::new();
                            from.hash(&mut h);
                            let h = h.finish();
                            thread_local! { static SEEN: std::cell::RefCell<(u64, std::collections::HashMap<(u32, u32, u32), u64>)> = std::cell::RefCell::new((0, std::collections::HashMap::new())); }
                            let was = SEEN.with(|c| {
                                let mut c = c.borrow_mut();
                                if c.0 != list.id() {
                                    c.0 = list.id();
                                    c.1.clear();
                                }
                                c.1.insert((version, at, len), h)
                            });
                            let n = &crate::port::PROBE2;
                            n[match was { None => 0, Some(w) if w == h => 1, Some(_) => 2 }].fetch_add(1, Ordering::Relaxed);
                            n[3 + match len { 0..=16 => 0, 17..=64 => 1, 65..=256 => 2, _ => 3 }].fetch_add(1, Ordering::Relaxed);
                        }
                        // `LARP_FLAT_MEMO=1`, off by default: the copy this thread made in this list of the same
                        // dwords of the same version (PB2: 13.6 M of 33.8 M copies repeat one, none with other
                        // words; a table's words in a version stand from its bind to the card's read, which the
                        // tables read in place rest on).
                        let memo = crate::port::flat_memo();
                        let kept = if memo { flat_memo_get(list.id(), version, at, len) } else { None };
                        match kept {
                            Some(gpu) => {
                                crate::port::bump(&crate::port::FLAT_MEMO[0]);
                                gpu
                            }
                            None => {
                                let Some((_, _, gpu, _)) = self.put_tail(list, heap_key, host, from, FLAT_CBV_BYTES, false) else {
                                    made.truncate(start);
                                    self.flat_native.clear();
                                    return Err(6);
                                };
                                crate::port::bump(&crate::port::FLAT[0]);
                                if memo {
                                    flat_memo_put(list.id(), version, at, len, gpu);
                                }
                                gpu
                            }
                        }
                    }
                };
                self.flat_native.push((slot, gpu));
            }
            if crate::port::flat_native() == 2 {
                // Check: the walk binds the stage and compares its flat words with the copies kept.
                made.truncate(start);
                return Err(1);
            }
        }
        // `LARP_FLAT_NATIVE`: each promoted constant view's word, from the processor's copy: the bind
        // resolves it (`resolve_promo_native`) as the walk resolves its list's word; one it could not (a view
        // of another kind, constants not made once where the view reads them whole) sends the stage to the
        // walk.
        self.native_lies.clear();
        self.native_lies.extend_from_slice(&lie[..lies]);
        self.native_version = version;
        if promo_ok {
            let Some(mirror) = host.words_copy(version as usize) else {
                made.truncate(start);
                return Err(8);
            };
            for cbv in &plan.promo_cbvs {
                let ok = match lie[..lies].iter().find(|l| l.0 == cbv.table_slot) {
                    None => true,
                    Some(&(_, _, len, _)) if u32::from(cbv.entry_idx) >= len => true,
                    Some(&(_, at, _, _)) => {
                        // SAFETY: a dword of the copy within the table's words.
                        let word = unsafe { mirror.add(at as usize + usize::from(cbv.entry_idx)).read() };
                        let ok = word == host.title_null()
                            || word & larp_shader::emit::CONSTANTS_IN_HEAP != 0
                            || crate::port::once_va(word).is_some_and(|(_, bytes)| promoted_reach(cbv.max_bytes) <= bytes);
                        // Why, counted: a plain view's slot (no constants made once there), or constants made
                        // once but fewer bytes than the program reads.
                        if !ok {
                            let why = usize::from(crate::port::once_va(word).is_some());
                            crate::port::bump(&crate::port::PROMO_WHY[why]);
                        }
                        ok
                    }
                };
                if !ok {
                    crate::port::bump(&crate::port::REFUSED[2]);
                    made.truncate(start);
                    self.flat_native.clear();
                    return Err(1);
                }
            }
        }
        // A table of another heap (samplers): as the walk does.
        for table_plan in &plan.tables {
            let slot = table_plan.slot;
            if let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot))
                && heap.index(table).is_none()
            {
                for u in &table_plan.used {
                    if !self.past_host(u, compute) {
                        self.table_entry(list, u, compute, None);
                    }
                }
            }
        }
        Ok((host.gpu_handle(view), version))
    }

    /// [`State::table_lists`], with the bind's vectors: the words of the
    /// stage's own lists, where it reads each table's list, the entries a
    /// table selects.
    ///
    /// A table's list is built at the first bind that reads it and found at
    /// later ones ([`State::stand`]). The stage reads it as it is, unless it
    /// is shown the unsigned twin of a view at an entry (`crate::halves`),
    /// reads an entry named by its bytes' place that its program does not
    /// take so ([`bytes_word`]), or names or selects an entry at or past the
    /// table's size: then it reads a list of its own, made at this bind, the
    /// table's with the twins and those entries' views in place and the null
    /// slot past the table's end.
    ///
    /// The stage reads its lists through one raw view of a scratch chunk: a
    /// list that lies in another chunk than the bind's is copied into it,
    /// its words only, and lies there from then on.
    #[allow(clippy::too_many_arguments)]
    fn stage_lists(
        &mut self,
        list: &HostList,
        (stage, packed_shifts): (&crate::pipeline::host::Stage, bool),
        plan: &crate::pipeline::host::Plan,
        compute: bool,
        made: &mut Vec<(u8, u32)>,
        flat_vas: &mut Vec<(u8, u64)>,
        table_ats: &mut Vec<(u8, At)>,
        (words, starts, selected): (&mut Vec<u32>, &mut Vec<Placed>, &mut Vec<u32>),
    ) -> Option<Option<D3D12_GPU_DESCRIPTOR_HANDLE>> {
        // (`LARP_STORE_PROVENANCE=1`.)
        let provenance = crate::perf_flags::store_provenance().then(|| &stage.translated().host.store_provenance);
        let has_flat = !plan.flat_tables.is_empty();
        let need_t252 = plan.needs_t252;
        #[cfg(feature = "diagnostics")]
        use crate::descriptor::host::drawstat;
        let Some(heap) = (match self.heaps[0] {
            0 => None,
            h => Some(crate::descriptor::heap(h as This)),
        }) else {
            once!("draw: dropped, a stage reads its tables through lists without a bound view heap");
            return None;
        };
        let host = heap.host()?;
        let heap_key = std::ptr::from_ref(heap) as usize;
        let staged_here = crate::descriptor::stage::region_in(&host.heap);
        // Live from here, before any look at a staged view
        // (`crate::descriptor::stage::Live`): what the lists name and made
        // readable stands while the state stays live.
        let live = self.live.begin();
        self.seen.begin(list, live);
        // The counts the lists stand under, before any record's slot is
        // loaded: a count that moves after this is found moved at the next
        // bind.
        let now = {
            let moved = crate::descriptor::stage::moved();
            self.seen.refreshes_now(list);
            self.seen.textures_now(list);
            self.seen.objects_now();
            Counts {
                moved,
                buffers: self.seen.buffers_emptied,
                textures: self.seen.textures_emptied,
                objects: self.seen.objects_emptied,
            }
        };
        // `LARP_TABLE_NATIVE`: every view table of the stage read where the title put it. (`check`: only
        // compared with the lists built below, which the stage then reads.)
        let mut checked = None;
        if crate::port::native() != 0 {
            let mut theirs = Vec::new();
            let check = crate::port::native() == 2;
            self.flat_check.clear();
            match self.native_lists(list, heap, host, (heap_key, staged_here, now), (plan, packed_shifts), compute, if check { &mut theirs } else { &mut *made }) {
                Ok((_, version)) if check => {
                    crate::port::stage_bound(0);
                    checked = Some((theirs, version));
                }
                Ok((view, _)) => {
                    crate::port::stage_bound(0);
                    self.native_used = true;
                    flat_vas.extend(self.flat_native.drain(..));
                    return Some(Some(view));
                }
                Err(why) => crate::port::stage_bound(why),
            }
        }
        // (The walk: the translation from here on.)
        let t = stage.translated();
        if !t.host.half_views.is_empty() {
            crate::halves::add(crate::halves::N::Binds, 1);
        }
        let cache_on = draw_byte_views_cache_on() && !has_flat;
        let list_id = list.id();
        if cache_on && self.own_cache_list != list_id {
            self.own_cache_list = list_id;
            self.own_table_cache.clear();
        }
        let single_table_stage = plan.tables.len() == 1;
        let mut last_own_cache_key: Option<(usize, u64, usize)> = None;
        for table_plan in &plan.tables {
            let slot = table_plan.slot;
            let Some(&Root::Table(table)) = self.roots_ref(compute).get(usize::from(slot)) else {
                continue;
            };
            // A table of another heap (samplers): as without lists, its
            // entries' host slots made from the title's records. (The view
            // heap is the bound heap `heap_of` asks first, and the other
            // is a sampler heap: the table is of the view heap exactly
            // when it lies in it.)
            let Some(first) = heap.index(table) else {
                for u in &table_plan.used {
                    if !self.past_host(u, compute) {
                        self.table_entry(list, u, compute, provenance);
                    }
                }
                continue;
            };
            #[cfg(feature = "diagnostics")]
            drawstat::add(drawstat::LIST_TABLES, 1);
            let described = self.table_slots[usize::from(compute)]
                .get(usize::from(slot))
                .filter(|s| s.table == table)
                .map_or(Described::None, |s| s.described);
            let at = match described {
                Described::None => {
                    once!(
                        slot,
                        table = format_args!("{table:#x}"),
                        "descriptor table: a draw or dispatch reads one nothing described (not the table of its \
                         thread's last fill, not a persistent table), it is dropped"
                    );
                    crate::tablefill::add(crate::tablefill::N::Dropped, 1);
                    return None;
                }
                Described::Transient(_) => At::Slot(slot),
                Described::Persistent(i) => At::Persistent(i),
            };
            // The entries the stage reads beside those it names: those it selects by a root constant,
            // those it moves halves through (a range of several views names only its first). With
            // `LARP_STORE_PROVENANCE=1`: the entries it stores to, exactly.
            let writes = TableWrites { provenance, slot };
            // A used-resource record describes the first entry of a range.
            // Also visit statically written entries farther into that range.
            let exact = writes.provenance.map_or(&[][..], |stores| {
                let entries = &stores.written_table_uavs;
                &entries[entries.partition_point(|entry| entry.0 < slot)
                    ..entries.partition_point(|entry| entry.0 <= slot)]
            });
            let additional_store = |dword: u32| {
                !table_plan.named.get((dword / 8) as usize).is_some_and(Option::is_some)
            };
            let picks: &[u32] = if table_plan.indexed.is_empty()
                && !exact.iter().any(|&(_, dword, _)| additional_store(dword))
                && table_plan.halves.last().is_none_or(|&k| k < LIST_MOST)
            {
                &table_plan.halves
            } else {
                selected.clear();
                selected.extend(table_plan.indexed.iter().map(|index| {
                    let constant = self.user_value(compute, index.constant_slot, RootType::Constants, index.constant_dword);
                    // The shader adds i32 byte offsets and shifts by 5.
                    index.byte_offset.wrapping_add(constant << index.shift) / 32
                }));
                selected.extend_from_slice(&table_plan.halves);
                selected.extend(exact.iter().filter_map(|&(_, dword, _)| additional_store(dword).then_some(dword / 8)));
                selected.sort_unstable();
                selected.dedup();
                if selected.last().is_some_and(|&k| k >= LIST_MOST) {
                    once!(slot, "table entry: one selected past the most a list holds is not written");
                    selected.retain(|&k| k < LIST_MOST);
                }
                &selected[..]
            };
            let reads = Reads { named: &table_plan.named, bits: &table_plan.named_bits, picks, writes };
            let flat_min = plan.flat_tables.iter().find(|&&(s, _)| s == slot).map(|&(_, m)| m);
            let table_tail = if flat_min.is_some() { FLAT_CBV_BYTES } else { 0 };
            // `crate::port`: a transient table's list that stands with nothing owed is read as it is, as
            // `stand` would answer (a persistent table's stands under its writes' count, asked there). (With its
            // flat rows held, and not a list of the port's words for a stage that promotes one
            // of the table's constant views.)
            let standing = crate::port::on() && matches!(at, At::Slot(_)) && {
                let b = self.built_ref(compute, at);
                b.made
                    && b.owed == 0
                    && b.counts == now
                    && b.part == self.part
                    && b.list == list_id
                    && b.live == self.live.serial()
                    && b.heap == heap_key
                    && b.writes == 0
                    && b.found.is_empty()
                    && b.port.is_empty()
                    && (table_tail == 0 || !flat_rows_short(b, table_tail))
                    && !(b.ported && plan.promo_cbvs.iter().any(|c| c.table_slot == slot))
            };
            let ported_promo = crate::port::on() && matches!(at, At::Slot(_)) && {
                let b = self.built_ref(compute, at);
                b.ported && plan.promo_cbvs.iter().any(|c| c.table_slot == slot)
            };
            if !standing && !(crate::w4::stage_elide() && !ported_promo && self.stand_idle(list_id, heap_key, compute, at, described, now, reads, table_tail)) {
                let lent = self.lent.take().unwrap_or_default();
                let mut built = std::mem::replace(self.built_mut(compute, at), lent);
                let stood = self.stand(
                    list,
                    host,
                    heap,
                    heap_key,
                    staged_here,
                    (table, first, described),
                    now,
                    reads,
                    slot,
                    &plan.promo_cbvs,
                    table_tail,
                    need_t252,
                    &mut built,
                    single_read_stand(),
                );
                let held = if stood.is_some() {
                    self.hold_flat_rows(list, heap_key, host, table_tail, need_t252, &mut built)
                } else {
                    None
                };
                self.lent = Some(std::mem::replace(self.built_mut(compute, at), built));
                stood?;
                held?;
            }
            table_ats.push((slot, at));
            let reach = (table_plan.named.len() as u32)
                .max(picks.last().map_or(0, |&k| k + 1))
                .max(flat_min.unwrap_or(0));
            // The entries at which the shader is shown the unsigned twin of
            // a 16-bit float or signed view (`crate::halves`).
            let twins = if table_plan.half_dwords.is_empty() {
                Vec::new()
            } else {
                half_twins(heap, &self.live, table, &table_plan.half_dwords)
            };
            let built = self.built_ref(compute, at);
            let len = built.words.len();
            let b_chunk = built.chunk;
            let b_offset = built.offset;
            let b_gpu = built.gpu;
            let b_room = built.room;
            let table_plan_ptr = std::ptr::from_ref(table_plan) as usize;
            // The entries named by their bytes' place that the stage reads
            // and whose word its program takes as a slot alone
            // (`slot_views`): each with the class the layout names it as.
            thread_local! {
                static SCRATCH_VIEWED: std::cell::RefCell<Vec<(u32, ResourceType)>> = const { std::cell::RefCell::new(Vec::new()) };
            }
            let mut viewed = SCRATCH_VIEWED.with(|v| {
                let mut v = v.take();
                v.clear();
                v
            });
            let takes_slots = table_plan.every_slot || table_plan.slot_bits.iter().any(|&w| w != 0);
            if takes_slots && !built.bytes.is_empty() {
                for &k in &built.bytes {
                    let slot = table_plan.slot_bits.get(k as usize / 64).is_some_and(|w| w & 1 << (k % 64) != 0);
                    if (table_plan.every_slot || slot) && reads.has(u32::from(k)) {
                        if let Some(kind) = built
                            .at
                            .get(k as usize)
                            .and_then(|&pos| usize::from(pos).checked_sub(1))
                            .and_then(|idx| built.entries.get(idx))
                            .map(|&e| entry_kind(e))
                        {
                            viewed.push((u32::from(k), kind));
                        }
                    }
                }
            }
            let strip_shifts = should_strip_packed_shifts(t.packed_shifts, &built.words);
            let own_cache_key = (cache_on
                && cfg!(not(feature = "diagnostics"))
                && single_table_stage
                && twins.is_empty()
                && cache_derived_table(strip_shifts, !viewed.is_empty(), &plan.promo_cbvs)
                && !viewed.iter().any(|&(k, kind)| writes.at(k, kind) == Some(true))
                && picks.is_empty()
                && reach as usize <= len)
                .then_some((b_chunk, b_offset, table_plan_ptr));
            if !strip_shifts && twins.is_empty() && viewed.is_empty() && reach as usize <= len {
                SCRATCH_VIEWED.with(|v| *v.borrow_mut() = viewed);
                starts.push(Placed { slot, source: Source::Table(at), len, chunk: b_chunk, offset: b_offset, gpu: b_gpu, room: b_room });
            } else if let Some(key) = own_cache_key
                && let Some(&(own_chunk, own_offset, own_len)) = self.own_table_cache.get(&key)
            {
                SCRATCH_VIEWED.with(|v| *v.borrow_mut() = viewed);
                starts.push(Placed {
                    slot,
                    source: Source::Table(at),
                    len: own_len,
                    chunk: own_chunk,
                    offset: own_offset,
                    gpu: 0,
                    room: 0,
                });
            } else {
                if reach > built.count {
                    once!(
                        slot,
                        reach,
                        count = built.count,
                        "table entry: a stage names or selects one at or past the table's size, it reads the null \
                         slot"
                    );
                }
                if has_flat {
                    let rem = words.len() % 64;
                    if rem != 0 {
                        words.resize(words.len() + (64 - rem), host.title_null());
                    }
                }
                let start = words.len();
                words.extend_from_slice(&built.words);
                let own_len = if has_flat { len.max(reach as usize).next_multiple_of(4) } else { len.max(reach as usize) };
                words.resize(start + own_len, host.title_null());
                // Each twin made readable as the kind the layout names its
                // entry as. A place the layout does not name has no twin:
                // the title wrote no record there, and it reads the null
                // slot as in the table's list.
                let kinds: Vec<Option<ResourceType>> = if twins.is_empty() {
                    Vec::new()
                } else {
                    twins
                        .iter()
                        .map(|(k, ..)| built.entries.iter().find(|&&e| e & crate::tablefill::INDEX == *k).map(|&e| entry_kind(e)))
                        .collect()
                };
                if !twins.is_empty() {
                    crate::halves::add(crate::halves::N::Fresh, 1);
                }
                for ((k, view, twin), kind) in twins.iter().zip(kinds) {
                    let Some(kind) = kind else {
                        continue;
                    };
                    let word = self.twin_entry(list, host, heap_key, view, twin, kind, writes.at(*k, kind))?;
                    if let Some(w) = words.get_mut(start + *k as usize) {
                        *w = word;
                    }
                }
                if table_plan.every_slot {
                    crate::tablefill::add(crate::tablefill::N::ByteViewsEvery, viewed.len() as u64);
                }
                for &(k, kind) in &viewed {
                    let Some(word) = self.view_entry(list, host, heap_key, table + u64::from(k) * 32, kind, writes.at(k, kind)) else {
                        SCRATCH_VIEWED.with(|v| *v.borrow_mut() = viewed);
                        return None;
                    };
                    if let Some(w) = words.get_mut(start + k as usize) {
                        *w = word;
                    }
                }
                if !t.packed_shifts {
                    strip_table_words_shifts(&mut words[start..]);
                }
                SCRATCH_VIEWED.with(|v| *v.borrow_mut() = viewed);
                starts.push(Placed { slot, source: Source::Own(start), len: words.len() - start, chunk: 0, offset: 0, gpu: 0, room: 0 });
                last_own_cache_key = own_cache_key;
            }
            // Diagnostics: the constant views in the heap view this stage
            // reads past their size (`crate::constcheck::read_past`).
            #[cfg(feature = "diagnostics")]
            if let Some(placed) = starts.last() {
                for &(dword, end, computed) in &table_plan.constant_reads {
                    let k = (dword / 8) as usize;
                    let word = match placed.source {
                        Source::Table(at) => self.built_ref(compute, at).words.get(k).copied(),
                        Source::Own(start) => words[start..start + placed.len].get(k).copied(),
                    };
                    if word.is_some_and(|w| w & larp_shader::emit::CONSTANTS_IN_HEAP != 0)
                        && let Some(View::Constant(address, size)) = crate::descriptor::view(table + k as u64 * 32)
                    {
                        let place = (std::ptr::from_ref(t) as usize, slot, dword);
                        crate::constcheck::read_past(place, address, size, end, computed, || program_of(self.pipeline, t));
                    }
                }
            }
        }
        // A stage that reads no view table here still reads its view when `t<SLOT_TABLES>` is bound.
        let lone = starts.is_empty();
        if lone && need_t252 {
            words.push(host.title_null());
            starts.push(Placed { slot: 0, source: Source::Own(0), len: 1, chunk: 0, offset: 0, gpu: 0, room: 0 });
        }
        // The stage's own lists, together.
        if !words.is_empty() {
            let own_tail = if has_flat { words.len() as u64 * 4 + FLAT_CBV_BYTES } else { 0 };
            let (chunk, offset, gpu, room) = self.put_tail(list, heap_key, host, words, own_tail, need_t252)?;
            for p in starts.iter_mut() {
                if let Source::Own(start) = p.source {
                    let delta = start as u64 * 4;
                    (p.chunk, p.offset, p.gpu, p.room) = (chunk, offset + delta, gpu + delta, room.saturating_sub(delta));
                }
            }
            if cache_on
                && cfg!(not(feature = "diagnostics"))
                && starts.len() == 1
                && let Some(key) = last_own_cache_key
            {
                self.own_table_cache.insert(key, (starts[0].chunk, starts[0].offset, starts[0].len));
            }
        }
        let view = if need_t252 {
            let mut target = starts.iter().find(|p| matches!(p.source, Source::Own(_))).unwrap_or(&starts[0]).chunk;
            for _ in 0..3 {
                let stride_of = |len: usize| if has_flat { len.max(1).next_multiple_of(64) } else { len };
                let away: usize = starts.iter().filter(|p| p.chunk != target).map(|p| stride_of(p.len)).sum();
                if away == 0 {
                    break;
                }
                let away_tail = if has_flat { away as u64 * 4 + FLAT_CBV_BYTES } else { 0 };
                let (chunk, offset, gpu, room, to) = self.place_tail(list, heap_key, host, away, away_tail, true)?;
                let mut at = 0;
                for p in starts.iter_mut().filter(|p| p.chunk != target) {
                    let rows = if has_flat { p.len.next_multiple_of(4) } else { p.len };
                    {
                        let from: &[u32] = match p.source {
                            Source::Table(table) => &self.built_ref(compute, table).words,
                            Source::Own(start) => &words[start..start + p.len],
                        };
                        // SAFETY: room for `away` words at `to`, of the list's scratch memory.
                        unsafe {
                            std::ptr::copy_nonoverlapping(from.as_ptr(), to.add(at), from.len());
                            for k in from.len()..rows {
                                *to.add(at + k) = host.title_null();
                            }
                        }
                    }
                    let delta = at as u64 * 4;
                    (p.chunk, p.offset, p.gpu, p.room) = (chunk, offset + delta, gpu + delta, room.saturating_sub(delta));
                    if let Source::Table(table) = p.source {
                        let built = self.built_mut(compute, table);
                        (built.chunk, built.offset, built.gpu, built.room, built.rows) = (p.chunk, p.offset, p.gpu, p.room, rows);
                        crate::tablefill::add(crate::tablefill::N::Copied, 1);
                    }
                    at += stride_of(p.len);
                }
                target = chunk;
            }
            #[cfg(feature = "diagnostics")]
            if crate::shows::stale_any() {
                for p in starts.iter() {
                    let list_words: &[u32] = match p.source {
                        Source::Table(table) => &self.built_ref(compute, table).words,
                        Source::Own(start) => &words[start..start + p.len],
                    };
                    crate::shows::listed(list_words, |word| host.cpu(table_word_slot(word)).ptr, || program_of(self.pipeline, t));
                }
            }
            if starts.iter().all(|p| p.chunk == target)
                && !self.list_views.contains_key(&(heap_key, target))
                && let Some((buffer, width)) = list.scratch_chunk_resource(target)
                && let Some(view) = self.single(heap_key, host)
            {
                host.raw_at(view, &buffer, 0, width);
                self.list_views.insert((heap_key, target), view);
            }
            let view = match self.list_views.get(&(heap_key, target)) {
                Some(&view) if starts.iter().all(|p| p.chunk == target) => view,
                _ => {
                    once!("draw: dropped, a stage's table lists could not be put in one scratch chunk");
                    return None;
                }
            };
            // `LARP_TABLE_NATIVE=check`: the words the stage would have read in place, against its lists.
            if let Some((theirs, version)) = checked.take()
                && let Some((native, _, slots)) = host.words(version as usize, heap.count())
            {
                for (slot, at) in theirs {
                    let Some(p) = starts.iter().find(|p| p.slot == slot) else {
                        crate::port::compared(slot, compute, u32::MAX, 0, 0);
                        continue;
                    };
                    let old: &[u32] = match p.source {
                        Source::Table(table) => &self.built_ref(compute, table).words,
                        Source::Own(start) => &words[start..start + p.len],
                    };
                    let persistent = matches!(p.source, Source::Table(At::Persistent(_)));
                    for (k, &word) in old.iter().enumerate() {
                        if (at / 32) as usize + k >= (slots + crate::port::SPARE) as usize {
                            break;
                        }
                        // SAFETY: the words of this table in the version it was placed in, within its dwords.
                        let theirs = unsafe { native.add((at / 32) as usize + k).read() };
                        crate::port::compared(slot, compute, k as u32 | u32::from(persistent) << 31, word, theirs);
                    }
                }
            }
            Some(host.gpu_handle(view))
        } else {
            None
        };
        if !lone {
            made.extend(starts.iter().map(|p| (p.slot, (p.offset * 8) as u32)));
            if has_flat {
                // `LARP_FLAT_NATIVE=check`: the native copy's words against the walk's.
                if !self.flat_check.is_empty() {
                    for (slot, mine, card, kind) in std::mem::take(&mut self.flat_check) {
                        if let Some(p) = starts.iter().find(|p| p.slot == slot) {
                            let theirs: &[u32] = match p.source {
                                Source::Table(table) => &self.built_ref(compute, table).words,
                                Source::Own(start) => &words[start..start + p.len],
                            };
                            let n = theirs.len().min(mine.len());
                            let other = (0..n).filter(|&k| theirs[k] != mine[k]).count() + theirs.len().abs_diff(mine.len()).min(1);
                            crate::port::FLAT[1].fetch_add(n as u64, Ordering::Relaxed);
                            crate::port::FLAT[2].fetch_add(other as u64, Ordering::Relaxed);
                            let card_other = (0..n.min(card.len())).filter(|&k| theirs[k] != card[k]).count();
                            if other != 0 {
                                crate::port::FLAT_SIZES[19 + usize::from(kind)].fetch_add(1, Ordering::Relaxed);
                                if card_other == 0 {
                                    crate::port::FLAT_SIZES[22].fetch_add(1, Ordering::Relaxed);
                                }
                            }
                            if other != 0 && crate::port::FLAT_SIZES[23].fetch_add(1, Ordering::Relaxed) < 12 {
                                let own = matches!(p.source, Source::Own(_));
                                tracing::warn!(slot, kind, own, len = theirs.len(), mine_len = mine.len(), card_other, theirs = ?&theirs[..theirs.len().min(12)], mine = ?&mine[..mine.len().min(12)], card = ?&card[..card.len().min(12)], "flat native (check): the copy's words differ from the walk's");
                            }
                        }
                    }
                }
                for &(slot, _) in &plan.flat_tables {
                    if let Some(p) = starts.iter().find(|p| p.slot == slot) {
                        if p.gpu != 0 && p.gpu.is_multiple_of(PROMO_ALIGN) && p.room >= FLAT_CBV_BYTES {
                            flat_vas.push((slot, p.gpu));
                        } else {
                            let from: &[u32] = match p.source {
                                Source::Table(table) => &self.built_ref(compute, table).words,
                                Source::Own(start) => &words[start..start + p.len],
                            };
                            let copy_words = from.to_vec();
                            let (_, _, gpu, _) = self.put_tail(list, heap_key, host, &copy_words, FLAT_CBV_BYTES, false)?;
                            crate::host::FLAT_TABLE_STATS[1].fetch_add(1, Ordering::Relaxed);
                            flat_vas.push((slot, gpu));
                        }
                    }
                }
            }
        }
        Some(view)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn stand_idle(
        &mut self,
        list: u64,
        heap_key: usize,
        compute: bool,
        at: At,
        described: Described,
        now: Counts,
        reads: Reads<'_>,
        tail: u64,
    ) -> bool {
        let (part, live) = (self.part, self.live.serial());
        let built = match at {
            At::Slot(slot) => self.table_slots[usize::from(compute)].get_mut(usize::from(slot)).map(|at| &mut *at.built),
            At::Persistent(i) => self.persistent.get_mut(&i).map(|built| &mut **built),
        };
        let Some(built) = built else {
            return false;
        };
        let writes = match described {
            Described::Persistent(i) => crate::tablefill::writes(i),
            _ => 0,
        };
        let stands = built.made
            && built.part == part
            && built.list == list
            && built.live == live
            && built.heap == heap_key
            && built.writes == writes
            && built.counts == now
            && (tail == 0 || !flat_rows_short(built, tail));
        if !stands {
            return false;
        }
        if built.owed != 0 {
            let named = built.owing.iter().zip(reads.bits).any(|(owing, bits)| owing & bits != 0);
            if named || reads.picks.iter().any(|&k| !reads.names(k) && built.owes(k)) {
                return false;
            }
        }
        built.found.clear();
        crate::tablefill::add(crate::tablefill::N::Found, 1);
        if built.owed == 0 {
            crate::tablefill::add(crate::tablefill::N::Skipped, 1);
        }
        crate::w4::count(crate::w4::Count::StageStood);
        true
    }

    /// Makes `built` the list of the view table at `table`, descriptor
    /// `first` of `heap`, as `described` lays it out, for a bind by a stage
    /// that reads the entries `reads`, under the counts `now` ([`Built`]).
    /// Where the list does not stand it is built: every entry's slot taken,
    /// the memory of those the stage reads made readable, but for the
    /// entries carried from the list of the fill before ([`Built`]), whose
    /// owed work is then done as a standing list's (and theirs alone: the
    /// build did the work of the entries it found). Where it
    /// stands, a staged slot that may have moved has every entry taken
    /// again, and a count moved leaves owed the work of the entries whose
    /// work lasted until it ([`Lasts`]); then, if any entry is owed, the
    /// work owed by the entries the stage reads is done, and nothing else
    /// is read. None (and the list not made) if the description gives no
    /// layout, an entry needs a single slot and none is free, or there is no
    /// scratch memory.
    #[allow(clippy::too_many_arguments)]
    fn stand(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        heap: &crate::descriptor::Heap,
        heap_key: usize,
        staged_here: bool,
        (table, _first, described): (u64, u32, Described),
        now: Counts,
        reads: Reads<'_>,
        table_slot: u8,
        promo_cbvs: &[larp_shader::emit::PromoCbv],
        tail: u64,
        need_view: bool,
        built: &mut Built,
        single_read: bool,
    ) -> Option<()> {
        use crate::tablefill::{self, N};
        let writes = match described {
            Described::Persistent(i) => tablefill::writes(i),
            _ => 0,
        };
        // `crate::port`: a stage that promotes one of this table's constant views reads what the walk notes
        // for it (`promo_cache`), which the port's words do not carry: such a stage has the list built by the
        // walk.
        let promo_here = promo_cbvs.iter().any(|c| c.table_slot == table_slot);
        let stands = built.made
            && built.part == self.part
            && built.list == list.id()
            && built.live == self.live.serial()
            && built.heap == heap_key
            && built.writes == writes
            && !(built.ported && promo_here);
        // The entries with a record: those in the heap ([`entries_in`]).
        let in_heap = entries_in(heap, table);
        let single_read = single_read && matches!(described, Described::Transient(_));
        let handle = |k: u32| table + u64::from(k) * 32;
        let read_record = |k: u32| TableRecord::read(handle(k), k < in_heap, single_read);
        // `crate::port`: the list from the words the table's fill left, with no walk. With entries left to the
        // walk (`port` kept, else empty): the others' words in the build below.
        let mut port = Vec::new();
        if !stands && !built.port.is_empty() {
            port = std::mem::take(&mut built.port);
            let whole = port.get(6) == Some(&0);
            let done = if staged_here && whole && !promo_here {
                self.stand_ported(list, host, heap_key, (table, described), now, &port, (tail, need_view), built)
            } else {
                None
            };
            if let Some(done) = done {
                port.clear();
                built.port = port;
                return done;
            }
            // (Its words are this table's, read with this heap.)
            let ours = staged_here
                && !whole
                && !promo_here
                && port.len() >= crate::port::HEAD
                && u64::from(port[0]) | u64::from(port[1]) << 32 == table
                && u64::from(port[2]) | u64::from(port[3]) << 32 == self.heaps[0] as u64;
            if !ours {
                port.clear();
            }
        }
        if !stands {
            built.ported = false;
        }
        let promo_reaches = (single_read && (!stands || built.counts.moved != now.moved))
            .then(|| table_promo_reaches(promo_cbvs, table_slot));
        let min_reach = |k| {
            if let Some(reaches) = &promo_reaches {
                return reaches.binary_search_by_key(&k, |&(entry, _)| entry)
                    .map_or(0, |i| reaches[i].1);
            }
            promo_cbvs.iter()
                .filter(|c| c.table_slot == table_slot && u32::from(c.entry_idx) == k)
                .map(|c| promoted_reach(c.max_bytes))
                .max()
                .unwrap_or(0)
        };
        if !stands {
            // Built from the list of the fill before at this root slot
            // ([`Built`]), where that list would stand now but for the new
            // fill: it stood when this fill was bound, in the same part of
            // the title's list, host list, live serial and view heap, with
            // no staged slot moved since its words were taken, and the
            // layout is the same one and, read now, names the same entries.
            let layout = match described {
                Described::Transient(layout) => layout,
                _ => 0,
            };
            let from_before = std::mem::take(&mut built.prior)
                && layout != 0
                && built.layout == layout
                && built.part == self.part
                && built.list == list.id()
                && built.live == self.live.serial()
                && built.heap == heap_key
                && built.counts.moved == now.moved;
            built.made = false;
            std::mem::swap(&mut built.entries, &mut built.before);
            std::mem::swap(&mut built.bytes, &mut built.before_bytes);
            built.entries.clear();
            built.bytes.clear();
            let count = tablefill::entries(described, &mut built.entries)?;
            const SHAPE: u32 = tablefill::INDEX | 3 << tablefill::CLASS_SHIFT;
            let expected_words = count.max(1) as usize;
            let shape_ok = built.entries.len() == built.before.len()
                && built.entries.iter().zip(&built.before).all(|(e, old)| (e ^ old) & SHAPE == 0);
            if from_before && shape_ok && (built.records.len() != built.entries.len() || built.words.len() != expected_words || built.at.len() != expected_words) {
                // Rebuild whole when carried slices disagree with entry/word counts.
                once!(
                    entries = built.entries.len(),
                    records = built.records.len(),
                    words = built.words.len(),
                    at = built.at.len(),
                    count,
                    "descriptor tables: carried list size mismatch; rebuilt whole (said once)"
                );
            }
            let from_before = from_before
                && count == built.count
                && shape_ok
                && built.records.len() == built.entries.len()
                && built.words.len() == expected_words
                && built.at.len() == expected_words;
            // `crate::port`: the words the table's fill left, and of them the slots of bytes and the entries
            // left to this walk, read in step with the entries (the memo's builds are not taken then).
            let ported = {
                use crate::port::HEAD;
                port.len() >= HEAD
                    && port[4] == count
                    && port[7] as usize == built.entries.len()
                    && port.len() >= HEAD + count.max(1) as usize + port[5] as usize + port[6] as usize
            };
            let sorted = if !ported && !from_before && single_read && table_memo_v2_enabled() && !table_memo_probe_enabled() {
                let bind = MemoBind {
                    heap_key,
                    staged_here,
                    now,
                    need_view,
                    tail,
                    writes,
                    count,
                    layout,
                    constants: tail != 0 || !promo_cbvs.is_empty(),
                };
                match self.stand_by_memo_v2(list, host, bind, &read_record, reads, &min_reach, built)? {
                    MemoStand::Made => return Some(()),
                    MemoStand::Sorted(sorted) => Some(sorted),
                }
            } else {
                None
            };
            if !ported
                && !from_before
                && single_read
                && table_memo_enabled()
                && !table_memo_probe_enabled()
                && let Some(input) = TransientInput::read(count, &built.entries, &read_record, tail != 0 || !promo_cbvs.is_empty(), |e, r| {
                    self.memo_ready_entry(list, host, staged_here, e, r)
                })
            {
                let epoch = TransientEpoch {
                    frame: crate::frame::current(),
                    part: self.part,
                    list: list.id(),
                    live: self.live.serial(),
                    heap: heap_key,
                    host_heap: host.heap.as_raw() as usize,
                    title_null: host.title_null(),
                    counts: now,
                    need_view,
                };
                self.memo_transient_table(list, host, epoch, input, reads, &min_reach, tail, built)?;
                (built.part, built.list, built.live, built.heap, built.writes) =
                    (epoch.part, epoch.list, epoch.live, heap_key, writes);
                built.title_null = host.title_null();
                (built.counts, built.count, built.layout, built.made) = (now, count, layout, true);
                tablefill::add(N::BuiltTransient, 1);
                tablefill::add(N::Entries, built.entries.len() as u64);
                return Some(());
            }
            if !from_before {
                built.words.clear();
                built.words.resize(count.max(1) as usize, host.title_null());
                built.promo_cache.clear();
                built.at.clear();
                built.at.resize(built.words.len(), 0);
                built.records.clear();
                built.records.resize(built.entries.len(), None);
            }
            // What lasted until a count that moved is owed again by a
            // carried entry, as by a standing list's below.
            let emptied = (built.counts.buffers, built.counts.textures) != (now.buffers, now.textures);
            let opened = built.counts.objects != now.objects;
            // Whether a word is another than the list before had there (the
            // draws recorded before read that list where it lies).
            let mut changed = !from_before;
            let (mut carried, mut next_bytes) = (0u64, 0);
            built.found.clear();
            if from_before {
                built.found.resize(built.words.len().div_ceil(64), 0);
            }
            let plain_on = crate::descriptor::stage::plain_on();
            let mut memo_probe = (layout != 0 && table_memo_probe_enabled()).then(|| {
                let mut hash = blake3::Hasher::new();
                for part in [layout, heap_key as u64, self.live.serial(), now.moved, u64::from(count)] {
                    hash.update(&part.to_le_bytes());
                }
                hash
            });
            if crate::port::native() == 2 {
                crate::port::walked_build(matches!(described, Described::Persistent(_)), from_before);
            }
            let (port_words, port_bytes, port_slow): (&[u32], &[u32], &[u32]) = if ported {
                let (words, rest) = port[crate::port::HEAD..].split_at(count.max(1) as usize);
                let (bytes, rest) = rest.split_at(port[5] as usize);
                (words, bytes, &rest[..port[6] as usize])
            } else {
                (&[], &[], &[])
            };
            let (mut port_byte, mut port_left) = (0, 0);
            for i in 0..built.entries.len() {
                let e = built.entries[i];
                let k = e & tablefill::INDEX;
                let slot = k as TableSlot;
                if ported {
                    if port_slow.get(port_left) == Some(&(i as u32)) {
                        port_left += 1;
                    } else {
                        // No record read: the word its fill took, which the list needs nothing more of.
                        let word = port_words[k as usize];
                        if from_before {
                            next_bytes += usize::from(built.before_bytes.get(next_bytes) == Some(&slot));
                            built.found[k as usize / 64] |= 1 << (k % 64);
                        }
                        if port_bytes.get(port_byte) == Some(&k) {
                            port_byte += 1;
                            built.bytes.push(slot);
                        }
                        let own = if word & PORT_PLACE != 0 { Own::Place } else { Own::None };
                        if let Some(pos) = built.promo_cache.iter().position(|(idx, _)| *idx == slot) {
                            built.promo_cache.swap_remove(pos);
                        }
                        built.ported = true;
                        changed |= word != built.words[k as usize];
                        built.words[k as usize] = word;
                        built.at[k as usize] = i as u16 + 1;
                        built.records[i] = None;
                        built.entries[i] = walked(e, &Entry { word, owed: false, lasts: Lasts::List, own });
                        continue;
                    }
                }
                let input = match sorted.as_ref().map_or(SortedEntry::Unread, |sorted| sorted.entry(i, host.title_null(), built, &mut changed)) {
                    SortedEntry::Listed => continue,
                    SortedEntry::Read(record) => record,
                    SortedEntry::Unread => read_record(k),
                };
                let record = input.words();
                if let Some(hash) = &mut memo_probe {
                    hash.update(&(e & SHAPE).to_le_bytes());
                    hash.update(&[u8::from(record.is_some())]);
                    if let Some(words) = record {
                        let words = if single_read { words } else { crate::descriptor::record_words(handle(k)) };
                        for word in words {
                            hash.update(&word.to_le_bytes());
                        }
                    }
                }
                // The entry of the list before, if its word was found from
                // this very record; and whether its word names bytes by
                // their place (the slots of those are in the entries' order).
                let before = (from_before && record.is_some() && built.records[i] == record).then(|| built.before[i]);
                let was_bytes = from_before && built.before_bytes.get(next_bytes) == Some(&slot);
                next_bytes += usize::from(was_bytes);
                // Carried: a staged view's slot or the null slot, bytes'
                // place, the place of constants the card reads in place.
                let carries = |old: u32| match Own::of(old) {
                    Own::None => true,
                    Own::Place => was_bytes || built.words[k as usize] & larp_shader::emit::CONSTANTS_IN_HEAP != 0,
                    Own::View | Own::Refused => false,
                };
                let kept = match before {
                    Some(old) if carries(old) => {
                        #[cfg(feature = "diagnostics")]
                        self.carry_checked(list, input, host, heap_key, staged_here, handle(k), old, built.words[k as usize], was_bytes);
                        built.entries[i] = match Lasts::of(old) {
                            Lasts::Counts if emptied => old | OWED,
                            Lasts::Opening if opened => old | OWED,
                            _ => old,
                        };
                        if was_bytes {
                            built.bytes.push(slot);
                        }
                        carried += 1;
                        continue;
                    }
                    // A single slot of the list's own with a view of the
                    // record: taken again for the same record, as at a walk
                    // again. (A constant view's bytes are taken anew.)
                    Some(old) if Own::of(old) != Own::Place => Some((Own::of(old), table_word_slot(built.words[k as usize]))),
                    _ => None,
                };
                if from_before {
                    built.found[k as usize / 64] |= 1 << (k % 64);
                }
                // `LARP_PLAIN_VIEWS=1`: the record read once for the two kinds a list needs nothing of but a
                // word: bytes of the fed heap by their place, a plain view by its slot.
                // `LARP_TABLE_NATIVE`: views made once, here only for a stage that promotes none of the
                // table's constant views, the list marked `ported` for those.
                let once_ok = !promo_here;
                let fast = match &record {
                    // (An entry its fill found not plain is not asked again.)
                    Some(r) if plain_on && !ported => {
                        use crate::descriptor::stage::Fast;
                        match crate::descriptor::stage::fast(r, staged_here, entry_kind(e) == ResourceType::Uav) {
                            Some(Fast::Bytes(at, len)) => host
                                .heap_view(at, len)
                                .filter(|_| crate::heapfeed::made_holding(at, u64::from(len)))
                                .map(|units| (larp_shader::emit::BYTES_IN_HEAP | units, Own::Place, true, PromoUpdate::Clear))
                                // `LARP_TABLE_NATIVE`: bytes the heap's view has no place for, by a view of
                                // the record made once.
                                .or_else(|| {
                                    crate::port::bytes_once(host, r, at, len).filter(|_| once_ok).map(|index| {
                                        built.ported = true;
                                        (index, Own::None, false, PromoUpdate::Clear)
                                    })
                                }),
                            Some(Fast::Slot(index, texture)) => {
                                Some((if texture { index } else { pack_table_word(index, host) }, Own::None, false, PromoUpdate::Clear))
                            }
                            Some(Fast::Framed(index)) => Some((pack_table_word(index, host), Own::None, false, PromoUpdate::Clear)),
                            // Constants in the fed heap: read where they lie, as `table_constants` answers
                            // for them, with no hold of the fed heap's copy (it lives for the run) and no
                            // count taken on it.
                            Some(Fast::Constants(address, size)) => {
                                if crate::heapfeed::holds(address, u64::from(size)) {
                                    host.heap_view(address, size)
                                        .filter(|_| crate::heapfeed::made_holding(address, u64::from(size)))
                                        .map(|units| (larp_shader::emit::CONSTANTS_IN_HEAP | units, Own::Place, false, PromoUpdate::Clear))
                                } else if once_ok {
                                    // `LARP_TABLE_NATIVE`: constants in a buffer on the card outside the fed
                                    // heap, by a view made once.
                                    crate::port::constants_once(host, address, size).map(|index| {
                                        built.ported = true;
                                        (index, Own::None, false, PromoUpdate::Clear)
                                    })
                                } else {
                                    None
                                }
                            }
                            // (A null constant buffer view is noted for the promoted constants, as
                            // `list_entry` does.)
                            Some(Fast::NoConstants) => {
                                host.null_raw().map(|index| (index, Own::None, false, PromoUpdate::Set(BuiltPromo::Zero)))
                            }
                            // `LARP_TABLE_NATIVE`: a placed buffer view of a buffer object's copy with no
                            // entry, by a view made once.
                            None if staged_here && once_ok && entry_kind(e) != ResourceType::Uav => {
                                crate::port::placed_once(host, r).map(|index| {
                                    built.ported = true;
                                    (index, Own::None, false, PromoUpdate::Clear)
                                })
                            }
                            None => None,
                        }
                    }
                    _ => None,
                };
                let (entry, promo_upd) = if let Some((word, own, bytes, promo)) = fast {
                    if bytes {
                        built.bytes.push(slot);
                    }
                    (Entry { word, owed: false, lasts: Lasts::List, own }, promo)
                } else {
                match bytes_word(list, host, input) {
                    Some(word) => {
                        built.bytes.push(slot);
                        (Entry { word, owed: false, lasts: Lasts::List, own: Own::Place }, PromoUpdate::Clear)
                    }
                    None => {
                        self.asked_plain = ported;
                        let entry = self.list_entry(list, input, host, heap_key, staged_here, entry_kind(e), reads.has(k), kept, min_reach(k), ScratchCbvMemo::None, reads.writes.at(k, entry_kind(e)));
                        self.asked_plain = false;
                        entry?
                    }
                }
                };
                match promo_upd {
                    PromoUpdate::Keep => {}
                    PromoUpdate::Clear => {
                        if let Some(pos) = built.promo_cache.iter().position(|(idx, _)| *idx == slot) {
                            built.promo_cache.swap_remove(pos);
                        }
                    }
                    PromoUpdate::Set(bp) => {
                        if let Some(item) = built.promo_cache.iter_mut().find(|(idx, _)| *idx == slot) {
                            item.1 = bp;
                        } else {
                            built.promo_cache.push((slot, bp));
                        }
                    }
                }
                changed |= entry.word != built.words[k as usize];
                built.words[k as usize] = entry.word;
                built.at[k as usize] = i as u16 + 1;
                built.records[i] = record;
                built.entries[i] = walked(e, &entry);
            }
            if let Some(hash) = memo_probe {
                count_table_memo_probe(hash);
            }
            built.owe();
            port.clear();
            built.port = port;
            if changed {
                (built.chunk, built.offset, built.gpu, built.room) =
                    self.put_tail(list, heap_key, host, &built.words, tail, need_view)?;
                built.rows = held_rows(built.words.len(), tail);
            }
            (built.part, built.list, built.live, built.heap, built.writes) =
                (self.part, list.id(), self.live.serial(), heap_key, writes);
            built.title_null = host.title_null();
            (built.counts, built.count, built.layout, built.made) = (now, count, layout, true);
            tablefill::add(if matches!(described, Described::Persistent(_)) { N::BuiltPersistent } else { N::BuiltTransient }, 1);
            tablefill::add(N::Entries, built.entries.len() as u64);
            tablefill::add(N::Bytes, built.bytes.len() as u64);
            if !from_before {
                return Some(());
            }
            tablefill::add(N::Carries, 1);
            tablefill::add(N::Carried, carried);
            tablefill::add(N::CarriesInPlace, u64::from(!changed));
            // (The work owed by the carried entries this stage reads: below,
            // as a standing list's; not that of the entries found anew,
            // whose work this build did.)
        }
        if built.counts.moved != now.moved {
            // Taken again by the function that built it: a word that changed
            // (a staged view's slot moved) is written with the rest anew, as
            // the draws recorded before read the list where it lies.
            tablefill::add(N::Retaken, 1);
            let mut changed = false;
            for e in &mut built.entries {
                let k = *e & tablefill::INDEX;
                // (Bytes named by their place lie there for the run.)
                if built.bytes.contains(&(k as TableSlot)) {
                    continue;
                }
                let word = &mut built.words[k as usize];
                let kept = match Own::of(*e) {
                    Own::None => None,
                    Own::Place => Some((Own::Place, *word)),
                    own => Some((own, table_word_slot(*word))),
                };
                let entry =
                    self.list_entry(list, read_record(k), host, heap_key, staged_here, entry_kind(*e), reads.has(k), kept, min_reach(k), ScratchCbvMemo::None, reads.writes.at(k, entry_kind(*e)));
                let Some((entry, promo_upd)) = entry else {
                    built.made = false;
                    return None;
                };
                match promo_upd {
                    PromoUpdate::Keep => {}
                    PromoUpdate::Clear => {
                        if let Some(pos) = built.promo_cache.iter().position(|(idx, _)| *idx == k as TableSlot) {
                            built.promo_cache.swap_remove(pos);
                        }
                    }
                    PromoUpdate::Set(bp) => {
                        if let Some(item) = built.promo_cache.iter_mut().find(|(idx, _)| *idx == k as TableSlot) {
                            item.1 = bp;
                        } else {
                            built.promo_cache.push((k as TableSlot, bp));
                        }
                    }
                }
                changed |= entry.word != *word;
                *word = entry.word;
                *e = walked(*e, &entry);
            }
            built.owe();
            if changed {
                let Some((chunk, offset, gpu, room)) = self.put_tail(list, heap_key, host, &built.words, tail, need_view) else {
                    built.made = false;
                    return None;
                };
                (built.chunk, built.offset, built.gpu, built.room) = (chunk, offset, gpu, room);
                built.rows = held_rows(built.words.len(), tail);
            }
            built.counts = now;
            return Some(());
        }
        if built.counts != now {
            // What lasted until a count that moved is owed again: bits
            // emptied, a write lock on a buffer object opened.
            let emptied = (built.counts.buffers, built.counts.textures) != (now.buffers, now.textures);
            let opened = built.counts.objects != now.objects;
            if emptied {
                tablefill::add(N::Emptied, 1);
            }
            if opened {
                tablefill::add(N::Opened, 1);
            }
            for e in &mut built.entries {
                match Lasts::of(*e) {
                    Lasts::Counts if emptied => *e |= OWED,
                    Lasts::Opening if opened => *e |= OWED,
                    _ => {}
                }
            }
            built.owe();
            built.counts = now;
        }
        // Nothing owed by any entry: nothing to read.
        if built.owed == 0 {
            built.found.clear();
            if stands {
                tablefill::add(N::Found, 1);
                tablefill::add(N::Skipped, 1);
            }
            return Some(());
        }
        // The work owed by the entries this stage reads: those it names,
        // then those the bind selects beside them.
        let mut worked = 0;
        let mut work = |state: &mut Self, built: &mut Built, k: u32| {
            let i = usize::from(built.at[k as usize]) - 1;
            let e = built.entries[i];
            worked += 1;
            let input = if single_read && !stands {
                built.records[i].map_or(TableRecord::Missing, TableRecord::Snapshot)
            } else {
                read_record(k)
            };
            if let Some(lasts) = state.read_entry(list, input, built.words[k as usize], entry_kind(e), reads.writes.at(k, entry_kind(e))) {
                built.entries[i] = e & !(OWED | 3 << LASTS_SHIFT) | (lasts as u32) << LASTS_SHIFT;
                built.owed -= 1;
                built.owing[k as usize / 64] &= !(1 << (k % 64));
            }
        };
        for at in 0..built.owing.len().min(reads.bits.len()) {
            let mut both = built.owing[at] & reads.bits[at] & !built.found.get(at).copied().unwrap_or(0);
            while both != 0 {
                work(self, built, at as u32 * 64 + both.trailing_zeros());
                both &= both - 1;
            }
        }
        for &k in reads.picks {
            if !reads.names(k) && built.owes(k) && !built.found.get(k as usize / 64).is_some_and(|w| w & 1 << (k % 64) != 0) {
                work(self, built, k);
            }
        }
        built.found.clear();
        if !stands {
            // (A list just built: not a bind of a standing list.)
        } else if worked == 0 {
            tablefill::add(N::Found, 1);
        } else {
            tablefill::add(N::Worked, 1);
            tablefill::add(N::WorkedEntries, worked);
        }
        Some(())
    }

    /// Revalidate a staged slot before allowing it to take the same path as
    /// the early repeat case in `list_entry`. Entries backed by carried bytes
    /// need their own refresh; entries with work owed use the full walk.
    fn memo_ready_entry(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        staged_here: bool,
        entry: u32,
        record: crate::descriptor::Record,
    ) -> Option<(u32, Lasts)> {
        use crate::descriptor::stage;
        if !staged_here || stage::carried_bytes(&record).is_some() {
            return None;
        }
        let quick = stage::quick(&record)?;
        let n = stage::numbered(quick.index)?;
        if !self.seen.named.test(n) {
            return None;
        }
        let lasts = self.seen.ready(list, n, entry_kind(entry), quick.texture)?;
        let word = if quick.texture { quick.index } else { pack_table_word(quick.index, host) };
        Some((word, lasts))
    }

    /// Resolve constants afresh under the current promotion plan. Only the
    /// finalized table words and their placement are shared across binds.
    #[allow(clippy::too_many_arguments)]
    fn memo_transient_table(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        epoch: TransientEpoch,
        mut input: TransientInput,
        reads: Reads<'_>,
        min_reach: &impl Fn(u32) -> u64,
        tail: u64,
        built: &mut Built,
    ) -> Option<()> {
        self.transient_tables.get_or_insert_with(Default::default).begin(epoch);
        let zero = if input.zero != 0 { Some(self.null_constants(epoch.heap, host)?) } else { None };
        built.promo_cache.clear();
        for i in memo_writes(input.constants | input.zero) {
            let k = input.slot(i) as u32;
            if input.zero & (1 << i) != 0 {
                built.promo_cache.push((k as TableSlot, BuiltPromo::Zero));
                continue;
            }
            let e = input.entries[i];
            // A constant snapshot has no staged record. Resolve its range
            // and retain the promotion source exactly as in the full walk.
            let (resolved, promo) = self.list_entry(
                list, TableRecord::Snapshot(input.records[i]?), host, epoch.heap, false,
                entry_kind(e), reads.has(k), None, min_reach(k), ScratchCbvMemo::V1, reads.writes.at(k, entry_kind(e)),
            )?;
            debug_assert!(!resolved.owed);
            input.entries[i] = walked(e, &resolved);
            input.resolved_words[i] = resolved.word;
            if let PromoUpdate::Set(promo) = promo {
                built.promo_cache.push((k as TableSlot, promo));
            }
        }
        let memo = self.transient_tables.as_deref()?;
        let index = (input.hash ^ tail.rotate_right(13)) as usize % memo.entries.len();
        let n = built.entries.len();
        let words = input.count;
        let entry = &memo.entries[index];
        let hit = entry.len == n
            && entry.hash == input.hash
            && entry.count == words
            && entry.tail == tail
            && entry.zero == zero
            && entry.entries[..n] == input.entries[..n]
            && entry.records[..n] == input.records[..n]
            && memo_writes(input.staged | input.constants).all(|i| entry.words[input.slot(i)] == input.resolved_words[i]);

        built.words.clear();
        if hit {
            built.words.extend_from_slice(&entry.words[..words]);
            (built.chunk, built.offset, built.gpu) = entry.placement;
        } else {
            built.words.resize(words, epoch.title_null);
            if let Some(zero) = zero {
                for i in memo_writes(input.zero) {
                    built.words[input.slot(i)] = zero;
                }
            }
            for i in memo_writes(input.staged | input.constants) {
                built.words[input.slot(i)] = input.resolved_words[i];
            }
            let (chunk, offset, gpu, _) = self.put_tail(list, epoch.heap, host, &built.words, tail, epoch.need_view)?;
            let placement = (chunk, offset, gpu);
            let entry = &mut self.transient_tables.as_deref_mut()?.entries[index];
            entry.hash = input.hash;
            entry.len = n;
            entry.count = words;
            entry.tail = tail;
            entry.zero = zero;
            entry.entries[..n].copy_from_slice(&input.entries[..n]);
            entry.records[..n].copy_from_slice(&input.records[..n]);
            entry.words[..words].copy_from_slice(&built.words);
            entry.placement = placement;
            (built.chunk, built.offset, built.gpu) = placement;
        }

        // Advertise only the tail this placement was allocated for. A
        // later flat bind of an unpadded table must allocate a padded one.
        built.room = tail;
        built.rows = held_rows(words, tail);
        built.at.clear();
        built.at.extend_from_slice(&input.at[..words]);
        built.records.clear();
        built.records.extend_from_slice(&input.records[..n]);
        built.entries.copy_from_slice(&input.entries[..n]);
        built.owed = 0;
        built.owing.clear();
        built.owing.resize(1, 0);
        built.found.clear();
        Some(())
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn stand_by_memo_v2(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        bind: MemoBind,
        read_record: &impl Fn(u32) -> TableRecord,
        reads: Reads<'_>,
        min_reach: &impl Fn(u32) -> u64,
        built: &mut Built,
    ) -> Option<MemoStand> {
        let sorted = SortedInput::sort(bind.count, &built.entries, read_record, bind.constants, |e, r| {
            self.memo_ready_entry(list, host, bind.staged_here, e, r)
        });
        if !sorted.whole {
            crate::w4::count(crate::w4::Count::MemoSorted);
            return Some(MemoStand::Sorted(sorted));
        }
        let life = TransientLife {
            frame: crate::frame::current(),
            part: self.part,
            list: list.id(),
            live: self.live.serial(),
            heap: bind.heap_key,
            host_heap: host.heap.as_raw() as usize,
            title_null: host.title_null(),
            counts: bind.now,
        };
        self.memo_transient_table_v2(list, host, life, bind.need_view, sorted.input, reads, min_reach, bind.tail, built)?;
        (built.part, built.list, built.live, built.heap, built.writes) =
            (life.part, life.list, life.live, life.heap, bind.writes);
        built.title_null = life.title_null;
        (built.counts, built.count, built.layout, built.made) = (bind.now, bind.count, bind.layout, true);
        crate::tablefill::add(crate::tablefill::N::BuiltTransient, 1);
        crate::tablefill::add(crate::tablefill::N::Entries, built.entries.len() as u64);
        Some(MemoStand::Made)
    }

    #[allow(clippy::too_many_arguments)]
    fn memo_transient_table_v2(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        life: TransientLife,
        need_view: bool,
        mut input: TransientInput,
        reads: Reads<'_>,
        min_reach: &impl Fn(u32) -> u64,
        tail: u64,
        built: &mut Built,
    ) -> Option<()> {
        self.transient_tables_v2.get_or_insert_with(Default::default).begin(life);
        let zero = self.memo_constants_v2(list, host, life.heap, &mut input, reads, min_reach, built)?;
        let key = input.hash ^ tail.rotate_right(13);
        let n = built.entries.len();
        let memo = self.transient_tables_v2.as_deref()?;
        let stamp = memo.stamp(need_view);
        if let Some(entry) = memo.find(key, stamp, |entry| entry.holds(&input, n, tail, zero)) {
            entry.lend(&input, built);
            crate::w4::count(crate::w4::Count::MemoReused);
        } else {
            input.write(&mut built.words, life.title_null, zero);
            let (chunk, offset, gpu, _) = self.put_tail(list, life.heap, host, &built.words, tail, need_view)?;
            let placement = (chunk, offset, gpu);
            self.transient_tables_v2.as_deref_mut()?.place(key, stamp).keep(&input, n, tail, zero, &built.words, placement);
            (built.chunk, built.offset, built.gpu) = placement;
            crate::w4::count(crate::w4::Count::MemoPlaced);
        }
        input.finish(n, tail, built);
        Some(())
    }

    #[allow(clippy::too_many_arguments)]
    fn memo_constants_v2(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        heap_key: usize,
        input: &mut TransientInput,
        reads: Reads<'_>,
        min_reach: &impl Fn(u32) -> u64,
        built: &mut Built,
    ) -> Option<Option<u32>> {
        let zero = if input.zero != 0 { Some(self.null_constants(heap_key, host)?) } else { None };
        built.promo_cache.clear();
        for i in memo_writes(input.constants | input.zero) {
            let k = input.slot(i) as u32;
            if input.zero & (1 << i) != 0 {
                built.promo_cache.push((k as TableSlot, BuiltPromo::Zero));
                continue;
            }
            let e = input.entries[i];
            let (resolved, promo) = self.list_entry(
                list, TableRecord::Snapshot(input.records[i]?), host, heap_key, false,
                entry_kind(e), reads.has(k), None, min_reach(k), ScratchCbvMemo::V2, reads.writes.at(k, entry_kind(e)),
            )?;
            debug_assert!(!resolved.owed);
            input.entries[i] = walked(e, &resolved);
            input.resolved_words[i] = resolved.word;
            if let PromoUpdate::Set(promo) = promo {
                built.promo_cache.push((k as TableSlot, promo));
            }
        }
        Some(zero)
    }

    /// Diagnostics builds: the word a build finds
    /// for the record at `handle`, against `word`, which the list carries
    /// for it from the list before as entry `old`. Found as a build finds it
    /// for a stage that does not read the entry (a view not staged yet is
    /// made, nothing is made readable). The first differences are said.
    #[cfg(feature = "diagnostics")]
    #[allow(clippy::too_many_arguments)]
    fn carry_checked(
        &mut self,
        list: &HostList,
        input: TableRecord,
        host: &crate::descriptor::host::HostHeap,
        heap_key: usize,
        staged_here: bool,
        handle: u64,
        old: u32,
        word: u32,
        was_bytes: bool,
    ) {
        use crate::tablefill::{self, N};
        let found = if was_bytes {
            bytes_word(list, host, input)
        } else {
            self.list_entry(list, input, host, heap_key, staged_here, entry_kind(old), false, None, 0, ScratchCbvMemo::None, None)
                .filter(|(e, _)| e.own == Own::of(old))
                .map(|(e, _)| e.word)
        };
        tablefill::add(N::CarryCompared, 1);
        if found == Some(word) {
            return;
        }
        // A slot of a set of views of per-frame memory that ended (a new
        // frame began, or the set was full): a build makes the view again
        // in the thread's new set, and the list's word shows the same view
        // until the list ends (`stage::moved`), as a standing list's does.
        let record = input.staged();
        if !was_bytes && Own::of(old) == Own::None && crate::descriptor::stage::of_ended_set(table_word_slot(word)) {
            tablefill::add(N::CarrySetEnded, 1);
            return;
        }
        tablefill::add(N::CarryDifferent, 1);
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(
                handle = format_args!("{handle:#x}"),
                word = format_args!("{word:#x}"),
                found = ?found.map(|w| format!("{w:#x}")),
                was_bytes,
                own = Own::of(old) as u32,
                record = ?record.map(|r| format!("i {:#x} generation {:#x} carried {:x?}", r.i, r.generation, r.carried)),
                quick = ?record.as_ref().and_then(crate::descriptor::stage::quick).map(|q| format!("{:#x} carried {}", q.index, q.carried)),
                "table lists: a list carries for a record another word than a build finds (the first 8 are said)"
            );
        }
    }

    /// The memory of a list's entry made readable for a stage that reads
    /// it, at a bind after the one that took its slot: `word` is the list's
    /// word for the record at `handle`, an entry its layout names as `kind`,
    /// and stands ([`Built`]). Whether nothing is owed at its next read, and
    /// for how long: the list's bits say its staged slot is ready
    /// ([`Seen`]), or `readable` gave a steady answer. The view is the one
    /// the record names, found with nothing taken or made: a staged view at
    /// the slot the record gives with one load (`stage::quick`), else the
    /// record's own view. The descriptor input was checked against the heap's extent.
    fn read_entry(
        &mut self,
        list: &HostList,
        input: TableRecord,
        word: u32,
        kind: ResourceType,
        writes: Option<bool>,
    ) -> Option<Lasts> {
        use crate::descriptor::stage;
        if matches!(input, TableRecord::Missing) {
            return Some(Lasts::List);
        }
        let word_slot = (word & larp_shader::emit::BYTES_IN_HEAP == 0).then(|| table_word_slot(word));
        if let Some(word_slot) = word_slot
            && let Some(r) = input.staged()
            && let Some(q) = stage::quick(&r)
            && q.index == word_slot
            && let Some(n) = stage::numbered(word_slot)
        {
            if self.seen.named.test(n)
                && let Some(lasts) = self.seen.ready(list, n, kind, q.texture)
            {
                #[cfg(feature = "diagnostics")]
                self.repeat_checked(list, &r, !q.texture);
                count_view(Sight::Repeat);
                return Some(lasts);
            }
            if let Some(taken) = stage::find(&r, &self.live)
                && taken.index() == word_slot
            {
                return match readable(list, kind, taken.view(), Some(&taken), writes) {
                    Some(steady) if self.seen.named.test(n) => {
                        self.seen.made_ready(list, n, steady);
                        Some(steady.lasts())
                    }
                    _ => None,
                };
            }
        }
        match input.view() {
            Some(View::Constant(..)) | None => Some(Lasts::List),
            Some(view) => readable(list, kind, &view, None, writes).map(Steady::lasts),
        }
    }

    /// The list at `at` (a root slot's of graphics or of compute, or a
    /// persistent table's), made empty where there is none yet.
    fn built_mut(&mut self, compute: bool, at: At) -> &mut Box<Built> {
        match at {
            At::Slot(slot) => {
                let at = &mut self.table_slots[usize::from(compute)][usize::from(slot)];
                at.used = true;
                &mut at.built
            }
            At::Persistent(i) => {
                let pool = &mut self.built_pool;
                self.persistent.entry(i).or_insert_with(|| pool.pop().unwrap_or_default())
            }
        }
    }

    /// The list at `at`, which [`State::built_mut`] has made.
    fn built_ref(&self, compute: bool, at: At) -> &Built {
        match at {
            At::Slot(slot) => &self.table_slots[usize::from(compute)][usize::from(slot)].built,
            At::Persistent(i) => &self.persistent[&i],
        }
    }

    /// Room for `n` words of lists in `list`'s scratch memory: the chunk
    /// they lie in (its buffer, as a number), their byte offset there and
    /// their CPU address. The chunk's raw view, what a stage reads its
    /// lists through (`t<SLOT_TABLES>`), is made at a single slot of the
    /// list's own when a list first lies in the chunk. None without scratch
    /// memory or a free slot.
    fn place_tail(
        &mut self,
        list: &HostList,
        heap_key: usize,
        host: &crate::descriptor::host::HostHeap,
        n: usize,
        tail: u64,
        need_view: bool,
    ) -> Option<(usize, u64, u64, u64, *mut u32)> {
        let Some((buffer, offset, gpu, room, to)) = list.scratch_view_with_tail(n as u64 * 4, tail) else {
            once!("draw: dropped, no scratch memory for a stage's table lists");
            return None;
        };
        let chunk = buffer.as_raw() as usize;
        if need_view && !self.list_views.contains_key(&(heap_key, chunk)) {
            let view = self.single(heap_key, host)?;
            // SAFETY: a live buffer.
            let width = unsafe { buffer.GetDesc() }.Width;
            host.raw_at(view, &buffer, 0, width);
            self.list_views.insert((heap_key, chunk), view);
        }
        Some((chunk, offset, gpu, room, to.cast()))
    }

    fn put_tail(
        &mut self,
        list: &HostList,
        heap_key: usize,
        host: &crate::descriptor::host::HostHeap,
        words: &[u32],
        tail: u64,
        need_view: bool,
    ) -> Option<(usize, u64, u64, u64)> {
        let rows = held_rows(words.len(), tail);
        let (chunk, offset, gpu, room, to) = self.place_tail(list, heap_key, host, rows, tail, need_view)?;
        // SAFETY: room for `rows` words of the list's scratch memory.
        unsafe {
            std::ptr::copy_nonoverlapping(words.as_ptr(), to, words.len());
            for k in words.len()..rows {
                *to.add(k) = host.title_null();
            }
        }
        Some((chunk, offset, gpu, room))
    }

    fn hold_flat_rows(
        &mut self,
        list: &HostList,
        heap_key: usize,
        host: &crate::descriptor::host::HostHeap,
        tail: u64,
        need_view: bool,
        built: &mut Built,
    ) -> Option<()> {
        if tail == 0 || !flat_rows_short(built, tail) {
            return Some(());
        }
        let Some((chunk, offset, gpu, room)) = self.put_tail(list, heap_key, host, &built.words, tail, need_view) else {
            built.made = false;
            return None;
        };
        (built.chunk, built.offset, built.gpu, built.room) = (chunk, offset, gpu, room);
        built.rows = held_rows(built.words.len(), tail);
        crate::host::FLAT_TABLE_STATS[0].fetch_add(1, Ordering::Relaxed);
        Some(())
    }

    /// The word a table's list holds for the record at `handle`, an entry
    /// its layout names as `kind`: the host view slot of its staged view; a
    /// single slot of the list's own for a view not staged here; the null
    /// slot for no view. For a constant view, where its constants lie: their
    /// offset in the heap view, or a single slot of the list's own made a
    /// raw view of them ([`table_constants`]). `read`: the binding stage
    /// reads the entry, and the view's memory is made readable for `kind`.
    /// The entry says whether that work is owed at its next read by a
    /// stage: unless the list's bits say its staged slot is ready
    /// ([`Seen`]), or `readable` gave a steady answer for a view at a slot
    /// of the list's own; and how long the work done stands ([`Lasts`]). A
    /// constant view's place owes nothing while the list stands: its bytes
    /// were asked for when it was made. None if a single slot is needed and
    /// none is free. The input is missing past the heap's end.
    ///
    /// `kept`: at a walk again of a list, the entry's word as built when it
    /// is the list's own ([`Own`]): taken again where the record still asks
    /// for that kind of word, with its view's memory made readable again and
    /// nothing made.
    ///
    /// A staged slot the list named already whose view the list made
    /// readable with nothing left to do ([`Seen`]) is named with no more
    /// work: its record's slot is found with one load
    /// (`crate::descriptor::stage::quick`). Otherwise the view is taken
    /// (found, or made now; nothing is held for it, [`State::live`]) and
    /// made readable.
    #[allow(clippy::too_many_arguments)]
    fn list_entry(
        &mut self,
        list: &HostList,
        input: TableRecord,
        host: &crate::descriptor::host::HostHeap,
        heap_key: usize,
        staged_here: bool,
        kind: ResourceType,
        read: bool,
        kept: Option<(Own, u32)>,
        min_reach: u64,
        memo_scratch_cbv: ScratchCbvMemo,
        writes: Option<bool>,
    ) -> Option<(Entry, PromoUpdate)> {
        use crate::descriptor::stage::{self, Found, Got};
        #[cfg(feature = "diagnostics")]
        use crate::descriptor::host::drawstat;
        let count = |_what: usize| {
            #[cfg(feature = "diagnostics")]
            drawstat::add(_what, 1);
        };
        #[cfg(feature = "diagnostics")]
        let (staged_kind, constant_kind, single_kind, null_kind, elsewhere_kind) =
            (drawstat::LIST_STAGED, drawstat::LIST_CONSTANT, drawstat::LIST_SINGLE, drawstat::LIST_NULL, drawstat::LIST_ELSEWHERE);
        #[cfg(feature = "diagnostics")]
        let constant_made_kind = drawstat::CONSTANTS_MADE;
        #[cfg(not(feature = "diagnostics"))]
        let (staged_kind, constant_kind, single_kind, null_kind, elsewhere_kind, constant_made_kind) = (0, 0, 0, 0, 0, 0);
        // The word kept for the entry, if it was of this kind.
        let kept_as = |own: Own| kept.and_then(|(was, word)| (was == own).then_some(word));
        // Diagnostics: an entry the layout names as constants whose record
        // is another view's (the stage reads that view's slot as a raw view
        // of constants).
        let as_constants = || {
            #[cfg(feature = "diagnostics")]
            drawstat::add(drawstat::CONSTANTS_OTHER_RECORD, u64::from(kind == ResourceType::Cbv));
        };
        if matches!(input, TableRecord::Missing) {
            count(null_kind);
            return Some((Entry { word: host.title_null(), owed: false, lasts: Lasts::List, own: Own::None }, PromoUpdate::Clear));
        }
        let record = input.staged();
        // `LARP_PLAIN_VIEWS=1`: a view a list needs nothing of but its slot (`stage::quick_plain`):
        // none of the list's bits read or set, nothing owed at a later read.
        if staged_here
            && stage::plain_on()
            && !self.asked_plain
            && let Some(r) = &record
            && let Some((index, texture)) =
                stage::quick_plain(r, kind == ResourceType::Uav).map(|(index, texture)| (index & !stage::FAST_FRAMED, texture))
        {
            return Some((
                Entry { word: if texture { index } else { pack_table_word(index, host) }, owed: false, lasts: Lasts::List, own: Own::None },
                PromoUpdate::Clear,
            ));
        }
        // Named by the list already, with nothing left to make readable (or
        // nothing to make readable now: the stage does not read it).
        if staged_here
            && let Some(r) = &record
            && let Some(q) = stage::quick(r)
            && let Some(n) = stage::numbered(q.index)
            && self.seen.named.test(n)
        {
            let ready = self.seen.ready(list, n, kind, q.texture);
            if ready.is_some() || !read {
                #[cfg(feature = "diagnostics")]
                self.repeat_checked(list, r, read && !q.texture);
                count_view(if q.carried { Sight::Carried } else { Sight::Table });
                count_view(Sight::Repeat);
                count(staged_kind);
                as_constants();
                let lasts = ready.unwrap_or(Lasts::Counts);
                return Some((Entry { word: if q.texture { q.index } else { pack_table_word(q.index, host) }, owed: ready.is_none(), lasts, own: Own::None }, PromoUpdate::Clear));
            }
        }
        // What follows a view's slot: its memory made readable if the stage
        // reads the entry.
        let after = |view: &View, staged: Option<&stage::Taken>| {
            if read { readable(list, kind, view, staged, writes) } else { None }
        };
        // A buffer view the stage reads left null: counted by why for the
        // stage's program (`crate::nullviews`).
        #[cfg(feature = "diagnostics")]
        crate::nullviews::clear();
        let null_read = |_view: &View| {
            #[cfg(feature = "diagnostics")]
            if read {
                crate::nullviews::note(crate::nullviews::buffer_why(crate::nullviews::last()), 0, 0, _view);
            }
        };
        let view = match record {
            Some(r) if staged_here => match stage::take(&r, &self.live) {
                Got::Staged(taken) => {
                    // What its making noted (a structured view read raw).
                    #[cfg(feature = "diagnostics")]
                    let why = taken.why();
                    #[cfg(not(feature = "diagnostics"))]
                    let why = 0;
                    #[cfg(feature = "diagnostics")]
                    if read {
                        crate::nullviews::note(crate::nullviews::buffer_why(why), 0, 0, taken.view());
                    }
                    let index = taken.index();
                    let n = stage::numbered(index);
                    count_view(match (taken.made, taken.found) {
                        (true, _) => Sight::Made,
                        (false, Found::Table) => Sight::Table,
                        (false, Found::Carried) => Sight::Carried,
                        (false, Found::Fallback) => Sight::Fallback,
                    });
                    match n {
                        Some(n) if self.seen.named.test(n) => count_view(Sight::Repeat),
                        _ => {
                            count_view(Sight::First);
                            if let Some(n) = n {
                                self.seen.named.set(n);
                            }
                        }
                    }
                    let texture = crate::descriptor::host::is_texture_view(taken.view());
                    // (A view whose making noted something is made
                    // readable at every use: the note is counted so.)
                    if !n.is_some_and(|n| self.seen.ready(list, n, kind, texture).is_some())
                        && let Some(steady) = after(taken.view(), Some(&taken))
                        && let Some(n) = n
                        && why == 0
                    {
                        self.seen.made_ready(list, n, steady);
                    }
                    // Owed at its next read unless the list's bits say the
                    // slot is ready for the kind.
                    let ready = n.and_then(|n| self.seen.ready(list, n, kind, texture));
                    count(staged_kind);
                    as_constants();
                    let lasts = ready.unwrap_or(Lasts::Counts);
                    return Some((Entry { word: if texture { index } else { pack_table_word(index, host) }, owed: ready.is_none(), lasts, own: Own::None }, PromoUpdate::Clear));
                }
                Got::Direct(view) | Got::Other(view) => Some(view),
                Got::Refused(view) => {
                    null_read(&view);
                    let index = match kept_as(Own::Refused) {
                        Some(index) => index,
                        None => {
                            let index = self.single(heap_key, host)?;
                            host.make_null_for(index, &view);
                            index
                        }
                    };
                    let steady = after(&view, None);
                    count(single_kind);
                    as_constants();
                    return Some((Entry { word: index, owed: steady.is_none(), lasts: lasts_of(steady), own: Own::Refused }, PromoUpdate::Clear));
                }
                Got::Gone => None,
            },
            _ => {
                let view = input.view();
                if record.is_some() && view.as_ref().is_some_and(|v| !matches!(v, View::Constant(..))) {
                    count(elsewhere_kind);
                }
                view
            }
        };
        let constants = |word: u32, upd: PromoUpdate| {
            Some((Entry { word, owed: false, lasts: Lasts::List, own: Own::Place }, upd))
        };
        if matches!(view, Some(View::Constant(..)))
            && let Some(word) = kept_as(Own::Place)
        {
            count(constant_kind);
            return constants(word, PromoUpdate::Keep);
        }
        match view {
            Some(View::Constant(address, size)) if address == 0 || size == 0 => {
                let index = self.null_constants(heap_key, host)?;
                count(constant_kind);
                #[cfg(feature = "diagnostics")]
                drawstat::add(drawstat::CONSTANTS_NULL, 1);
                constants(index, PromoUpdate::Set(BuiltPromo::Zero))
            }
            Some(View::Constant(address, size)) => match table_constants(list, host, &mut self.memo, address, size, min_reach) {
                Some(Constants::InHeap(units)) => {
                    count(constant_kind);
                    #[cfg(feature = "diagnostics")]
                    {
                        list.heap_constants(address, size, self.pipeline);
                        drawstat::add(drawstat::CONSTANTS_OTHER_KIND, u64::from(kind != ResourceType::Cbv));
                    }
                    constants(larp_shader::emit::CONSTANTS_IN_HEAP | units, PromoUpdate::Clear)
                }
                Some(Constants::At(buffer, offset, avail_bytes, source)) => {
                    // (A piece's constants read in place, `LARP_PIECE_VIEWS`: a raw view of exactly their bytes.)
                    let bytes = if matches!(&source, ConstantSource::Piece) {
                        u64::from(size)
                    } else {
                        u64::from(size).next_multiple_of(256)
                    };
                    let in_scratch = matches!(&source, ConstantSource::Scratch | ConstantSource::CardScratch);
                    let index = if memo_scratch_cbv != ScratchCbvMemo::None && in_scratch {
                        self.memo_scratch_cbv(host, heap_key, &buffer, offset, bytes, memo_scratch_cbv)?
                    } else {
                        let index = self.single(heap_key, host)?;
                        host.raw_at(index, &buffer, offset, bytes);
                        index
                    };
                    count(constant_kind);
                    count(constant_made_kind);
                    let width = buffer_width(&buffer);
                    let shadow = match source {
                        ConstantSource::Shadow(sh) => sh,
                        ConstantSource::Scratch | ConstantSource::CardScratch | ConstantSource::Piece => None,
                    };
                    constants(
                        index,
                        PromoUpdate::Set(BuiltPromo::At {
                            buffer,
                            offset,
                            raw_bytes: avail_bytes,
                            width,
                            in_scratch,
                            shadow,
                            staged: None,
                            direct_va: 0,
                            kept_list_id: 0,
                        }),
                    )
                }
                None => {
                    count(null_kind);
                    Some((Entry { word: host.title_null(), owed: false, lasts: Lasts::List, own: Own::None }, PromoUpdate::Clear))
                }
            },
            Some(view) => {
                let index = match kept_as(Own::View) {
                    Some(index) => index,
                    None => {
                        let index = self.single(heap_key, host)?;
                        if let Some(resource) = host.make_held(index, &view) {
                            self.held.push(HeldResource(resource));
                        }
                        index
                    }
                };
                null_read(&view);
                let steady = after(&view, None);
                count(single_kind);
                as_constants();
                Some((Entry { word: if crate::descriptor::host::is_texture_view(&view) { index } else { pack_table_word(index, host) }, owed: steady.is_none(), lasts: lasts_of(steady), own: Own::View }, PromoUpdate::Clear))
            }
            None => {
                once!("table entry: one its layout names holds no view, it is given the null slot");
                count(null_kind);
                Some((Entry { word: host.title_null(), owed: false, lasts: Lasts::List, own: Own::None }, PromoUpdate::Clear))
            }
        }
    }

    /// A list's entry for the view whose record is at `handle`, made in a
    /// single slot of the stage's own list, for a stage whose program takes
    /// as a slot alone an entry named by its bytes' place ([`bytes_word`],
    /// `slot_views`); the view's
    /// memory made readable as `kind`, the layout's class of the entry. The
    /// null slot where the record names no view; None if no single slot is
    /// free.
    fn view_entry(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        heap_key: usize,
        handle: u64,
        kind: ResourceType,
        writes: Option<bool>,
    ) -> Option<u32> {
        let cache_on = draw_byte_views_cache_on();
        let cache_key = if cache_on {
            let words = crate::descriptor::record_words(handle);
            let kind_tag = match kind {
                ResourceType::Srv => 0u8,
                ResourceType::Uav => 1,
                ResourceType::Cbv => 2,
                _ => 3,
            };
            let key = (heap_key, words, kind_tag);
            if let Some(&cached) = self.byte_views.get(&key) {
                // A view the shader stores to is declared written at every use, cached slot or not
                // (`LARP_STORE_PROVENANCE=1` alone says `Some(true)`).
                if writes == Some(true) && let Some(view) = crate::descriptor::view(handle) {
                    readable(list, kind, &view, None, writes);
                }
                return Some(pack_table_word(cached, host));
            }
            Some(key)
        } else {
            None
        };
        let Some(view) = crate::descriptor::view(handle) else {
            return Some(host.title_null());
        };
        let index = self.single(heap_key, host)?;
        if let Some(resource) = host.make_held(index, &view) {
            self.held.push(HeldResource(resource));
        }
        readable(list, kind, &view, None, writes);
        crate::tablefill::add(crate::tablefill::N::ByteViews, 1);
        if let Some(key) = cache_key {
            self.byte_views.insert(key, index);
        }
        Some(pack_table_word(index, host))
    }

    /// A list's entry for `view`, at a place the shader moves halves
    /// through, shown as `twin`, its unsigned twin (`crate::halves`): a
    /// single slot of the stage's own list; the view's memory made readable
    /// as `kind`, the layout's class of the entry. None if no single slot is
    /// free.
    fn twin_entry(
        &mut self,
        list: &HostList,
        host: &crate::descriptor::host::HostHeap,
        heap_key: usize,
        view: &View,
        twin: &View,
        kind: ResourceType,
        writes: Option<bool>,
    ) -> Option<u32> {
        let index = self.single(heap_key, host)?;
        if let Some(resource) = host.make_held(index, twin) {
            self.held.push(HeldResource(resource));
        }
        readable(list, kind, view, None, writes);
        crate::halves::add(crate::halves::N::Twins, 1);
        Some(pack_table_word(index, host))
    }

    /// Diagnostics builds, at an entry of
    /// record `r` named with no more work as a staged slot: (`refreshed`: a
    /// buffer view made readable) the list has its refresh, or holds its
    /// copy whose card buffer is the layer's; of a buffer object's copy, if
    /// no write lock on an object opened since the bind's count ([`Seen`])
    /// and one on this object is open, the list noted its use under the open
    /// lock (the lock was open at the ask the slot's bit stands on).
    #[cfg(feature = "diagnostics")]
    fn repeat_checked(&self, list: &HostList, r: &crate::descriptor::Record, refreshed: bool) {
        use crate::descriptor::host::drawstat;
        drawstat::add(drawstat::REPEAT_COMPARED, 1);
        let Some(taken) = crate::descriptor::stage::find(r, &self.live) else {
            return;
        };
        let Some(((shadow, address, len), _, _)) = taken.answer().filter(|_| refreshed) else {
            return;
        };
        if !shadow.refresh_asked(list, address, len) {
            repeat_differs("a staged buffer view's refresh or its copy's hold", address, list.refresh_key().1);
        }
        if let Some(object) = shadow.object()
            && object.in_class()
            && self.seen.opened == crate::bufobj::opened()
            && object.lock_open()
            && !list.noted_open_use(object)
        {
            repeat_differs("a buffer object's use under an open write lock", address, self.seen.opened);
        }
    }

    /// These buffers and slots belong to the active list. Reuse the raw
    /// descriptor only after the current CBV has resolved to the same range.
    fn memo_scratch_cbv(
        &mut self,
        host: &crate::descriptor::host::HostHeap,
        heap_key: usize,
        buffer: &ID3D12Resource,
        offset: u64,
        bytes: u64,
        arm: ScratchCbvMemo,
    ) -> Option<u32> {
        if arm == ScratchCbvMemo::V2 {
            return self.memo_scratch_cbv_v2(host, heap_key, buffer, offset, bytes);
        }
        use std::hash::Hasher;
        let key = (buffer.as_raw() as usize, offset, bytes);
        let mut hash = crate::descriptor::stage::KeyHasher::default();
        hash.write_usize(key.0);
        hash.write_u64(offset);
        hash.write_u64(bytes);
        let memo = self.transient_tables.get_or_insert_with(Default::default);
        let bucket = hash.finish() as usize % memo.scratch_cbvs.len();
        if let Some((cached, index)) = memo.scratch_cbvs[bucket]
            && cached == key
        {
            return Some(index);
        }
        let index = self.single(heap_key, host)?;
        host.raw_at(index, buffer, offset, bytes);
        self.transient_tables.get_or_insert_with(Default::default).scratch_cbvs[bucket] = Some((key, index));
        Some(index)
    }

    #[inline(never)]
    fn memo_scratch_cbv_v2(
        &mut self,
        host: &crate::descriptor::host::HostHeap,
        heap_key: usize,
        buffer: &ID3D12Resource,
        offset: u64,
        bytes: u64,
    ) -> Option<u32> {
        use std::hash::Hasher;
        let key = (buffer.as_raw() as usize, offset, bytes);
        let mut hash = crate::descriptor::stage::KeyHasher::default();
        hash.write_usize(key.0);
        hash.write_u64(offset);
        hash.write_u64(bytes);
        let memo = self.transient_tables_v2.as_deref()?;
        let bucket = hash.finish() as usize % memo.scratch_cbvs.len();
        let generation = memo.generation;
        let (made_in, cached, index) = memo.scratch_cbvs[bucket];
        if made_in == generation && cached == key {
            return Some(index);
        }
        let index = self.single(heap_key, host)?;
        host.raw_at(index, buffer, offset, bytes);
        self.transient_tables_v2.as_deref_mut()?.scratch_cbvs[bucket] = (generation, key, index);
        Some(index)
    }

    /// The slot of the list's own, in the view heap `heap_key`, that reads
    /// zeros as a raw view: what a table's null constant view is read
    /// through. Made at the list's first such entry, held with its other
    /// dynamic slots; kept in `list_views` under no chunk.
    fn null_constants(&mut self, heap_key: usize, host: &crate::descriptor::host::HostHeap) -> Option<u32> {
        if let Some(&index) = self.list_views.get(&(heap_key, 0)) {
            return Some(index);
        }
        let index = self.single(heap_key, host)?;
        host.null_raw_at(index);
        self.list_views.insert((heap_key, 0), index);
        Some(index)
    }

    /// A single dynamic slot of the view heap `heap_key`
    /// for this list, taken [`SINGLES_AT_ONCE`] at a time and held with the
    /// list's other dynamic slots until its submission has run.
    fn single(&mut self, heap_key: usize, host: &crate::descriptor::host::HostHeap) -> Option<u32> {
        take_single(&mut self.singles, &mut self.dynamic, heap_key, host)
    }

    /// The first draws, at debug level: what they bind and read
    /// (diagnostics builds).
    #[cfg(feature = "diagnostics")]
    fn trace(&self, kind: &str, count: u32, first: u32) {
        static TRACED: AtomicU64 = AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let listed = crate::capture::listed(crate::queue::presented() + 1);
        let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
        let targets: Vec<String> = self
            .targets
            .iter()
            .filter_map(|&t| crate::resource::host_made(t as This))
            .map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
            })
            .collect();
        let v = self.vertex[0];
        let line = format!(
            "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
            self.topology,
            self.pipeline,
            v.address,
            v.size,
            v.stride,
            self.reads(false)
        );
        if logged {
            tracing::debug!("draw {line}");
        }
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if frame.len() < 256 {
            frame.push(line);
        }
    }

    /// What a draw's shaders read, one line per used resource (diagnostics
    /// builds).
    #[cfg(feature = "diagnostics")]
    fn reads(&self, compute: bool) -> Vec<String> {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return vec!["no host pipeline".into()];
        };
        let mut out = Vec::new();
        for stage in &p.stages {
            let t = stage.translated();
            for u in &t.used {
                let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        describe(crate::descriptor::view(handle).as_ref())
                    }
                    (root, _) => format!("{root:?}"),
                };
                out.push(format!(
                    "{} {:?} s{}+{}: {what}",
                    stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
                ));
            }
        }
        out
    }

    /// With frame generation (`crate::hudless`), before a draw into one
    /// colour target without depth: if the target is one the title
    /// presents, the draw is told there, where the colour without the
    /// interface is copied in front of the title's interface composite.
    /// `triangle`: one triangle, one instance (the composite's shape).
    /// Only copies and barriers are recorded; the target is moved back to
    /// a render target by the draw's own preparation.
    fn before_shown_target(&self, list: &HostList, triangle: bool) {
        if self.depth != 0 {
            return;
        }
        let &[target] = self.targets.as_slice() else {
            return;
        };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return;
        };
        if p.compute || p.mesh {
            return;
        }
        crate::hudless::before_target_draw(list, target as This, p, triangle);
    }

    pub(crate) fn draw(
        &mut self,
        list: &HostList,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        if vertices == 0 || instances == 0 {
            return;
        }
        if self.masked_out() {
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.trace("draw", vertices, first);
        if crate::hudless::wanted() {
            self.before_shown_target(list, vertices == 3 && instances == 1);
        }
        let ready = self.prepare(list, false);
        // A pipeline with the rectangle geometry stage draws the title's
        // vertices as they are; any other gets its rectangles expanded.
        let rects = self.topology == RECTANGLES && !self.completes_rects();
        let ran = ready && (!rects || self.rectangles(list, vertices, first));
        if rects {
            // (the expansion set vertex buffers of its own on the host list)
            self.input_vertex = None;
        }
        if ran {
            // Rectangles were expanded into their own vertex buffers.
            let (count, from) = if rects {
                (vertices / 3 * 6, 0)
            } else {
                (vertices, first)
            };
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
            #[cfg(not(feature = "diagnostics"))]
            list.note_program(|| self.program_text("draw"));
            #[cfg(feature = "diagnostics")]
            self.draw_bytes(list, None);
            #[cfg(feature = "diagnostics")]
            let cells = self.cells_before(list);
            #[cfg(feature = "diagnostics")]
            let recorded =
                self.record_before(list, false, || format!("draw {count}x{instances} from {from} instance {first_instance}"));
            let hud = self.hud_viewport();
            let frontend = hud.or_else(|| if count == 3 && instances == 1 { self.native_frontend_viewport() } else { None });
            if let Some(viewport) = hud { self.set_hud_scissors(list, viewport); }
            if let Some(viewport) = frontend {
                viewports(list, &[viewport]);
            }
            let half = hud.is_none() && frontend.is_none() && self.half_ui(list);
            list.mark_work();
            let pipeline = if crate::uber_guard::enabled() {
                crate::pipeline::host_pipeline(self.pipeline as This)
            } else {
                None
            };
            // SAFETY: an open list with everything set.
            self.run_uber(list, pipeline, false, || unsafe {
                list.list.DrawInstanced(count, instances, from, first_instance)
            });
            if hud.is_some() { scissors(list, &self.scissors); }
            if frontend.is_some() {
                viewports(list, &self.viewports);
            }
            if half {
                scissors(list, &self.scissors);
                viewports(list, &self.viewports);
            }
            #[cfg(feature = "diagnostics")]
            crate::passrec::after(list, recorded);
            #[cfg(feature = "diagnostics")]
            self.cells_after(list, cells);
            #[cfg(feature = "diagnostics")]
            self.note_views(list, false, None);
            self.local_drawn += 1;
        }
        self.queried(list, ran);
        if !ran {
            note_dropped();
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// A title draw on `list`, recorded on the host if `ran`: the title's
    /// occlusion queries open there note it (`crate::query::drawn`), with
    /// the host pipeline's depth, stencil and blend state and the targets
    /// it drew into (diagnostics).
    pub(crate) fn queried(&self, list: &HostList, ran: bool) {
        if !list.queries().open() {
            return;
        }
        crate::query::drawn(list, ran, || match crate::pipeline::host_pipeline(self.pipeline as This) {
            Some(p) if ran => format!(
                "{}; {} colour targets, depth target {}",
                if p.state.is_empty() { "no state" } else { &p.state },
                self.targets.len(),
                self.depth != 0
            ),
            _ => "not drawn".to_owned(),
        });
    }

    /// Whether the bound pipeline completes rectangles itself, in the
    /// geometry stage rectangle pipelines get (`HostPipeline::rects`).
    fn completes_rects(&self) -> bool {
        crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.rects)
    }

    /// Draw the legacy frontend projection on its authored canvas.
    fn set_hud_scissors(&self, list: &HostList, viewport: D3D12_VIEWPORT) {
        let rects: Vec<RECT> = self.scissors.iter().map(|r| RECT {
            left: (viewport.TopLeftX + r.left as f32 * viewport.Width / 3840.0).floor() as i32,
            right: (viewport.TopLeftX + r.right as f32 * viewport.Width / 3840.0).ceil() as i32,
            top: (viewport.TopLeftY + r.top as f32 * viewport.Height / 2160.0).floor() as i32,
            bottom: (viewport.TopLeftY + r.bottom as f32 * viewport.Height / 2160.0).ceil() as i32,
        }).collect();
        scissors(list, &rects);
    }

    fn half_ui(&self, list: &HostList) -> bool {
        if !self.half_target {
            return false;
        }
        let rects: Vec<RECT> = self.scissors.iter().map(crate::ui_half::scissor).collect();
        scissors(list, &rects);
        let halved: Vec<D3D12_VIEWPORT> = self.viewports.iter().map(crate::ui_half::viewport).collect();
        viewports(list, &halved);
        true
    }

    fn hud_viewport(&mut self) -> Option<D3D12_VIEWPORT> {
        if !crate::hud_layout::active() {
            return None;
        }
        let &[target] = self.targets.as_slice() else { return None };
        let resource = crate::resource::host_copy_made(target as This)?;
        // SAFETY: the shared host copy remains live for this query.
        let desc = unsafe { resource.texture.GetDesc() };
        let [viewport] = self.viewports.as_slice() else { return None };
        if (desc.Width, desc.Height, desc.Format.0) != (3840, 2160, 28)
            || (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height) != (0.0, 0.0, 3840.0, 2160.0)
        {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        // A stencil quad begins the radar background group. Identify its
        // geometry as well as its shader, since menus use the same shader.
        if pipeline.stages.iter().any(|s| s.shader.hash == "2372f66e8b65736f") {
            self.hud_radar_group = (|| {
                let Root::Table(table) = self.roots_ref(false).first()? else { return None };
                let View::Constant(address, 768) = crate::descriptor::view(*table)? else { return None };
                let mut bytes = [0u8; 16];
                if !crate::host::read_into(address as *const u8, &mut bytes) { return None; }
                let x = f32::from_le_bytes(bytes[..4].try_into().ok()?);
                let translation = f32::from_le_bytes(bytes[12..].try_into().ok()?);
                Some((x - 0.3229167).abs() < 0.0001 && (translation + 0.97083336).abs() < 0.0001)
            })().is_some_and(|matched| matched) as u8;
        }
        let minimap = (|| {
            if !pipeline.stages.iter().any(|s| s.shader.hash == "67e814f3c3be6dac")
                || !pipeline.stages.iter().any(|s| s.shader.hash == "46447d58f4954cd1")
            {
                return None;
            }
            let Root::Table(table) = self.roots_ref(false).first()? else { return None };
            let View::Shader(source, _) = crate::descriptor::view(*table)? else { return None };
            let source = crate::resource::host_copy_made(source as This)?;
            // SAFETY: the shared host copy remains live for this query.
            let source = unsafe { source.texture.GetDesc() };
            // The isolated radar surface observed in the retail Series X capture.
            Some((source.Width, source.Height, source.Format.0) == (994, 624, 87))
        })().unwrap_or(false);
        let radar_group = self.hud_radar_group != 0;
        if minimap {
            // The adjacent clock and mouse glyph are submitted after the
            // radar texture, until the next stencil group starts.
            self.hud_radar_group = 2;
        }
        crate::hud_layout::viewport(*viewport, minimap || radar_group)
    }

    fn native_frontend_viewport(&self) -> Option<D3D12_VIEWPORT> {
        let &(width, height) = larp_core::NATIVE_OUTPUT.get()?;
        if self.depth != 0 {
            return None;
        }
        let [viewport] = self.viewports.as_slice() else {
            return None;
        };
        if (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height) != (0.0, 0.0, width as f32, height as f32) {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        if !pipeline.stages.iter().any(|stage| stage.shader.hash == "0602c2384acbb3b2")
            || !pipeline.stages.iter().any(|stage| stage.shader.hash == "a78d088fa55aa495")
        {
            return None;
        }
        let Root::Table(table) = self.roots_ref(false).first()? else {
            return None;
        };
        let View::Constant(address, 480) = crate::descriptor::view(table.checked_add(64)?)? else {
            return None;
        };
        let mut matrix = [0u8; 64];
        if !crate::host::read_into(address.checked_add(64)? as *const u8, &mut matrix) {
            return None;
        }
        #[rustfmt::skip]
        let legacy_projection: [f32; 16] = [
            2.0 / 3840.0, 0.0, 0.0, 0.0,
            0.0, -2.0 / 2160.0, 0.0, 0.0,
            0.0, 0.0, -1.0, 0.0,
            -1.0, 1.0, 0.0, 1.0,
        ];
        if !matrix.as_chunks::<4>().0.iter().zip(legacy_projection).all(|(word, expected)| f32::from_le_bytes(*word) == expected)
        {
            return None;
        }
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| tracing::info!("the frontend's legacy 4K projection drawn on the 1440p target"));
        Some(D3D12_VIEWPORT { Width: 3840.0, Height: 2160.0, ..*viewport })
    }

    /// Binds vertex buffers holding the rectangles of vertices `first..first
    /// + count` as triangles, made when the list is submitted.
    fn rectangles(&mut self, list: &HostList, count: u32, first: u32) -> bool {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        let rects = u64::from(count / 3);
        for slot in 0..32 {
            let elements: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| e.slot == slot && !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.vertex[slot as usize];
            let stride = u64::from(v.stride);
            let from = v.address + u64::from(first) * stride;
            // A product that overflows u64 is refused, not wrapped: a
            // wrapped size would hand the GPU a tiny buffer for a huge
            // draw.
            let (Some(vertex_len), Some(scratch_len)) = (
                rects_scratch_len(rects, 3, stride),
                rects_scratch_len(rects, 6, stride),
            ) else {
                once!(slot, "rectangles: scratch size overflows, not drawn");
                return false;
            };
            // The view's `SizeInBytes` is u32: a scratch that does not fit
            // in u32 would truncate there, so the view would not describe
            // the bytes the CPU filled. Refused before any allocation.
            if scratch_len > u64::from(u32::MAX) {
                once!(slot, "rectangles: scratch size exceeds u32, not drawn");
                return false;
            }
            let vertices_fit = (u64::from(first) + u64::from(count))
                .checked_mul(stride)
                .is_some_and(|end| end <= u64::from(v.size));
            if v.address == 0
                || stride == 0
                || !vertices_fit
                || crate::shadow::find(from, vertex_len).is_none()
            {
                once!(slot, "rectangles: vertices outside their buffer, not drawn");
                return false;
            }
            // Vertices in memory the GPU owns: title memory there holds
            // nothing (said once, counted).
            if crate::regions::touches_owned(from as usize, vertex_len as usize) {
                crate::regions::refused(crate::regions::Refused::Rects, from as usize, vertex_len as usize);
                return false;
            }
            let Some((gpu, to)) = list.scratch(scratch_len) else {
                return false;
            };
            // A piece's address is not memory: its system copy is read
            // (`crate::pieces`).
            let address = from;
            let from = crate::pieces::readable(from, vertex_len, crate::pieces::Reader::Rects);
            // No live piece behind a piece's address: nothing to read.
            if crate::pieces::holds(from, 1) {
                once!(slot, "rectangles: vertices at a piece's address with no piece, not drawn");
                return false;
            }
            // A piece's system copy lies in the streaming allocator's arena,
            // whose blocks' pages are decommitted at their release
            // (`crate::pager`), which nothing orders with the submission
            // that reads them.
            let system_copy = from != address;
            let (from, to, stride) = (from as usize, to as usize, stride as usize);
            let n = rects as usize;
            list.defer_host_read(from as *const u8, n * 3 * stride, move || {
                // The vertices are read in place, at submission: no change
                // of mapping under the read (see
                // `crate::watch::title_memory_reading`).
                let _mapped = crate::watch::title_memory_reading(from, n * 3 * stride);
                // SAFETY: the scratch memory is the list's.
                let dst = unsafe { std::slice::from_raw_parts_mut(to as *mut u8, n * 6 * stride) };
                if system_copy {
                    // A piece's system copy may be gone by now: copied with
                    // a read that fails instead of faulting. Gone, the
                    // vertices are zeros: every vertex the same, triangles
                    // of no area, nothing drawn (but by a vertex shader
                    // that places vertices by `SV_VertexID`).
                    let mut src = vec![0u8; n * 3 * stride];
                    if crate::safecopy::copy_known(from as *const u8, src.as_mut_ptr(), src.len()) {
                        crate::primitive::expand_rects(&src, dst, stride, &elements);
                    } else {
                        dst.fill(0);
                        crate::pieces::rects_gone();
                    }
                    return;
                }
                // SAFETY: the vertices lie in a title buffer (checked when
                // recorded).
                let src = unsafe { std::slice::from_raw_parts(from as *const u8, n * 3 * stride) };
                crate::primitive::expand_rects(src, dst, stride, &elements);
            });
            let view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: gpu,
                SizeInBytes: scratch_len as u32,
                StrideInBytes: v.stride,
            };
            // SAFETY: an open list; the view names live scratch memory.
            unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
            self.host_input.vertex_count = 0;
        }
        true
    }

    pub(crate) fn draw_indexed(
        &mut self,
        list: &HostList,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        if indices == 0 || instances == 0 {
            return;
        }
        if self.masked_out() {
            return;
        }
        #[cfg(feature = "diagnostics")]
        self.trace("indexed", indices, first);
        // Indexed rectangles are drawn by the rectangle geometry stage
        // alone (nothing expands them on the CPU).
        let lost = self.topology == RECTANGLES && !self.completes_rects();
        if lost {
            once!("rectangles: indexed ones not drawn");
        }
        if crate::hudless::wanted() {
            self.before_shown_target(list, false);
        }
        let ran = !lost && self.prepare(list, true);
        if ran {
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
            #[cfg(not(feature = "diagnostics"))]
            list.note_program(|| self.program_text("indexed"));
            #[cfg(feature = "diagnostics")]
            self.draw_bytes(list, None);
            #[cfg(feature = "diagnostics")]
            let cells = self.cells_before(list);
            #[cfg(feature = "diagnostics")]
            let recorded = self.record_before(list, false, || {
                format!("indexed {indices}x{instances} from {first} base {base} instance {first_instance}")
            });
            let hud = self.hud_viewport();
            if let Some(viewport) = hud {
                self.set_hud_scissors(list, viewport);
                viewports(list, &[viewport]);
            }
            let half = hud.is_none() && self.half_ui(list);
            list.mark_work();
            let pipeline = if crate::uber_guard::enabled() {
                crate::pipeline::host_pipeline(self.pipeline as This)
            } else {
                None
            };
            // SAFETY: an open list with everything set.
            self.run_uber(list, pipeline, false, || unsafe {
                list.list.DrawIndexedInstanced(indices, instances, first, base, first_instance)
            });
            if hud.is_some() || half {
                scissors(list, &self.scissors);
                viewports(list, &self.viewports);
            }
            #[cfg(feature = "diagnostics")]
            crate::passrec::after(list, recorded);
            #[cfg(feature = "diagnostics")]
            self.cells_after(list, cells);
            #[cfg(feature = "diagnostics")]
            self.note_views(list, false, None);
            self.local_drawn += 1;
        }
        self.queried(list, ran);
        if !ran {
            note_dropped();
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }
}

impl State {
    /// Indirect execution of a one-argument signature of `kind` (PC
    /// numbering: 0 draw, 1 indexed draw, 2 dispatch, 10 mesh dispatch) with
    /// records `stride` bytes apart at title address `arguments`, and the
    /// record count at `count` if the title gives one: the GPU reads them
    /// from the buffer's host copy, where earlier dispatches may have
    /// written them. False if it cannot run on the host.
    /// Resolves `(source_resource_id, Option<[refl_w, refl_h]>)` from the bound shader-visible
    /// view heap and compute root tables for `rrhit::RESOLVE` (`71883e40620a567a`), verifying
    /// 32-byte slot alignment and checked heap bounds before fault-safe, stripe-coherent reads.
    fn rr_resolve_lookup(&self) -> Option<(usize, Option<[f32; 2]>)> {
        let heap = match self.heaps[0] {
            0 => return None,
            h => crate::descriptor::heap(h as This),
        };
        let (heap_start, heap_end) = heap.checked_view_bounds()?;
        let own_memory = heap.owns_memory();
        let (slot, dwords) = crate::rrhit::VIEW;
        let Root::Table(base) = self.roots_ref(true).get(slot)? else {
            return None;
        };
        let view_handle = crate::rrhit::checked_descriptor_handle(*base, dwords, heap_start, heap_end)?;
        let crate::descriptor::View::Shader(source, _) =
            crate::descriptor::view_safe(view_handle, own_memory)?
        else {
            return None;
        };
        let cbv_refl_size = (|| {
            let (cb_slot, cb_dwords) = crate::rrhit::REFL_CBV;
            let Root::Table(cb_base) = self.roots_ref(true).get(cb_slot)? else {
                return None;
            };
            let cb_handle =
                crate::rrhit::checked_descriptor_handle(*cb_base, cb_dwords, heap_start, heap_end)?;
            let crate::descriptor::View::Constant(addr, size) =
                crate::descriptor::view_safe(cb_handle, own_memory)?
            else {
                return None;
            };
            crate::rrhit::read_cbv_refl_size(addr, size)
        })();
        Some((source, cbv_refl_size))
    }

    pub(crate) fn execute_indirect(
        &mut self,
        list: &HostList,
        (kind, stride, max): (u32, u32, u32),
        arguments: u64,
        count: Option<u64>,
    ) -> bool {
        if max == 0 {
            return true;
        }
        // If this is a wanted Ray Reconstruction temporal resolve dispatch (`71883e40620a567a`),
        // capture the frame once at entry and invalidate on ANY early return (skip, missing args,
        // clamp/bind failure, or invalid heap/descriptor) so a same-frame guide cannot linger (P2-2).
        struct RrResolveGuard(Option<u64>);
        impl Drop for RrResolveGuard {
            fn drop(&mut self) {
                if let Some(frame) = self.0 {
                    crate::rrhit::invalidate_for_frame(frame);
                }
            }
        }
        let mut rr_guard = RrResolveGuard(
            (kind == 2 /* DISPATCH */
                && crate::dlss::rr_active()
                && crate::rrhit::wanted()
                && crate::pipeline::first_program_is(self.pipeline as This, crate::rrhit::RESOLVE))
            .then(crate::frame::current),
        );
        // `LARP_PIPE_SKIP=wide`: a draw inside an occlusion query is never skipped.
        crate::pipeline::make_set_query_open(list.queries().open());
        // Skip before the argument clamp can mutate the indirect buffer.
        if crate::pipeline::is_skipped(self.pipeline as This) {
            #[cfg(feature = "diagnostics")]
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        }
        if crate::pipeline::is_builder(self.pipeline as This) {
            return false;
        }
        const DRAW: u32 = 0;
        const INDEXED: u32 = 1;
        const DISPATCH: u32 = 2;
        const MESH: u32 = 10;
        // (done: nothing of it exists)
        if kind != DISPATCH && self.masked_out() {
            return true;
        }
        #[cfg(feature = "diagnostics")]
        let why = |what: &str| crate::pipeline::note_why(format!("indirect kind {kind}: {what}"));
        #[cfg(not(feature = "diagnostics"))]
        let why = |_: &str| {};
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            #[cfg(feature = "diagnostics")]
            crate::pipeline::note_drop(self.pipeline as This);
            return false;
        };
        // Indirect rectangles (the title's tiled lighting, 256
        // indirect draws a frame, makes their corners from the vertex
        // number) are completed by the pipeline's geometry stage: the
        // arguments stay the title's, three vertices a rectangle. They
        // cannot be expanded on the CPU, which does not know their count.
        // shortcut: in a pipeline without that stage, a rectangle with no
        // per-vertex inputs is drawn as its first triangle (three vertices,
        // half of it), and one with vertex buffers is not drawn.
        let made_rects = !p.rects
            && kind == DRAW
            && self.topology == RECTANGLES
            && !p.inputs.iter().any(|e| !e.per_instance);
        if made_rects {
            once!("rectangles: indirect ones without vertex inputs drawn as their first triangle");
        }
        let matches_kind = match kind {
            DRAW | INDEXED => {
                (self.topology != RECTANGLES || made_rects || p.rects) && !p.compute && !p.mesh
            }
            MESH => !p.compute && p.mesh,
            DISPATCH => p.compute,
            _ => false,
        };
        if !matches_kind {
            why(&format!(
                "pipeline mismatch (compute {}, mesh {}, topology {})",
                p.compute, p.mesh, self.topology
            ));
            return false;
        }
        let len = u64::from(stride) * u64::from(max.max(1));
        let Some(args) = self.memo.find(arguments, len, Asker::Indirect).cloned() else {
            why("arguments outside title buffers");
            return false;
        };
        let counter = match count {
            Some(at) => match self.memo.find(at, 4, Asker::Indirect).cloned() {
                Some(s) => Some((s, at)),
                None => {
                    why("count outside title buffers");
                    return false;
                }
            },
            None => None,
        };
        if !matches!(kind, DRAW | INDEXED | DISPATCH | MESH) || !has_host_signature(kind, stride) {
            why("no host signature");
            return false;
        }
        let offset = args.offset(arguments);
        // A dispatch by a program that takes the number of its first group,
        // which may have more groups than the host runs in one dimension:
        // in parts if its program's record can pass that
        // (`crate::indirect::bounded` says no), else as the title made it.
        #[cfg(feature = "diagnostics")]
        let based = if kind == DISPATCH && max == 1 && count.is_none() {
            p.group_base
        } else {
            None
        };
        #[cfg(feature = "diagnostics")]
        let exempt = based
            .and(p.stages.first())
            .and_then(|stage| crate::indirect::bounded(stage.shader.hash.as_str()));
        let split_param = if kind == DISPATCH && max == 1 && count.is_none() {
            p.indirect_split
        } else {
            None
        };
        let split_n = split_param
            .and(p.stages.first())
            .and_then(|stage| crate::indirect::split_parts(stage.shader.hash.as_str()));
        // (The signature asked only for a dispatch split in parts: `zip` took it for every execution.)
        let parts = split_param
            .zip(split_n)
            .and_then(|x| host_signature(DISPATCH, crate::indirect::PART_BYTES as u32).map(|s| (x, s)));
        let (clamped, at) = {
            args.refresh(list, arguments, len, Ask::sized(Who::Indirect, len));
            if let Some((s, at)) = &counter {
                s.refresh(list, *at, 4, Ask::sized(Who::Indirect, 4));
            }
            // The title's own record is executed where it is, in its host
            // copy: an indirect execution as the title made it. By the
            // title's ordering a record holds what its writer put there when
            // it is executed (its barrier to execute-indirect after the
            // write, passed through, or its wait for the writer's value: a
            // barrier at the start of the host list after it, `crate::list`
            // `cut`), and the title bounds nothing itself;
            // a clamp pass per such
            // record changed the counts of none. The list's budget does not
            // apply to it. Records executed in parts are clamped: a clamp
            // binds a compute pipeline of its own and copies clamped active
            // records into a place of a scratch buffer.
            let unclamped = parts.is_none();
            let (clamped, at) = if parts.is_some() {
                match crate::indirect::bound_split(list, (&args.buffer, offset)) {
                    Some((buf, at)) => (Some(buf), at),
                    None => {
                        why("not bounded (no clamp, or arguments not 4-byte aligned)");
                        return false;
                    }
                }
            } else {
                (None, offset)
            };
            #[cfg(feature = "diagnostics")]
            note_based(exempt, parts.is_some().then_some(p));
            // Diagnostics: whether a record executed as made by its count's
            // bound asks more than the host runs.
            #[cfg(feature = "diagnostics")]
            let checked = exempt.is_some() && {
                let tag = p.stages.first().and_then(|s| u32::from_str_radix(s.shader.hash.get(..8)?, 16).ok());
                let bounded_ref = clamped.as_ref().unwrap_or(&args.buffer);
                crate::indirect::record_check(list, (bounded_ref, at), tag.unwrap_or(u32::MAX))
            };
            #[cfg(not(feature = "diagnostics"))]
            let checked = false;
            // (A clamp or a check bound its own compute pipeline and root.)
            if !unclamped || checked {
                self.host_pipeline = 0;
                self.host_depth_bias = None;
                self.host_roots[1] = 0;
                self.bind_cache[1].valid = false;
            }
            // Where the record is in what the execution reads: in the
            // scratch buffer, or in the host copy itself.
            (clamped, at)
        };
        let bounded: &ID3D12Resource = clamped.as_ref().unwrap_or(&args.buffer);
        let ran = match kind {
            DRAW | INDEXED => self.prepare_with_pipeline(list, p, kind == INDEXED),
            MESH => self.prepare_with_pipeline(list, p, false),
            DISPATCH => self.bind(list, p, true),
            _ => false,
        };
        if !ran {
            why("prepare failed");
            return false;
        }
        // Snapshot SpecularHitDistance at opaque RT temporal resolve for DLSS Ray Reconstruction.
        if let Some(frame) = rr_guard.0
            && let Some((source, cbv_refl_size)) = self.rr_resolve_lookup()
        {
            // Disarm guard: `rrhit::snapshot` owns invalidation on any failure path from here.
            rr_guard.0 = None;
            crate::rrhit::snapshot(list, source, cbv_refl_size, frame);
        }
        drop(rr_guard);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| {
            self.op_text(format!("indirect kind {kind} max {max} at {arguments:#x}"), kind == DISPATCH)
        });
        #[cfg(not(feature = "diagnostics"))]
        list.note_program(|| self.program_text("indirect"));
        #[cfg(feature = "diagnostics")]
        self.draw_bytes(
            list,
            Some(crate::capture::ByteView {
                label: "indirect arguments".to_owned(),
                address: arguments,
                len,
                note: format!("kind {kind}, {max} record(s) of {stride} bytes, as the execution reads them"),
                host: if parts.is_some() {
                    Err("clamped into the scratch buffer in parts: not read".to_owned())
                } else {
                    Ok((bounded.clone(), at, format!("copy {} {}", args.id(), args.placement()), len))
                },
            }),
        );
        #[cfg(feature = "diagnostics")]
        let cells = if kind == DISPATCH { None } else { self.cells_before(list) };
        #[cfg(feature = "diagnostics")]
        let recorded = self.record_before(list, kind == DISPATCH, || {
            format!("indirect kind {kind} max {max} stride {stride} at {arguments:#x}{}", if parts.is_some() { " in parts" } else { "" })
        });
        list.mark_work();
        // SAFETY: an open list with everything set; the scratch buffer and
        // host copies are kept alive by the list, and the signature is cached.
        unsafe {
            if let Some((((param, dword), n_parts), signature)) = &parts {
                for part in 0..*n_parts {
                    list.list.SetComputeRoot32BitConstant(*param, part * crate::indirect::PART, *dword);
                    let at = at + u64::from(part) * crate::indirect::PART_BYTES;
                    list.list.ExecuteIndirect(signature, 1, bounded, at, None, 0);
                    #[cfg(test)]
                    INDIRECT_SPLIT_DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                list.list.SetComputeRoot32BitConstant(*param, 0, *dword);
                self.sent.forget(true, *param);
                self.bind_cache[1].valid = false;
            } else {
                with_host_signature(kind, stride, |signature| {
                    list.list.ExecuteIndirect(
                        signature,
                        max,
                        bounded,
                        at,
                        counter.as_ref().map(|(s, _)| &s.buffer),
                        counter.as_ref().map_or(0, |(s, at)| s.offset(*at)),
                    );
                });
            }
        };
        #[cfg(feature = "diagnostics")]
        crate::passrec::after(list, recorded);
        #[cfg(feature = "diagnostics")]
        self.cells_after(list, cells);
        #[cfg(feature = "diagnostics")]
        self.note_views(list, kind == DISPATCH, Some(if parts.is_some() { None } else { Some((arguments, len)) }));
        if kind == DISPATCH {
            self.local_dispatched += 1;
        } else {
            self.local_drawn += 1;
        }
        true
    }
}

/// The thread groups that hold `threads` threads in each dimension of a
/// compute pipeline's program: each count divided by the console program's
/// group size, rounded up. The host starts every lane of the last group.
fn groups_of(p: &HostPipeline, threads: [u32; 3]) -> [u32; 3] {
    let Some(stage) = p.stages.first() else { return threads };
    let Some(group) = stage.translated().threads.filter(|g| !g.contains(&0)) else {
        once!(
            pipeline = %p.name,
            "dispatch: counted in threads, of a program without a thread-group size; the counts are dispatched as \
             groups"
        );
        return threads;
    };
    std::array::from_fn(|d| threads[d].div_ceil(group[d]))
}

/// Diagnostics: indirect dispatches of programs with a group base executed
/// as made, by [`crate::indirect::Bound`], and those split, by program.
#[cfg(feature = "diagnostics")]
static BASED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
#[cfg(feature = "diagnostics")]
static SPLIT_BY: std::sync::Mutex<Option<std::collections::HashMap<String, u64>>> = std::sync::Mutex::new(None);

/// Diagnostics: an indirect dispatch of a program with a group base,
/// executed as made by its count's bound (`exempt`), or split (`split`,
/// its pipeline).
#[cfg(feature = "diagnostics")]
fn note_based(exempt: Option<crate::indirect::Bound>, split: Option<&crate::pipeline::host::HostPipeline>) {
    if let Some(b) = exempt {
        BASED[b as usize].fetch_add(1, Ordering::Relaxed);
    }
    if let Some(p) = split {
        let hash = p.stages.first().map_or("?", |s| s.shader.hash.as_str());
        let mut by = SPLIT_BY.lock().unwrap_or_else(|e| e.into_inner());
        let by = by.get_or_insert_with(Default::default);
        match by.get_mut(hash) {
            Some(n) => *n += 1,
            None => {
                by.insert(hash.to_owned(), 1);
            }
        }
    }
}

/// The split lines (diagnostics): indirect dispatches of programs with a
/// group base, executed as made or in parts, and the check of those
/// executed as made, per frame.
#[cfg(feature = "diagnostics")]
fn split_report(frames: f64) {
    let [cpu, writer, screen, unread] = [0, 1, 2, 3].map(|i| BASED[i].swap(0, Ordering::Relaxed) as f64 / frames);
    let mut by: Vec<(String, u64)> =
        SPLIT_BY.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default().into_iter().collect();
    by.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let split = by.iter().map(|(_, n)| *n).sum::<u64>() as f64 / frames;
    let most: Vec<String> = by.iter().take(16).map(|(h, n)| format!("{h} {:.1}", *n as f64 / frames)).collect();
    tracing::debug!(
        "  indirect dispatches of programs that take their first group's number, per frame: {:.1} executed as the \
         title made them ({cpu:.1} bounded by the CPU's caps, {writer:.1} by their writer's groups, {screen:.1} by \
         the screen's tiles, {unread:.1} with no bound read and nothing read that passes the limit); {split:.1} \
         executed in two parts through our clamp pass ({} programs), by program, most first: {}",
        cpu + writer + screen + unread,
        by.len(),
        most.join(", "),
    );
    let asked = &crate::indirect::EXEMPT_ASKED;
    let [over, largest, tag] = [0, 1, 2].map(|i| asked[i].swap(0, Ordering::Relaxed));
    tracing::debug!(
        "  indirect records executed as made that asked more than 65,535 groups in a dimension (must be 0; a \
         program that does belongs in indirect.rs OVER): {:.1} per frame; the most groups in x one asked: \
         {largest}; a program one of them was of: {}",
        over as f64 / frames,
        if over == 0 { "none".to_owned() } else { format!("{tag:08x}") },
    );
}

// Thread-local cache of host command signatures.
thread_local! {
    static MINE_SIGNATURES: std::cell::RefCell<Vec<((u32, u32), ID3D12CommandSignature)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[inline]
fn has_host_signature(kind: u32, stride: u32) -> bool {
    let hit = MINE_SIGNATURES.with_borrow(|m| m.iter().any(|(k, _)| *k == (kind, stride)));
    if hit {
        return true;
    }
    let Some(signature) = host_signature_made(kind, stride) else {
        return false;
    };
    MINE_SIGNATURES.with_borrow_mut(|m| m.push(((kind, stride), signature)));
    true
}

#[inline]
fn with_host_signature<R>(kind: u32, stride: u32, f: impl FnOnce(&ID3D12CommandSignature) -> R) -> Option<R> {
    MINE_SIGNATURES.with_borrow(|m| m.iter().find(|(k, _)| *k == (kind, stride)).map(|(_, s)| f(s)))
}

/// The host command signature for one argument of `kind` with records
/// `stride` bytes apart (no root arguments, so no root signature), made
/// once.
fn host_signature(kind: u32, stride: u32) -> Option<ID3D12CommandSignature> {
    if !has_host_signature(kind, stride) {
        return None;
    }
    with_host_signature(kind, stride, Clone::clone)
}

/// [`host_signature`], from the signatures every thread shares.
fn host_signature_made(kind: u32, stride: u32) -> Option<ID3D12CommandSignature> {
    static MADE: std::sync::Mutex<Vec<((u32, u32), ID3D12CommandSignature)>> =
        std::sync::Mutex::new(Vec::new());
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = made.iter().find(|(k, _)| *k == (kind, stride)) {
        return Some(s.clone());
    }
    let argument = D3D12_INDIRECT_ARGUMENT_DESC {
        Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
        ..Default::default()
    };
    let desc = D3D12_COMMAND_SIGNATURE_DESC {
        ByteStride: stride,
        NumArgumentDescs: 1,
        pArgumentDescs: &argument,
        NodeMask: 0,
    };
    let mut signature: Option<ID3D12CommandSignature> = None;
    // SAFETY: a description of one argument; no root arguments.
    let result = unsafe {
        crate::host::host()?.device.CreateCommandSignature(
            &desc,
            None::<&ID3D12RootSignature>,
            &mut signature,
        )
    };
    if let Err(e) = result {
        once!(error = %e, kind, stride, "host command signature: refused");
        return None;
    }
    let signature = signature?;
    #[cfg(feature = "diagnostics")]
    crate::passes::signature(&signature, kind);
    made.push(((kind, stride), signature.clone()));
    Some(signature)
}

/// For the table at `table`, the entries among the shader's half places
/// there (`halves`, their dwords, `HostShader::half_views`) whose view has
/// an unsigned twin (`crate::halves::twin`): (entry, view, twin). Each half
/// place's view is counted by its format (`crate::halves::looked`).
fn half_twins(
    heap: &crate::descriptor::Heap,
    live: &crate::descriptor::stage::Live,
    table: u64,
    halves: &[u32],
) -> Vec<(u32, View, View)> {
    let mut twins = Vec::new();
    for &dword in halves {
        let k = dword / 8;
        let handle = table + u64::from(k) * 32;
        // (An entry past the heap's end has no record: the list names the null slot.)
        let view = if heap.index(handle).is_none() {
            None
        } else if let Some(r) = crate::descriptor::staged_record(handle)
            && let Some(taken) = crate::descriptor::stage::find(&r, live)
        {
            Some(taken.view().clone())
        } else {
            crate::descriptor::view(handle)
        };
        if let Some(twin) = crate::halves::looked(view.as_ref())
            && let Some(view) = view
            && !twins.iter().any(|w: &(u32, View, View)| w.0 == k)
        {
            twins.push((k, view, twin));
        }
    }
    twins
}

/// The kind a list's entry is made readable as: its class in the table's
/// layout ([`Built::entries`]).
fn entry_kind(entry: u32) -> ResourceType {
    match entry >> crate::tablefill::CLASS_SHIFT & 3 {
        crate::tablefill::SRV => ResourceType::Srv,
        crate::tablefill::UAV => ResourceType::Uav,
        _ => ResourceType::Cbv,
    }
}

/// Descriptor input shared by the carry check, view translation and owed work.
#[derive(Clone, Copy)]
enum TableRecord {
    Missing,
    Legacy(u64),
    Snapshot([u64; 4]),
}

impl TableRecord {
    fn read(handle: u64, in_heap: bool, single_read: bool) -> Self {
        if !in_heap {
            Self::Missing
        } else if single_read {
            Self::Snapshot(crate::descriptor::record_words(handle))
        } else {
            Self::Legacy(handle)
        }
    }

    fn words(self) -> Option<[u64; 4]> {
        match self {
            Self::Missing => None,
            // Use the coherent stripe reader so persistent tables never tear against
            // CopyDescriptorsSimple's two-16B stores.
            Self::Legacy(handle) => Some(crate::descriptor::record_words(handle)),
            Self::Snapshot(words) => Some(words),
        }
    }

    fn staged(self) -> Option<crate::descriptor::Record> {
        match self {
            Self::Missing => None,
            Self::Legacy(handle) => crate::descriptor::staged_record(handle),
            Self::Snapshot(words) => crate::descriptor::staged_from_words(words),
        }
    }

    fn view(self) -> Option<View> {
        match self {
            Self::Missing => None,
            Self::Legacy(handle) => crate::descriptor::view(handle),
            Self::Snapshot(words) => crate::descriptor::view_from_words(words),
        }
    }
}

const TRANSIENT_MEMO_SLOTS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
struct TransientEpoch {
    frame: u64,
    part: u64,
    list: u64,
    live: u64,
    heap: usize,
    host_heap: usize,
    title_null: u32,
    counts: Counts,
    need_view: bool,
}

#[derive(Default)]
struct TransientTables {
    epoch: Option<TransientEpoch>,
    entries: [TransientMemoEntry; 32],
    scratch_cbvs: [Option<((usize, u64, u64), u32)>; 32],
}

impl TransientTables {
    fn begin(&mut self, epoch: TransientEpoch) {
        if self.epoch != Some(epoch) {
            self.epoch = Some(epoch);
            for entry in &mut self.entries {
                entry.len = 0;
            }
            self.scratch_cbvs.fill(None);
        }
    }
}

#[derive(Default)]
struct TransientMemoEntry {
    hash: u64,
    len: usize,
    count: usize,
    tail: u64,
    entries: [u32; TRANSIENT_MEMO_SLOTS],
    records: [Option<[u64; 4]>; TRANSIENT_MEMO_SLOTS],
    words: [u32; TRANSIENT_MEMO_SLOTS],
    zero: Option<u32>,
    placement: (usize, u64, u64),
}

struct TransientInput {
    hash: u64,
    count: usize,
    entries: [u32; TRANSIENT_MEMO_SLOTS],
    records: [Option<[u64; 4]>; TRANSIENT_MEMO_SLOTS],
    at: [u16; TRANSIENT_MEMO_SLOTS],
    zero: u16,
    staged: u16,
    constants: u16,
    resolved_words: [u32; TRANSIENT_MEMO_SLOTS],
}

/// Traverse entries in layout order without visiting the ordinary nulls.
fn memo_writes(mut mask: u16) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let i = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(i)
    })
}

impl TransientInput {
    fn slot(&self, i: usize) -> usize {
        (self.entries[i] & crate::tablefill::INDEX) as usize
    }

    fn read(
        count: u32,
        entries: &[u32],
        read: &impl Fn(u32) -> TableRecord,
        resolve_constants: bool,
        mut ready: impl FnMut(u32, crate::descriptor::Record) -> Option<(u32, Lasts)>,
    ) -> Option<Self> {
        use std::hash::Hasher;
        use crate::tablefill::{CLASS_SHIFT, INDEX};

        let count = count as usize;
        if count == 0 || count > TRANSIENT_MEMO_SLOTS || entries.is_empty() || entries.len() > TRANSIENT_MEMO_SLOTS {
            return None;
        }
        let mut key = Self {
            hash: 0,
            count,
            entries: [0; TRANSIENT_MEMO_SLOTS],
            records: [None; TRANSIENT_MEMO_SLOTS],
            at: [0; TRANSIENT_MEMO_SLOTS],
            zero: 0,
            staged: 0,
            constants: 0,
            resolved_words: [0; TRANSIENT_MEMO_SLOTS],
        };
        let mut hash = crate::descriptor::stage::KeyHasher::default();
        hash.write_usize(count);
        let mut seen = 0u16;
        for (i, &e) in entries.iter().enumerate() {
            let slot = (e & INDEX) as usize;
            if slot >= count {
                return None;
            }
            let bit = 1u16 << slot;
            // Overlapping layout entries have their own legacy overwrite
            // rules; let the ordinary walk process them.
            if seen & bit != 0 {
                return None;
            }
            seen |= bit;
            let shape = e & (INDEX | 3 << CLASS_SHIFT);
            hash.write_u32(shape);
            key.at[slot] = i as u16 + 1;
            key.entries[i] = shape | (Lasts::List as u32) << LASTS_SHIFT;
            match read(slot as u32) {
                TableRecord::Missing => hash.write_u8(0),
                TableRecord::Snapshot(words) => {
                    if let Some(zero) = crate::descriptor::static_table_entry(words) {
                        if zero {
                            key.zero |= 1 << i;
                            key.entries[i] |= (Own::Place as u32) << OWN_SHIFT;
                        }
                    } else if let Some(r) = crate::descriptor::staged_from_words(words) {
                        let (word, lasts) = ready(e, r)?;
                        hash.write_u32(word);
                        key.staged |= 1 << i;
                        key.resolved_words[i] = word;
                        key.entries[i] = shape | (lasts as u32) << LASTS_SHIFT;
                    } else if resolve_constants && crate::descriptor::constant_record(words) {
                        key.constants |= 1 << i;
                    } else {
                        return None;
                    }
                    key.records[i] = Some(words);
                    hash.write_u8(1);
                    for word in words {
                        hash.write_u64(word);
                    }
                }
                TableRecord::Legacy(_) => return None,
            }
        }
        key.hash = hash.finish();
        Some(key)
    }
}

fn parse_table_memo(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| v.trim() == "1")
}

fn table_memo_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    !cfg!(feature = "diagnostics")
        && !crate::w4::memo_v2()
        && *ENABLED.get_or_init(|| parse_table_memo(std::env::var("LARP_TABLE_MEMO").ok().as_deref()))
}

#[cfg(test)]
#[test]
fn table_memo_env_trims_whitespace_like_w4_gates() {
    assert!(parse_table_memo(Some("1")));
    assert!(parse_table_memo(Some(" 1\t\n")));
    assert!(!parse_table_memo(Some("0")));
    assert!(!parse_table_memo(Some("")));
    assert!(!parse_table_memo(Some("true")));
    assert!(!parse_table_memo(None));
}

fn table_memo_v2_enabled() -> bool {
    !cfg!(feature = "diagnostics") && crate::w4::memo_v2()
}

const MEMO_V2_SETS: usize = 16;
const MEMO_V2_WAYS: usize = 4;
const MEMO_V2_MAX_GEN: u64 = u64::MAX >> 1;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScratchCbvMemo {
    None,
    V1,
    V2,
}

#[derive(Clone, Copy)]
struct MemoBind {
    heap_key: usize,
    staged_here: bool,
    now: Counts,
    need_view: bool,
    tail: u64,
    writes: u64,
    count: u32,
    layout: u64,
    constants: bool,
}

enum MemoStand {
    Made,
    Sorted(SortedInput),
}

enum SortedEntry {
    Listed,
    Read(TableRecord),
    Unread,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TransientLife {
    frame: u64,
    part: u64,
    list: u64,
    live: u64,
    heap: usize,
    host_heap: usize,
    title_null: u32,
    counts: Counts,
}

#[derive(Clone, Copy, Default)]
struct MemoTag {
    stamp: u64,
    key: u64,
}

impl MemoTag {
    fn serves(self, stamp: u64) -> bool {
        self.stamp == stamp || self.stamp == stamp | 1
    }
}

struct TransientTablesV2 {
    life: Option<TransientLife>,
    generation: u64,
    tags: [[MemoTag; MEMO_V2_WAYS]; MEMO_V2_SETS],
    turn: [u8; MEMO_V2_SETS],
    entries: Box<[TransientMemoEntry]>,
    scratch_cbvs: [(u64, (usize, u64, u64), u32); 32],
}

impl Default for TransientTablesV2 {
    fn default() -> Self {
        Self {
            life: None,
            generation: 0,
            tags: Default::default(),
            turn: [0; MEMO_V2_SETS],
            entries: std::iter::repeat_with(TransientMemoEntry::default).take(MEMO_V2_SETS * MEMO_V2_WAYS).collect(),
            scratch_cbvs: [(0, (0, 0, 0), 0); 32],
        }
    }
}

impl TransientTablesV2 {
    fn begin(&mut self, life: TransientLife) {
        if self.life != Some(life) {
            self.life = Some(life);
            if self.generation >= MEMO_V2_MAX_GEN {
                self.tags = Default::default();
                self.turn = [0; MEMO_V2_SETS];
                self.scratch_cbvs = [(0, (0, 0, 0), 0); 32];
                self.generation = 1;
            } else {
                self.generation += 1;
            }
        }
    }

    fn stamp(&self, need_view: bool) -> u64 {
        self.generation << 1 | u64::from(need_view)
    }

    fn find(&self, key: u64, stamp: u64, holds: impl Fn(&TransientMemoEntry) -> bool) -> Option<&TransientMemoEntry> {
        let set = key as usize % MEMO_V2_SETS;
        self.tags[set]
            .iter()
            .enumerate()
            .filter(|(_, tag)| tag.key == key && tag.serves(stamp))
            .map(|(way, _)| &self.entries[set * MEMO_V2_WAYS + way])
            .find(|entry| holds(entry))
    }

    fn place(&mut self, key: u64, stamp: u64) -> &mut TransientMemoEntry {
        let set = key as usize % MEMO_V2_SETS;
        let generation = self.generation;
        let tags = &mut self.tags[set];
        let way = tags
            .iter()
            .position(|tag| tag.key == key && tag.stamp | 1 == stamp | 1)
            .or_else(|| tags.iter().position(|tag| tag.stamp >> 1 != generation))
            .unwrap_or_else(|| {
                let way = usize::from(self.turn[set]);
                self.turn[set] = ((way + 1) % MEMO_V2_WAYS) as u8;
                way
            });
        tags[way] = MemoTag { stamp, key };
        &mut self.entries[set * MEMO_V2_WAYS + way]
    }
}

fn forget_transient_tables(memo: &mut Option<Box<TransientTables>>) {
    if let Some(memo) = memo {
        memo.epoch = None;
    }
}

fn forget_transient_tables_v2(memo: &mut Option<Box<TransientTablesV2>>) {
    if let Some(memo) = memo {
        memo.life = None;
    }
}

impl TransientMemoEntry {
    fn holds(&self, input: &TransientInput, n: usize, tail: u64, zero: Option<u32>) -> bool {
        self.len == n
            && self.hash == input.hash
            && self.count == input.count
            && self.tail == tail
            && self.zero == zero
            && self.entries[..n] == input.entries[..n]
            && self.records[..n] == input.records[..n]
            && memo_writes(input.staged | input.constants).all(|i| self.words[input.slot(i)] == input.resolved_words[i])
    }

    fn lend(&self, input: &TransientInput, built: &mut Built) {
        built.words.clear();
        built.words.extend_from_slice(&self.words[..input.count]);
        (built.chunk, built.offset, built.gpu) = self.placement;
    }

    fn keep(&mut self, input: &TransientInput, n: usize, tail: u64, zero: Option<u32>, words: &[u32], placement: (usize, u64, u64)) {
        self.hash = input.hash;
        self.len = n;
        self.count = input.count;
        self.tail = tail;
        self.zero = zero;
        self.entries[..n].copy_from_slice(&input.entries[..n]);
        self.records[..n].copy_from_slice(&input.records[..n]);
        self.words[..input.count].copy_from_slice(words);
        self.placement = placement;
    }
}

impl TransientInput {
    fn write(&self, words: &mut Vec<u32>, title_null: u32, zero: Option<u32>) {
        words.clear();
        words.resize(self.count, title_null);
        if let Some(zero) = zero {
            for i in memo_writes(self.zero) {
                words[self.slot(i)] = zero;
            }
        }
        for i in memo_writes(self.staged | self.constants) {
            words[self.slot(i)] = self.resolved_words[i];
        }
    }

    fn finish(&self, n: usize, tail: u64, built: &mut Built) {
        built.room = tail;
        built.rows = held_rows(self.count, tail);
        built.at.clear();
        built.at.extend_from_slice(&self.at[..self.count]);
        built.records.clear();
        built.records.extend_from_slice(&self.records[..n]);
        built.entries.copy_from_slice(&self.entries[..n]);
        built.owed = 0;
        built.owing.clear();
        built.owing.resize(1, 0);
        built.found.clear();
    }
}

struct SortedInput {
    input: TransientInput,
    sorted: usize,
    simple: u16,
    whole: bool,
}

impl SortedInput {
    fn sort(
        count: u32,
        entries: &[u32],
        read: &impl Fn(u32) -> TableRecord,
        resolve_constants: bool,
        mut ready: impl FnMut(u32, crate::descriptor::Record) -> Option<(u32, Lasts)>,
    ) -> Self {
        use std::hash::Hasher;
        use crate::tablefill::{CLASS_SHIFT, INDEX};

        let count = count as usize;
        let mut key = TransientInput {
            hash: 0,
            count,
            entries: [0; TRANSIENT_MEMO_SLOTS],
            records: [None; TRANSIENT_MEMO_SLOTS],
            at: [0; TRANSIENT_MEMO_SLOTS],
            zero: 0,
            staged: 0,
            constants: 0,
            resolved_words: [0; TRANSIENT_MEMO_SLOTS],
        };
        let (mut sorted, mut simple) = (0, 0u16);
        if count == 0 || count > TRANSIENT_MEMO_SLOTS || entries.is_empty() || entries.len() > TRANSIENT_MEMO_SLOTS {
            return Self { input: key, sorted, simple, whole: false };
        }
        let mut hash = crate::descriptor::stage::KeyHasher::default();
        hash.write_usize(count);
        let mut seen = 0u16;
        for (i, &e) in entries.iter().enumerate() {
            let slot = (e & INDEX) as usize;
            if slot >= count || seen & 1 << slot != 0 {
                return Self { input: key, sorted, simple, whole: false };
            }
            seen |= 1 << slot;
            let shape = e & (INDEX | 3 << CLASS_SHIFT);
            hash.write_u32(shape);
            key.at[slot] = i as u16 + 1;
            key.entries[i] = shape | (Lasts::List as u32) << LASTS_SHIFT;
            match read(slot as u32) {
                TableRecord::Missing => {
                    simple |= 1 << i;
                    hash.write_u8(0);
                }
                TableRecord::Snapshot(words) => {
                    key.records[i] = Some(words);
                    if let Some(zero) = crate::descriptor::static_table_entry(words) {
                        if zero {
                            key.zero |= 1 << i;
                            key.entries[i] |= (Own::Place as u32) << OWN_SHIFT;
                        } else {
                            simple |= 1 << i;
                        }
                    } else if let Some(r) = crate::descriptor::staged_from_words(words) {
                        if let Some((word, lasts)) = ready(e, r) {
                            hash.write_u32(word);
                            key.staged |= 1 << i;
                            key.resolved_words[i] = word;
                            key.entries[i] = shape | (lasts as u32) << LASTS_SHIFT;
                        } else {
                            return Self { input: key, sorted: i + 1, simple, whole: false };
                        }
                    } else if resolve_constants && crate::descriptor::constant_record(words) {
                        key.constants |= 1 << i;
                    } else {
                        return Self { input: key, sorted: i + 1, simple, whole: false };
                    }
                    hash.write_u8(1);
                    for word in words {
                        hash.write_u64(word);
                    }
                }
                TableRecord::Legacy(_) => return Self { input: key, sorted, simple, whole: false },
            }
            sorted = i + 1;
        }
        key.hash = hash.finish();
        Self { input: key, sorted, simple, whole: true }
    }

    fn entry(&self, i: usize, title_null: u32, built: &mut Built, changed: &mut bool) -> SortedEntry {
        if i >= self.sorted {
            return SortedEntry::Unread;
        }
        let input = &self.input;
        let record = input.records[i].map_or(TableRecord::Missing, TableRecord::Snapshot);
        if self.simple & 1 << i == 0 {
            return SortedEntry::Read(record);
        }
        let e = built.entries[i];
        let k = (e & crate::tablefill::INDEX) as usize;
        let found = Entry {
            word: title_null,
            owed: false,
            lasts: Lasts::List,
            own: Own::None,
        };
        if let Some(pos) = built.promo_cache.iter().position(|(idx, _)| usize::from(*idx) == k) {
            built.promo_cache.swap_remove(pos);
        }
        *changed |= found.word != built.words[k];
        built.words[k] = found.word;
        built.at[k] = i as u16 + 1;
        built.records[i] = input.records[i];
        built.entries[i] = walked(e, &found);
        SortedEntry::Listed
    }
}

#[derive(Default)]
struct TableMemoProbe {
    frame: u64,
    period: u64,
    hits: u64,
    misses: u64,
    seen: std::collections::HashSet<[u8; 16]>,
}

fn table_memo_probe_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| parse_table_memo(std::env::var("LARP_TABLE_MEMO_PROBE").ok().as_deref()))
}

fn count_table_memo_probe(hash: blake3::Hasher) {
    thread_local! {
        static PROBE: std::cell::RefCell<TableMemoProbe> = Default::default();
    }
    let mut key = [0; 16];
    key.copy_from_slice(&hash.finalize().as_bytes()[..16]);
    let frame = crate::frame::current();
    PROBE.with_borrow_mut(|probe| {
        if probe.frame != frame {
            probe.frame = frame;
            probe.seen.clear();
        }
        let period = frame / 120;
        if probe.period != period {
            if probe.hits + probe.misses != 0 {
                tracing::info!(
                    recorder = ?std::thread::current().id(),
                    first_frame = probe.period * 120,
                    hits = probe.hits,
                    misses = probe.misses,
                    "transient descriptor table memo probe"
                );
            }
            probe.period = period;
            probe.hits = 0;
            probe.misses = 0;
        }
        if probe.seen.insert(key) {
            probe.misses += 1;
        } else {
            probe.hits += 1;
        }
    });
}

fn single_read_stand() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("LARP_SINGLE_READ_STAND").as_deref() != Ok("0"))
}

/// Group the promotions for one table by entry, keeping the largest reach.
fn table_promo_reaches(promo_cbvs: &[larp_shader::emit::PromoCbv], table_slot: u8) -> Vec<(u32, u64)> {
    let mut reaches: Vec<_> = promo_cbvs.iter()
        .filter(|c| c.table_slot == table_slot)
        .map(|c| (u32::from(c.entry_idx), promoted_reach(c.max_bytes)))
        .collect();
    reaches.sort_unstable_by_key(|&(entry, reach)| (entry, std::cmp::Reverse(reach)));
    reaches.dedup_by_key(|r| r.0);
    reaches
}

/// The word of the table entry if its record carries bytes of
/// the fed heap (`crate::descriptor::stage::carried_bytes`): their place in
/// the heap view (`larp_shader::emit::BYTES_IN_HEAP`), and the list's
/// read of them noted, as for a table's constants ([`table_constants`]):
/// they are complete before the list is closed, and its submission goes
/// behind their copies. No view is made and nothing is held; the word
/// stands while the list does. None for any other record, and for bytes the
/// heap view does not show on 16 bytes (or with no heap view): that entry
/// is a view like any other.
fn bytes_word(list: &HostList, host: &crate::descriptor::host::HostHeap, record: TableRecord) -> Option<u32> {
    let r = record.staged()?;
    let (at, len) = crate::descriptor::stage::carried_bytes(&r)?;
    let units = host.heap_view(at, len)?;
    // `LARP_PLAIN_VIEWS=1`: the fed heap's copy lives for the run (`crate::heapfeed::FED`): a list need not
    // hold it.
    if crate::descriptor::stage::plain_on() {
        return crate::heapfeed::made_holding(at, u64::from(len)).then_some(larp_shader::emit::BYTES_IN_HEAP | units);
    }
    let copy = crate::heapfeed::copy_holding(at, u64::from(len))?;
    copy.refresh(list, at, u64::from(len), Ask::sized(Who::TableSrv, u64::from(len)));
    Some(larp_shader::emit::BYTES_IN_HEAP | units)
}

/// `crate::port`: the bits of a word that names its bytes by their place in the fed heap.
const PORT_PLACE: u32 = larp_shader::emit::CONSTANTS_IN_HEAP | larp_shader::emit::BYTES_IN_HEAP;

/// A list's entry (its index and class) with what a walk found: what its
/// word is ([`Own`]), whether its work is owed again ([`OWED`]) and how long
/// the work done stands ([`Lasts`]).
fn walked(entry: u32, found: &Entry) -> u32 {
    entry & !(3 << OWN_SHIFT | OWED | 3 << LASTS_SHIFT)
        | (found.own as u32) << OWN_SHIFT
        | if found.owed { OWED } else { 0 }
        | (found.lasts as u32) << LASTS_SHIFT
}

impl Built {
    /// Sets `owed` and `owing` by the entries that are [`OWED`].
    fn owe(&mut self) {
        self.owing.clear();
        self.owing.resize(self.words.len().div_ceil(64), 0);
        self.owed = 0;
        for &e in &self.entries {
            if e & OWED != 0 {
                let k = (e & crate::tablefill::INDEX) as usize;
                self.owing[k / 64] |= 1 << (k % 64);
                self.owed += 1;
            }
        }
    }

    /// Whether the entry at slot `k` of the table is owed.
    fn owes(&self, k: u32) -> bool {
        self.owing.get(k as usize / 64).is_some_and(|w| w & 1 << (k % 64) != 0)
    }
}

/// How long the work of `readable`'s answer stands; with none, it is owed
/// at every read.
fn lasts_of(steady: Option<Steady>) -> Lasts {
    steady.map_or(Lasts::Counts, Steady::lasts)
}

/// What a depth view does with its texture: `DEPTH_READ` if the view
/// writes no plane the format has (the title's read-only flags, with
/// which the host view is made), else `DEPTH_WRITE`
/// (`State::targets_used` notes each).
fn depth_state(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> u32 {
    // D16_UNORM and D32_FLOAT: depth formats without a stencil plane.
    const ONE_PLANE: [i32; 2] = [55, 40];
    let Some(desc) = desc else {
        return DEPTH_WRITE;
    };
    let format = if desc.Format.0 == 0 {
        // SAFETY: a live texture; a view without a format has its own.
        unsafe { texture.GetDesc() }.Format.0
    } else {
        desc.Format.0
    };
    let mut needed = D3D12_DSV_FLAG_READ_ONLY_DEPTH.0;
    if !ONE_PLANE.contains(&format) {
        needed |= D3D12_DSV_FLAG_READ_ONLY_STENCIL.0;
    }
    if desc.Flags.0 & needed == needed {
        DEPTH_READ
    } else {
        DEPTH_WRITE
    }
}

/// `staged`: the staged view the list took for `view`. What its making
/// resolved is used in place of resolving the view again: a buffer view's
/// copy (`crate::descriptor::stage`'s `Answer`), and what a use of a texture
/// view finds it to be (`crate::descriptor::host::TextureUse`: the view a
/// placed one stands for, the host copy, a cast, an alias). What is left
/// here is the list's and the command's: the note of the use, an alias's
/// copy, the cast's read or write, the twin's hold. Returns what a later use
/// of the view in the same list needs ([`Steady`]); none: all of this again.
///
/// A buffer view's copy whose card buffer is the layer's
/// (`Shadow::only_held`: the fed heap, pieces, memory the GPU owns, a
/// buffer object's copy) needs of the list only that it hold the copy
/// (`Shadow::owned_use`), so the answer stands while the list does; of a
/// buffer object's copy, until a write lock on an object opens (the use
/// under an open lock is noted, `crate::bufobj::opened`). Any other copy
/// gets its refresh step, which stands until the list's refreshes are
/// emptied. Shaders' writes through a copy whose writes do not stay are
/// declared at every use.
fn readable(
    list: &HostList,
    kind: ResourceType,
    view: &View,
    staged: Option<&crate::descriptor::stage::Taken>,
    // Whether the shader stores to this UAV, known exactly (store provenance, `LARP_STORE_PROVENANCE=1`); None:
    // as the shader's `STORES` says.
    writes: Option<bool>,
) -> Option<Steady> {
    #[cfg(feature = "diagnostics")]
    use crate::descriptor::host::drawstat;
    #[cfg(feature = "diagnostics")]
    let _timed = drawstat::span(drawstat::READABLE, drawstat::READABLE_T);
    #[cfg(feature = "diagnostics")]
    crate::texevents::picked(view);
    #[cfg(feature = "diagnostics")]
    if let View::Shader(resource, _) = view
        && crate::descriptor::host::is_texture_view(view)
    {
        crate::texevents::drawn_object(*resource as crate::object::This);
    }
    // Diagnostics: what the ask found.
    #[cfg(feature = "diagnostics")]
    let mut found = drawstat::OTHER;
    const UNORDERED_ACCESS: u32 = 0x8;
    // A view of nothing: nothing to make readable, now or later.
    if crate::descriptor::stage::of_nothing(view) {
        #[cfg(feature = "diagnostics")]
        drawstat::add(found, 1);
        return Some(Steady::Any);
    }
    let mut steady = None;
    // A texture view's resolution, kept by its staged view.
    let kept = staged.and_then(crate::descriptor::stage::Taken::texture);
    #[cfg(feature = "diagnostics")]
    if let Some(kept) = kept {
        use crate::descriptor::host::texture_check;
        drawstat::add(drawstat::TEXTURE_KEPT, 1);
        texture_check::compare(view, kept);
    }
    let fresh_placed;
    let placed = match kept {
        Some(kept) => kept.placed.as_ref(),
        None => {
            fresh_placed = crate::descriptor::host::placed_texture(view);
            fresh_placed.as_ref()
        }
    };
    let view = placed.unwrap_or(view);
    // Buffer views read title memory: their range is copied at submission;
    // what shaders write through unordered access goes back to it after.
    let fresh;
    let copy = match staged.and_then(crate::descriptor::stage::Taken::answer) {
        Some((resolved, _stamp, _range)) => {
            #[cfg(feature = "diagnostics")]
            {
                drawstat::add(drawstat::RESOLVED_STAGED, 1);
                let (shadow, address, len) = resolved;
                let now = crate::descriptor::host::buffer_copy(view);
                resolved_check::compare(
                    Asker::TableView.words(),
                    "the staged view",
                    address,
                    len,
                    _stamp,
                    Some(_range),
                    Some((shadow, address, len)),
                    now.as_ref().map(|(s, a, l)| (&**s, *a, *l)),
                );
            }
            resolved.0.used_again();
            Some(resolved)
        }
        // A view of a texture has no buffer copy.
        None if kept.is_some() => None,
        None => {
            #[cfg(feature = "diagnostics")]
            if crate::descriptor::host::buffer_range(view).is_some_and(|r| r.1 > 0) {
                drawstat::add(drawstat::FINDS + Asker::TableView as usize, 1);
            }
            fresh = crate::descriptor::host::buffer_copy(view);
            fresh.as_ref().map(|(copy, address, len)| (&**copy, *address, *len))
        }
    };
    if let Some((shadow, address, len)) = copy {
        let who = match kind {
            ResourceType::Srv => Who::TableSrv,
            ResourceType::Uav => Who::TableUav,
            ResourceType::Cbv => Who::TableCbv,
            _ => Who::TableOther,
        };
        // Shaders' writes through it stay in the buffer, with nothing to
        // declare: the fed heap. Through any other copy they are declared at
        // every use.
        let declared = kind == ResourceType::Uav && !shadow.writes_stay();
        if shadow.only_held() {
            let _first = shadow.owned_use(list, address, len, Ask::sized(who, len));
            steady = match (shadow.uploaded(), declared) {
                (_, true) => None,
                (true, false) => Some(Steady::Object),
                (false, false) => Some(Steady::Held { writes: shadow.writes_stay() }),
            };
            #[cfg(feature = "diagnostics")]
            {
                found = drawstat::BUFFER_OWNED;
                drawstat::add(if _first { drawstat::OWNED_FIRST } else { drawstat::OWNED_AGAIN }, 1);
                drawstat::add(drawstat::OWNED_OBJECT, u64::from(matches!(steady, Some(Steady::Object))));
            }
        } else {
            shadow.refresh(list, address, len, Ask::sized(who, len));
            if !declared {
                steady = Some(Steady::Read);
            }
            #[cfg(feature = "diagnostics")]
            {
                found = drawstat::BUFFER_REFRESH;
                drawstat::add(drawstat::REFRESHES, 1);
            }
        }
        #[cfg(feature = "diagnostics")]
        drawstat::add(drawstat::UNORDERED_DECLARED, u64::from(declared));
        if kind == ResourceType::Uav {
            // A shader that cannot store to buffers leaves the range as
            // the title has it: nothing to find afterwards.
            if writes.unwrap_or_else(|| STORES.get()) {
                shadow.gpu_writes(list, address, len);
            } else {
                if writes.is_some() && STORES.get() {
                    crate::barriers::STORE_PROV_READONLY_UAV_BINDS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                }
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, len);
                }
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    if found == drawstat::OTHER && view.is_buffer() {
        found = drawstat::BUFFER_NONE;
    }
    // A texture view's host side, asked by the uses below that read it
    // (`crate::descriptor::host::TextureSide`) unless it was kept.
    let mut asked = None;
    match (view, kind) {
        (View::Shader(resource, _), ResourceType::Srv) => {
            #[cfg(feature = "diagnostics")]
            if found == drawstat::OTHER {
                found = drawstat::TEXTURE;
            }
            let this = *resource as This;
            // Its host side: whether it is a view the title placed in
            // another format that is a view of the texture the host writes
            // there (`crate::formatviews`), its host copy, and an alias.
            let side = match kept {
                Some(kept) => &kept.side,
                None => &*asked.insert(crate::descriptor::host::TextureSide::of(view, placed.is_some())),
            };
            #[cfg(feature = "diagnostics")]
            drawstat::add(drawstat::TEXTURE_RESOLVED, u64::from(side.copy.is_some()));
            // A view the title placed, in another format, in the memory of
            // a texture the host writes: that texture's texels, copied on
            // the host (title memory does not have them).
            let alias = side.alias.map(|source| source as This);
            let aliased = alias.is_some_and(|source| crate::texture::alias(list, this, source));
            // Diagnostics: a use of a texture the title fills.
            #[cfg(feature = "diagnostics")]
            if !aliased
                && let Some(copy) = &side.copy
                && copy.title_written()
            {
                crate::texture::used(this);
            }
            #[cfg(not(feature = "diagnostics"))]
            let _ = aliased;
            if let Some(copy) = &side.copy {
                // Read through a view in another format by a command that
                // also writes it (`CS_ScreenProbes_PrefilterRadianceMips`):
                // the command's use of it is the write, as the console
                // reads the memory as it is.
                let written_here = side.cast && CAST_USE.with_borrow_mut(|c| c.read(*resource));
                if !written_here {
                    const SHADER_READ: u32 = 0x40 | 0x80;
                    list.uses(this, copy, SHADER_READ);
                }
                // Read again in the list, the note stands until a texture
                // of the list is written: but a view placed by the title,
                // an alias's copy, and a depth texture (a draw between may
                // write it) are asked at every use.
                const DEPTH_STENCIL: u32 = 0x2;
                if placed.is_none() && alias.is_none() && copy.flags() & DEPTH_STENCIL == 0 {
                    steady = Some(Steady::Texture);
                }
            }
            #[cfg(feature = "diagnostics")]
            if let Some(copy) = &side.copy {
                // SAFETY: a live resource.
                let d = unsafe { copy.texture.GetDesc() };
                crate::skinstat::read(*resource as usize, &d);
                if d.Flags.0 & 7 == 0 {
                    tracing::trace!(
                        resource = format_args!("{resource:#x}"),
                        ?d,
                        "texture read: a shader reads a texture the title fills"
                    );
                }
            }
        }
        (View::Placed(false, resource, desc), ResourceType::Srv)
            if resource[0] != 1 && crate::mips::is_handle(u64::from(desc[10]) | u64::from(desc[11]) << 32) =>
        {
            steady = Some(Steady::Texture);
        }
        (View::Unordered(resource, _, _), ResourceType::Uav) => {
            #[cfg(feature = "diagnostics")]
            if found == drawstat::OTHER {
                found = drawstat::TEXTURE_UNORDERED;
            }
            #[cfg(feature = "diagnostics")]
            crate::capture::note_target(*resource as This);
            // Its host side: its host copy and a depth texture's twin.
            let side = match kept {
                Some(kept) => &kept.side,
                None => &*asked.insert(crate::descriptor::host::TextureSide::of(view, placed.is_some())),
            };
            #[cfg(feature = "diagnostics")]
            if let Some(copy) = &side.copy {
                drawstat::add(drawstat::TEXTURE_RESOLVED, 1);
                // SAFETY: a live resource.
                let d = unsafe { copy.texture.GetDesc() };
                crate::skinstat::written(*resource as usize, &d);
            }
            if let Some(copy) = &side.copy {
                list.uses(*resource as This, copy, UNORDERED_ACCESS);
                match &side.twin {
                    // Unordered access to a depth texture is its colour
                    // twin's, which holds what the texture does from the
                    // title's barrier into that layout on
                    // (`HostList::twin_in`).
                    Some(twin) => list.holds_twin(twin),
                    None => CAST_USE.with_borrow_mut(|c| c.wrote(*resource)),
                }
            }
        }
        _ => {}
    }
    #[cfg(feature = "diagnostics")]
    drawstat::add(found, 1);
    steady
}

/// A view in a few words (diagnostics builds).
#[cfg(feature = "diagnostics")]
fn describe(view: Option<&View>) -> String {
    let texture = |r: This| {
        crate::resource::host_made(r).map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!("{}x{} f{} flags {:#x} of {r:?}", d.Width, d.Height, d.Format.0, d.Flags.0)
        })
    };
    match view {
        None => "no view".into(),
        // A ray-tracing structure (dimension 11): its location.
        Some(View::Shader(0, Some(d))) if d[1] == 11 => {
            format!("structure at {:#x}", u64::from(d[4]) | u64::from(d[5]) << 32)
        }
        Some(v @ View::Shader(r, _)) => texture(*r as This)
            .unwrap_or_else(|| format!("buffer {:?}", crate::descriptor::host::buffer_range(v))),
        Some(v @ View::Unordered(r, ..)) => match texture(*r as This) {
            Some(t) => format!("uav texture {t}"),
            None => format!(
                "uav resource {r:#x} buffer {:?}",
                crate::descriptor::host::buffer_range(v)
            ),
        },
        Some(View::Placed(u, r, d)) => format!(
            "placed uav={u} dim {} {}x{} f{} layout {:#x} at {:#x}",
            r[0],
            u64::from(r[4]) | u64::from(r[5]) << 32,
            r[6],
            r[8],
            r[11],
            u64::from(d[10]) | u64::from(d[11]) << 32
        ),
        // The first four values, as a colour rectangle's constants are.
        Some(View::Constant(address, size))
            if *size >= 16 && crate::texture::committed(*address as *const u8, 16) =>
        {
            // Read through the kernel, not in place.
            let mut bytes = [0u8; 16];
            crate::host::read_into(*address as *const u8, &mut bytes);
            let v: [f32; 4] = std::array::from_fn(|i| f32::from_le_bytes(bytes[4 * i..4 * i + 4].try_into().unwrap_or_default()));
            format!("Constant({address:#x}, {size}) {v:?}")
        }
        Some(v) => format!("{v:?}").chars().take(60).collect(),
    }
}

/// The console's own primitive topologies.
const TRIANGLE_FAN: u32 = 6;
const RECTANGLES: u32 = 17;
const LINE_LOOP: u32 = 18;
const QUADS: u32 = 19;
const QUAD_STRIP: u32 = 20;

/// What one draw or dispatch does with textures it may also read through
/// a view in another format ([`CAST_USE`]).
struct CastUse {
    written: Vec<usize>,
    /// Diagnostics: those read through such a view, and whether one is
    /// both (counted, `crate::formatviews::both_ways`).
    #[cfg(feature = "diagnostics")]
    read: Vec<usize>,
    #[cfg(feature = "diagnostics")]
    both: bool,
}

impl CastUse {
    fn clear(&mut self) {
        self.written.clear();
        #[cfg(feature = "diagnostics")]
        {
            self.read.clear();
            self.both = false;
        }
    }

    /// The command reads `texture` through a view in another format:
    /// whether it moved it to unordered access already.
    fn read(&mut self, texture: usize) -> bool {
        let written = self.written.contains(&texture);
        #[cfg(feature = "diagnostics")]
        {
            self.read.push(texture);
            self.both |= written;
        }
        written
    }

    /// The command moves `texture` to unordered access.
    fn wrote(&mut self, texture: usize) {
        self.written.push(texture);
        #[cfg(feature = "diagnostics")]
        if !self.read.is_empty() && self.read.contains(&texture) {
            self.both = true;
        }
    }
}

/// Fixed-function state, straight onto the host list.
fn emit_topology(list: &HostList, topology: u32) {
    let host = match topology {
        RECTANGLES => 4,
        TRIANGLE_FAN | LINE_LOOP | QUADS | QUAD_STRIP => {
            once!(topology, "topology: a console topology is drawn as a triangle list");
            4
        }
        t => t,
    };
    // SAFETY: an open list.
    unsafe {
        list.list
            .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY(host as i32))
    };
}

fn f32_array_eq<const N: usize>(a: &[f32; N], b: &[f32; N]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.to_bits() == y.to_bits())
}

fn viewports_eq(a: &[D3D12_VIEWPORT], b: &[D3D12_VIEWPORT]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| {
            x.TopLeftX.to_bits() == y.TopLeftX.to_bits()
                && x.TopLeftY.to_bits() == y.TopLeftY.to_bits()
                && x.Width.to_bits() == y.Width.to_bits()
                && x.Height.to_bits() == y.Height.to_bits()
                && x.MinDepth.to_bits() == y.MinDepth.to_bits()
                && x.MaxDepth.to_bits() == y.MaxDepth.to_bits()
        })
}

fn rects_eq(a: &[RECT], b: &[RECT]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.left == y.left && x.top == y.top && x.right == y.right && x.bottom == y.bottom)
}

pub(crate) fn viewports(list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetViewports(viewports) };
}

pub(crate) fn scissors(list: &HostList, rects: &[RECT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetScissorRects(rects) };
}

pub(crate) fn blend_factor(list: &HostList, factor: Option<&[f32; 4]>) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetBlendFactor(factor) };
}

pub(crate) fn stencil_ref(list: &HostList, reference: u32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || format!("STENCIL REF {reference:#x}"));
    // SAFETY: an open list.
    unsafe { list.list.OMSetStencilRef(reference) };
}

pub(crate) fn depth_bounds(list: &HostList, min: f32, max: f32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        format!("DEPTH BOUNDS {min}..{max}")
    });
    if crate::host::host().is_some_and(|h| h.depth_bounds()) {
        // SAFETY: an open list7 (inherits CommandList1) on a device that supports depth bounds.
        unsafe { list.list7.OMSetDepthBounds(min, max) };
    }
}

#[cfg(test)]
mod heap_pass_tests {
    use super::*;

    #[test]
    fn watch_index_matches_linear_across_tiers_and_edges() {
        let mut idx = WatchIndex::default();
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };

        // Explicit edge cases: 0, 1, touching boundaries, tier boundaries, u64::MAX.
        let edges: [(u64, u64); 10] = [
            (0, 1),
            (0, WATCH_SMALL_MAX),
            (0, WATCH_SMALL_MAX + 1),
            (100, 100),
            (1000, 1000 + WATCH_MED_MAX),
            (1000, 1000 + WATCH_MED_MAX + 1),
            (u64::MAX - 10, u64::MAX),
            (u64::MAX - WATCH_SMALL_MAX, u64::MAX),
            (500, 600),
            (600, 700),
        ];
        for (slot, &w) in edges.iter().enumerate() {
            idx.insert(w, slot as u32);
        }

        // Insert 2,000 random watches across all 3 tiers.
        let mut active: Vec<(u32, (u64, u64))> = Vec::new();
        for slot in 10..2010u32 {
            let base = (next() % 100_000_000) & !0xfff;
            let len = match next() % 3 {
                0 => (next() % WATCH_SMALL_MAX).max(1),
                1 => WATCH_SMALL_MAX + 1 + (next() % (WATCH_MED_MAX - WATCH_SMALL_MAX)),
                _ => WATCH_MED_MAX + 1 + (next() % (8 * 1024 * 1024)),
            };
            let w = (base, base.saturating_add(len));
            idx.insert(w, slot);
            active.push((slot, w));
        }

        // Remove 500 of them to verify removal across tiers.
        for (slot, w) in active.drain(..500) {
            idx.remove(w, slot);
        }

        // Test 100 random multi-interval change sets + edge change sets.
        let edge_changes: Vec<Vec<(u64, u64)>> = vec![
            vec![(0, 0)],
            vec![(0, 1)],
            vec![(100, 100)],
            vec![(599, 600)],
            vec![(600, 601)],
            vec![(u64::MAX - 1, u64::MAX)],
            vec![(u64::MAX, u64::MAX)],
        ];
        for raw in edge_changes {
            let chg = joined(raw);
            let mut fast = Vec::new();
            let mut slow = Vec::new();
            idx.collect_meeting(&chg, &mut fast);
            idx.collect_meeting_linear(&chg, &mut slow);
            fast.sort_unstable();
            fast.dedup();
            slow.sort_unstable();
            slow.dedup();
            assert_eq!(fast, slow, "mismatch on edge change {chg:?}");
        }

        for _ in 0..100 {
            let n = (next() % 12) + 1;
            let mut raw = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let s = (next() % 100_000_000) & !0xfff;
                let l = (next() % (2 * 1024 * 1024)).max(1);
                raw.push((s, s.saturating_add(l)));
            }
            let chg = joined(raw);
            let mut fast = Vec::new();
            let mut slow = Vec::new();
            idx.collect_meeting(&chg, &mut fast);
            idx.collect_meeting_linear(&chg, &mut slow);
            fast.sort_unstable();
            fast.dedup();
            slow.sort_unstable();
            slow.dedup();
            assert_eq!(fast, slow);
        }
    }

    #[test]
    fn watch_slots_transitions_and_dedup() {
        let mut s = WatchSlots::One(7);
        s.insert(7);
        let mut out = Vec::new();
        s.extend_to(&mut out);
        assert_eq!(out, vec![7]);

        s.insert(12);
        s.insert(12);
        s.insert(99);
        out.clear();
        s.extend_to(&mut out);
        out.sort_unstable();
        assert_eq!(out, vec![7, 12, 99]);

        assert!(!s.remove(12));
        assert!(!s.remove(99));
        // Shrunk back to One(7)
        assert!(matches!(s, WatchSlots::One(7)));
        assert!(!s.remove(42));
        assert!(s.remove(7));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plane_pass_that_kept_the_heaps_leaves_them_bound_for_the_next_bind() {
        let Some(host) = crate::host::host() else {
            eprintln!("skip: no D3D12 adapter available");
            return;
        };
        let heap = crate::perf_flags::with_forced(crate::perf_flags::PLANE_MAIN_HEAP, true, || {
            crate::descriptor::host::HostHeap::new(false, 64)
        })
        .expect("a host view heap");
        let ring = heap.plane_ring().expect("plane views in the heap");
        let list = host.new_list().expect("a host list");
        let mut state = State::default();
        state.host_heaps = [7, 9];
        state.host_roots = [2, 3];
        state.host_pipeline = 5;
        list.note_views_bound(Some(ring.clone()));
        state.set_again_with(&list, true);
        assert_eq!(state.host_heaps, [7, 9]);
        assert_eq!((state.host_roots, state.host_pipeline), ([0, 0], 0));
        assert!(list.bound_ring().is_some_and(|bound| std::sync::Arc::ptr_eq(&bound, &ring)));
        state.set_again_with(&list, false);
        assert_eq!(state.host_heaps, [0, 0]);
        assert!(list.bound_ring().is_none());
        unsafe { list.list.Close() }.expect("close");
    }

    /// Valid draws keep the exact products the unchecked code computed:
    /// `rects * 3 * stride` (vertices) and `rects * 6 * stride` (scratch).
    #[test]
    fn rects_scratch_len_keeps_valid_products() {
        for &(rects, stride) in &[
            (0u64, 16u64),
            (1, 16),
            (1, u64::MAX / 6),
            (1_431_655_765, 16),
            (u64::from(u32::MAX) / 3, 2),
            (1_000_000, 1024),
        ] {
            let vertex = rects.checked_mul(3).unwrap().checked_mul(stride).unwrap();
            let scratch = rects.checked_mul(6).unwrap().checked_mul(stride).unwrap();
            assert_eq!(rects_scratch_len(rects, 3, stride), Some(vertex));
            assert_eq!(rects_scratch_len(rects, 6, stride), Some(scratch));
        }
    }

    /// The evidence's inputs: `rects = u32::MAX / 3`, `stride = u32::MAX`.
    /// Pre-fix, `rects * 6 * stride` wrapped to a wrong small u64; the
    /// helper must refuse instead.
    #[test]
    fn rects_scratch_len_refuses_overflow() {
        let rects = u64::from(u32::MAX) / 3;
        let stride = u64::from(u32::MAX);
        assert_eq!(
            rects.checked_mul(6).and_then(|v| v.checked_mul(stride)),
            None,
            "the pre-fix unchecked product must overflow"
        );
        // The pre-fix unchecked `rects * 6 * stride` wraps to this wrong
        // small value: a tiny scratch buffer for a huge draw.
        assert_eq!(rects.wrapping_mul(6).wrapping_mul(stride), 18446744056529682434);
        assert_eq!(rects_scratch_len(rects, 6, stride), None);
        // The vertex product `rects * 3 * stride` does not overflow here
        // (it wraps only past u64::MAX at the scratch factor 6); the
        // helper keeps it exact.
        assert_eq!(
            rects_scratch_len(rects, 3, stride),
            Some(rects.wrapping_mul(3).wrapping_mul(stride))
        );
    }

    /// A scratch product that fits u64 but not u32 (the reviewer's case:
    /// `rects = 699_050`, `stride = 2_048`) must be refused by the u32 cap
    /// before `list.scratch`: `SizeInBytes` is u32, so an unchecked
    /// `scratch_len as u32` would truncate the view.
    #[test]
    fn rects_scratch_len_refuses_u32_narrowing() {
        let rects = 699_050u64;
        let stride = 2_048u64;
        let vertex = rects_scratch_len(rects, 3, stride).unwrap();
        let scratch = rects_scratch_len(rects, 6, stride).unwrap();
        // The vertex span fits u32 (the source limit), so only the scratch
        // cap catches this shape.
        assert!(vertex <= u64::from(u32::MAX));
        assert_eq!(vertex, 4_294_963_200);
        // The scratch product fits u64 but not u32: the pre-cap code would
        // truncate `scratch as u32` in `SizeInBytes`.
        assert!(scratch > u64::from(u32::MAX));
        assert_eq!(scratch, 8_589_926_400);
        assert_ne!(u64::from(scratch as u32), scratch, "the truncation is lossy");
        // The guard's condition refuses this draw.
        assert!(scratch > u64::from(u32::MAX));
    }

    #[test]
    fn forgetting_a_heap_drops_only_that_heaps_picks() {
        let (gone, kept) = (usize::MAX - 1, usize::MAX - 2);
        {
            let mut guard = HEAP_PICKS.lock().unwrap_or_else(|e| e.into_inner());
            let picks = guard.get_or_insert_with(Default::default);
            picks.insert(gone, Picks::default());
            picks.insert(kept, Picks::default());
        }

        forget_heap_at(gone);

        let guard = HEAP_PICKS.lock().unwrap_or_else(|e| e.into_inner());
        let picks = guard.as_ref().expect("the cache is made");
        assert!(!picks.contains_key(&gone), "the destroyed heap's picks must go");
        assert!(picks.contains_key(&kept), "another heap's picks must stay");
        drop(guard);
        forget_heap_at(kept);
    }

    #[test]
    fn constant_span_finds_minimal_changed_word_range() {
        let a = [1, 2, 3, 4, 5, 6];
        let b = [1, 7, 3, 8, 5, 6];
        assert_eq!(constant_span(None, &a), 0..6);
        assert_eq!(constant_span(Some(&a[..3]), &a), 0..6);
        assert_eq!(constant_span(Some(&a), &a), 0..0);
        assert_eq!(constant_span(Some(&a), &b), 1..4);

        let mut seed = 23u64;
        for len in 1..=32 {
            let mut old = vec![0u32; len];
            for i in 0..200 {
                let mut new = old.clone();
                for _ in 0..i % 7 {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    new[(seed >> 32) as usize % len] = seed as u32;
                }
                let r = constant_span((i % 11 != 0).then_some(old.as_slice()), &new);
                if i % 11 == 0 {
                    assert_eq!(r, 0..len);
                }
                old[r.clone()].copy_from_slice(&new[r]);
                assert_eq!(old, new);
            }
        }
    }

    #[test]
    fn host_input_views_match_and_clear() {
        let v0 = D3D12_VERTEX_BUFFER_VIEW { BufferLocation: 0x1000, SizeInBytes: 64, StrideInBytes: 16 };
        let v1 = D3D12_VERTEX_BUFFER_VIEW { BufferLocation: 0x2000, SizeInBytes: 128, StrideInBytes: 32 };
        let ib0 = D3D12_INDEX_BUFFER_VIEW {
            BufferLocation: 0x3000,
            SizeInBytes: 256,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16_UINT,
        };
        let mut bound = HostInputViews::default();
        assert!(!vertex_views_match(&bound.vertex, bound.vertex_count, &[v0]));
        assert!(!index_view_match(bound.index, ib0));
        bound.vertex[0] = v0;
        bound.vertex[1] = v1;
        bound.vertex_count = 2;
        bound.index = Some(ib0);
        assert!(vertex_views_match(&bound.vertex, bound.vertex_count, &[v0]));
        assert!(vertex_views_match(&bound.vertex, bound.vertex_count, &[v0, v1]));
        assert!(!vertex_views_match(&bound.vertex, bound.vertex_count, &[v1, v0]));
        assert!(index_view_match(bound.index, ib0));
        bound.clear();
        assert_eq!(bound.vertex_count, 0);
        assert!(bound.index.is_none());
    }
}

#[cfg(test)]
mod table_word_tests {
    use super::{
        PACKED_SHIFT_MASK, PACKED_SLOT_MASK, has_packed_shift, pack_shift_into_word, should_strip_packed_shifts,
        strip_table_word_shift, strip_table_words_shifts, table_word_slot,
    };

    #[test]
    fn pack_table_word_packs_raw_shifts_and_preserves_heap_words() {
        let slot = 0x000A_BCDE;

        // Raw buffer view shifts {0, 4, 8, 12} pack into bits 29..30 (the packed-shift ABI).
        assert_eq!(pack_shift_into_word(slot, 0), slot);
        assert_eq!(pack_shift_into_word(slot, 4), slot | (1 << 29));
        assert_eq!(pack_shift_into_word(slot, 8), slot | (2 << 29));
        assert_eq!(pack_shift_into_word(slot, 12), slot | (3 << 29));

        for shift in [0u32, 4, 8, 12] {
            let packed = pack_shift_into_word(slot, shift);
            assert_eq!(packed & larp_shader::emit::BYTES_IN_HEAP, 0);
            assert_eq!(packed & !PACKED_SHIFT_MASK & !PACKED_SLOT_MASK, 0);
            assert_eq!(table_word_slot(packed), slot);
            assert_eq!(((packed & PACKED_SHIFT_MASK) >> 29) << 2, shift);
            // Idempotent when re-packed with the same shift.
            assert_eq!(pack_shift_into_word(packed, shift), packed);
        }

        // Never pack RTAS SHIFT_STRUCTURE (0x80), shifts > 12, or unaligned shifts.
        for shift in [1u32, 2, 3, 5, 6, 7, 9, 10, 11, 13, 16, 20, larp_shader::emit::SHIFT_STRUCTURE, 255, 260] {
            let packed = pack_shift_into_word(slot, shift);
            assert_eq!(packed, slot, "unexpected shift bits packed for shift {shift}");
            assert_eq!(packed & PACKED_SHIFT_MASK, 0);
            assert_eq!(table_word_slot(packed), slot);
        }

        // BYTES_IN_HEAP / CONSTANTS_IN_HEAP words must NEVER be altered, even when bits 28..29 are set in units.
        let heap_word = larp_shader::emit::BYTES_IN_HEAP | 0x3234_5678;
        assert_eq!(pack_shift_into_word(heap_word, 0), heap_word);
        assert_eq!(pack_shift_into_word(heap_word, 4), heap_word);
        assert_eq!(pack_shift_into_word(heap_word, 8), heap_word);
        assert_eq!(pack_shift_into_word(heap_word, 12), heap_word);
        assert_eq!(strip_table_word_shift(heap_word), heap_word);

        // Replacement-shader stripping clears bits 28..29 on slots only, leaving BYTES_IN_HEAP intact.
        let mut table = vec![
            pack_shift_into_word(123, 0),
            pack_shift_into_word(456, 4),
            pack_shift_into_word(789, 8),
            pack_shift_into_word(999_999, 12),
            heap_word,
        ];
        assert!(has_packed_shift(&table));
        strip_table_words_shifts(&mut table);
        assert!(!has_packed_shift(&table));
        assert_eq!(table, vec![123, 456, 789, 999_999, heap_word]);
        assert_eq!(table[3] & PACKED_SLOT_MASK, 999_999);

        // A table containing only shift-0 slots and BYTES_IN_HEAP words reports no packed shifts.
        assert!(!has_packed_shift(&[0, 123, 999_999, heap_word]));

        // Shaders with packed_shifts=true (translated or packed_shifts.txt replacements) keep
        // packed shifts intact; legacy replacements (packed_shifts=false) strip them.
        let packed_table = [pack_shift_into_word(456, 4), heap_word];
        assert!(!should_strip_packed_shifts(true, &packed_table));
        assert!(should_strip_packed_shifts(false, &packed_table));
        assert!(!should_strip_packed_shifts(false, &[0, 123, heap_word]));
    }
}


#[cfg(test)]
mod stand_snapshot_tests {
    use super::*;

    #[test]
    #[ignore = "requires D3D12 and initializes process-wide GPU capabilities"]
    fn random_tables_build_the_same_words_from_coherent_snapshots() {
        let required = std::env::var("LARP_REQUIRE_STAND_TEST_GPU").as_deref() == Ok("1");
        if required {
            larp_core::logging::init();
        }
        let Some(gpu) = crate::host::host() else {
            assert!(!required, "stand parity test requires a D3D12 host device");
            eprintln!("stand parity test skipped: no D3D12 host device");
            return;
        };
        let list = gpu.new_list().expect("host command list");
        let host = crate::descriptor::host::HostHeap::new(false, 32).expect("host view heap");
        #[repr(align(32))]
        struct Records([[u32; 8]; 32]);
        let mut slots = Records([[0; 8]; 32]);
        let table = (&raw mut slots.0) as u64;
        let mut heap = crate::descriptor::test_view_heap();
        heap.start = table;
        let mut state = State::default();
        let mut rng = 0x81cb_01c3_89cf_22a1u64;
        let mut layout = [0u32; 38];
        let mut null_seen = false;
        let mut cbv_seen = false;

        for i in 0..48 {
            let count = if i == 0 { 32 } else { 1 + (rng >> 32) as usize % 32 };
            layout[2] = count as u32 | (count as u32) << 24;
            for k in 0..count {
                rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
                let entry = (rng >> 32) as usize % count;
                layout[6 + k] = (entry as u32) << 16;
                if rng & 2 != 0 {
                    crate::descriptor::create_cbv(std::ptr::null_mut(), &[0, 0, 0, 0], table + 32 * k as u64);
                } else {
                    slots.0[k] = [0; 8];
                }
            }
            let layout_addr = layout.as_ptr() as u64;
            let stand = |state: &mut State, built: &mut Built, enabled| {
                state.stand(
                    &list, &host, &heap, (&*heap as *const _) as usize, false,
                    (table, 0, Described::Transient(layout_addr)),
                    Counts::default(), Reads { named: &[], bits: &[], picks: &[], writes: Default::default() },
                    0, &[], 0, false, built, enabled,
                ).expect("built table");
            };
            let mut legacy = Built::default();
            stand(&mut state, &mut legacy, false);

            let mut snapshot = Built::default();
            if i == 0 {
                // Hold a partial record on the first walked stripe until the
                // snapshot reader hits its backoff. Restore the published record.
                let first = (layout[6] >> 16) as usize;
                let handle = table + first as u64 * 32;
                let complete = slots.0[first];
                let writer = crate::descriptor::writing(handle);
                slots.0[first][0] ^= u32::MAX;
                std::thread::scope(|scope| {
                    let stats = crate::descriptor::read_record_backoffs();
                    scope.spawn(move || {
                        let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
                        while crate::descriptor::read_record_backoffs() == stats
                            && std::time::Instant::now() < until
                        {
                            std::thread::yield_now();
                        }
                        let stalled = std::time::Instant::now() < until;
                        // SAFETY: the caller blocked on this stripe before reading the slot.
                        unsafe { crate::descriptor::store_words(handle, complete) };
                        drop(writer);
                        assert!(stalled, "snapshot reader did not observe the writer");
                    });
                    stand(&mut state, &mut snapshot, true);
                });
            } else {
                stand(&mut state, &mut snapshot, true);
            }
            assert_eq!(snapshot.words, legacy.words);
            assert_eq!(snapshot.records, legacy.records);
            assert_eq!(snapshot.at, legacy.at);
            null_seen |= snapshot.words.contains(&host.title_null());
            cbv_seen |= snapshot.words.iter().any(|&word| word != host.title_null());
        }
        assert!(null_seen && cbv_seen);
        list.close();
        list.release();
    }
}

#[cfg(test)]
static INDIRECT_SPLIT_DISPATCHES: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
fn take_indirect_split_dispatches() -> u64 {
    INDIRECT_SPLIT_DISPATCHES.swap(0, std::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
#[path = "descriptor/table_memo_tests.rs"]
mod table_memo_tests;
