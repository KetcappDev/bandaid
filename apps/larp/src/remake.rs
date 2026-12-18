//! `LARP_REMAKE=1` (off by default): the title's rendering layer remade as ours, function by function.
//! The engine leaves what it wants drawn in its graphics context (state, slot pointers, "what changed" masks);
//! the functions that consume the context are replaced whole by the functions here, written from the
//! originals' behaviour, and the originals do not run.
//!
//! Remade so far: the three draw routines (`draw_indirect_a(context, item, offset)`, the mesh draw
//! `(context, count)`, the indirect draw at an address `(context, address)`), the flush of bindings
//! `(context, mask)` and the flush of state `(context, mask)`. A flush of state whose mask names render targets,
//! depth bounds, scissors or viewports, or that finds another shading rate, is still handed to the title's
//! function whole (counted): those parts are not ported yet. Also remade: the compute flush on the context's main
//! list `(context)` and the indirect compute dispatch `(context, item, offset)`.
//!
//! Each was written from the disassembly of the title's function.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

/// A count of this module, bumped on the recording threads: each thread keeps its own and adds it to the shared
/// one each time its own passes a multiple of 4,096 (one counter bumped by eight threads at every draw has each
/// of them fetch its line from the core that wrote it last, which costs the flushes more than their work). [`Count::fetch_add`] gives the calling thread's count
/// before the bump, [`Count::load`] the shared count as last added to.
struct Count {
    all: AtomicU64,
    id: usize,
}

const COUNTS: usize = 96;

thread_local! {
    /// The thread's counts: its own total, and what of it the shared count has not got yet.
    static MINE: [std::cell::Cell<(u64, u64)>; COUNTS] = const { [const { std::cell::Cell::new((0, 0)) }; COUNTS] };
}

const fn counts<const K: usize>(base: usize) -> [Count; K] {
    let mut out = [const { Count { all: AtomicU64::new(0), id: 0 } }; K];
    let mut i = 0;
    while i < K {
        out[i].id = base + i;
        i += 1;
    }
    out
}

impl Count {
    #[inline(always)]
    fn fetch_add(&self, by: u64, _: std::sync::atomic::Ordering) -> u64 {
        MINE.with(|mine| {
            let (total, owed) = mine[self.id].get();
            let now = total + by;
            if now >> 12 != total >> 12 {
                self.all.fetch_add(owed + by, Relaxed);
                mine[self.id].set((now, 0));
            } else {
                mine[self.id].set((now, owed + by));
            }
            total
        })
    }

    #[inline(always)]
    fn load(&self, _: std::sync::atomic::Ordering) -> u64 {
        self.all.load(Relaxed)
    }
}

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_REMAKE").is_ok_and(|v| v.trim() == "1"))
}

/// `LARP_REMAKE_FILL=1` (with `LARP_REMAKE=1`; off by default): our flushes fill their tables with [`fill`], ours,
/// in place of the title's fill. `check`: after each of ours the title's fill fills a second copy, the two are
/// compared entry by entry and the first differences are said. 0 off, 1 on, 2 check.
fn fill_mode() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LARP_REMAKE_FILL").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("check") => 2,
        _ => 0,
    })
}

/// `LARP_REMAKE_BIND=1` (with `LARP_REMAKE=1`; off by default): the title's slot binders for a buffer placed in
/// memory are ours ([`bind_buffer`]), and the view goes to our layer directly, not through the device's method.
/// `check`: what the direct entry keeps is compared with the general path's at every call. 0 off, 1 on, 2 check.
fn bind_mode() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LARP_REMAKE_BIND").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("check") => 2,
        _ => 0,
    })
}

/// In place of the title's slot binder `(binding block, slot * 4 + table, address, size, stride, format)` for a
/// buffer placed in memory (`views`, `mask`: where below the block its class of view objects and the context's
/// pending mask lie): the slot's own view object (`block + 1FA20h + 32 * slot`) becomes the slot's view; the
/// buffer's two descriptions are built as the title builds them (elements `size / stride`, or with no stride
/// `size` over the format's bytes, one for a format under 8 bits; raw with no stride and format 27h; the address
/// moved when it lies in the engine's moved range) and the view is recorded at the object's record
/// (`[object + 18h]`); the table's bit (`slot & 3`) is set in the pending mask.
/// Written from the title's `+0x4d9dce0` and `+0x4e32500`.
#[inline(always)]
unsafe fn bind_buffer(views: u64, mask: u64, block: u64, slot: u32, address: u64, size: u64, stride: u64, format: u8) {
    let Some(layer) = LAYER.get() else { return };
    // SAFETY: by the caller: the title's binding block on the thread that records into it.
    unsafe {
        let index = u64::from(slot as u16 >> 2);
        forget_first(block, index);
        let object = buffer_view(layer, block, index, address, size, stride, format);
        wr(block - views + 8 * index, object);
        wr(block - mask, rd::<u64>(block - mask) | 1 << (slot & 3));
    }
}

/// The view of a buffer placed in memory, recorded at the record of slot `index`'s own view object of `block`,
/// as the title's binder and its maker of a pending slot's view do it; the object.
#[inline(always)]
unsafe fn buffer_view(layer: &Layer, block: u64, index: u64, address: u64, size: u64, stride: u64, format: u8) -> u64 {
    // SAFETY: by the caller.
    unsafe {
        let object = block + 0x1_FA20 + 32 * index;
        // `LARP_REMAKE_ADDRESS`: bytes of the fed heap are recorded by their address, with no description.
        let by_address = address_mode();
        let mut theirs = None;
        if by_address != 0 && stride >> 32 == 0 && (stride != 0 || format == 0x27) {
            let [from, len, to]: [u64; 3] = rd(layer.moved as u64);
            let moved = if from <= address && address < from.wrapping_add(len) { address - from + to } else { address };
            let handle: u64 = rd(object + 0x18);
            if by_address == 1 {
                if larp_hle::flushcount::placed_bytes(handle, moved, size, stride as u32, format) {
                    return object;
                }
            } else if handle != 0 {
                // Checked: ours into a copy of the record's place, compared below with what the descriptions give.
                let was: [u64; 4] = rd(handle);
                if larp_hle::flushcount::placed_bytes(handle, moved, size, stride as u32, format) {
                    theirs = Some(rd::<[u64; 4]>(handle));
                }
                wr(handle, was);
            }
        }
        let bits: extern "system" fn(u32) -> u32 = std::mem::transmute(layer.format_bits);
        let elements = if stride != 0 {
            size / stride
        } else {
            match bits(u32::from(format)) {
                b if b < 8 => 1,
                b => size / u64::from(b >> 3),
            }
        } as u32;
        let [from, len, to]: [u64; 3] = rd(layer.moved as u64);
        let address = if from <= address && address < from.wrapping_add(len) { address - from + to } else { address };
        let element: extern "system" fn(u32) -> u32 = std::mem::transmute(layer.format_element);
        let pair: [u32; 2] = rd(layer.format_pair as u64);
        let resource: [u32; 14] = [1, 0, 0, 0, size as u32, (size >> 32) as u32, 1, 0x1_0001, pair[0], pair[1], pair[0], pair[1], 0, 0];
        let desc: [u32; 16] = [
            u32::from(format),
            1,
            0x1688,
            0,
            0,
            0,
            elements,
            stride as u32,
            u32::from(stride == 0 && format == 0x27),
            0,
            address as u32,
            (address >> 32) as u32,
            element(u32::from(format)),
            0,
            0,
            0,
        ];
        larp_hle::flushcount::placed_buffer(&resource, &desc, rd(object + 0x18), size, stride as u32, format, bind_mode() == 2);
        if let Some(ours) = theirs {
            let written: [u64; 4] = rd(rd::<u64>(object + 0x18));
            let n = ADDRESSED[0].fetch_add(1, Relaxed) + 1;
            if n.is_multiple_of(1 << 20) {
                tracing::info!("bandaid remake (LARP_REMAKE_ADDRESS=check): {} records written both ways, {} differed", n, ADDRESSED[1].load(Relaxed));
            }
            if ours != written && ADDRESSED[1].fetch_add(1, Relaxed) < 8 {
                tracing::error!(size, stride, format, "LARP_REMAKE_ADDRESS=check: the record written by the address {ours:x?} is not the one the descriptions give {written:x?}");
            }
        }
        object
    }
}

/// `LARP_REMAKE_ADDRESS` (with `LARP_REMAKE=1` and `LARP_REMAKE_BIND`; off by default): `1`, a buffer the binder
/// or the maker of a pending slot's view places whose bytes lie in the fed heap is recorded by its address alone
/// (`larp_gpu`'s `placed_bytes`): no resource and view description is built and none is read back. `check`: both
/// ways, the two records compared.
fn address_mode() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LARP_REMAKE_ADDRESS").as_deref().map(str::trim) {
        Ok("1") if bind_mode() != 0 => 1,
        Ok("check") if bind_mode() != 0 => 2,
        _ => 0,
    })
}

/// `LARP_REMAKE_ADDRESS=check`: records written both ways, and those that differed.
static ADDRESSED: [Count; 2] = counts(0);

/// Views of pending slots made by [`make_pending`].
static MADE: Count = Count { all: AtomicU64::new(0), id: 74 };

/// In place of the title's maker of a pending slot's view in the graphics fill
/// `(context, slot, data, size) -> view object` (`+0x4d9f1f0`): the slot's pending bytes are copied to memory of
/// the frame's ring (16-aligned), the slot's tracked memory becomes that, and a raw view of it (format 27h, no
/// stride) is recorded at the slot's own view object, as the binder records a buffer.
unsafe fn make_pending(layer: &Layer, ctx: u64, slot: u64, data: u64, size: u64) -> u64 {
    // SAFETY: by the caller: the fill's context, a slot with `size` pending bytes at `data`.
    unsafe {
        let memory: extern "system" fn(u64, u32, u32) -> u64 = std::mem::transmute(layer.ring_memory);
        let to = memory(ctx, size as u32, 0x10);
        std::ptr::copy_nonoverlapping(data as *const u8, to as *mut u8, size as usize);
        let track: extern "system" fn(u64, u64, u64, u32) -> u64 = std::mem::transmute(layer.track_slot);
        track(ctx, slot, to, 0);
        MADE.fetch_add(1, Relaxed);
        forget_first(ctx + BLOCK, slot);
        buffer_view(layer, ctx + BLOCK, slot, to, size, 0, 0x27)
    }
}

/// [`bind_buffer`] for the graphics block and for the compute list's block; a stride past 32 bits goes to the
/// title's own.
extern "system" fn bind_buffer_graphics(block: u64, slot: u32, address: u64, size: u64, stride: u64, format: u8) -> u64 {
    if stride >> 32 != 0 {
        // SAFETY: the title's function as it was, with its arguments.
        let was: extern "system" fn(u64, u32, u64, u64, u64, u8) -> u64 = unsafe { std::mem::transmute(WAS[WAS_BIND].load(Relaxed)) };
        forget_first(block, u64::from(slot as u16 >> 2));
        return was(block, slot, address, size, stride, format);
    }
    // SAFETY: the title's binding block on the thread that records into it.
    unsafe { bind_buffer(0x1_2740, 0x1_2760, block, slot, address, size, stride, format) };
    0
}
extern "system" fn bind_buffer_compute(block: u64, slot: u32, address: u64, size: u64, stride: u64, format: u8) -> u64 {
    if stride >> 32 != 0 {
        // SAFETY: the title's function as it was, with its arguments.
        let was: extern "system" fn(u64, u32, u64, u64, u64, u8) -> u64 = unsafe { std::mem::transmute(WAS[WAS_BIND + 1].load(Relaxed)) };
        forget_first(block, u64::from(slot as u16 >> 2));
        return was(block, slot, address, size, stride, format);
    }
    // SAFETY: the title's binding block on the thread that records into it.
    unsafe { bind_buffer(0x1_22C0, 0x1_22E0, block, slot, address, size, stride, format) };
    0
}

/// `LARP_REMAKE_DIRECT=1` (with `LARP_REMAKE=1`; off by default): our flushes hand a flush's tables, root views and
/// constants to the list's state in one run under one lock (`larp_gpu::list::direct`), not by a method of the
/// list for each.
fn direct() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_REMAKE_DIRECT").is_ok_and(|v| v.trim() == "1"))
}

// ---------------------------------------------------------------------------------------------------------
// The draws of a draw-list walk sent in pipeline order.

/// `LARP_REMAKE_QUEUE=1` (with `LARP_REMAKE=1`; off by default): inside a walk of a view's draw list
/// (`+0x4ff4760`) the mesh draws of our draw routines are held back, each with the whole state its flush would
/// have sent (read from the context once the flush has run with its sends left out), and go to the list in the
/// order of their pipelines: the console sets a pipeline for a few words and the title draws entity by entity,
/// so it changes pipeline at nearly every draw; a PC renderer sorts. Held are only draws whose pipeline gives
/// the same picture in any order (`larp_hle::gpu_direct::order_free`: depth tested and written, nothing
/// blended); any other draw, any other call on the list (the layer's entries call [`queue_break`]), a compute
/// flush, a flush the title's own function does and the walk's end send the held draws first.
fn queue_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| on() && std::env::var("LARP_REMAKE_QUEUE").is_ok_and(|v| v.trim() == "1"))
}

/// Draws held; draws sent as they came (their pipeline's picture goes by the order, or is not made yet); times
/// the held draws were sent; pipelines sent with them; of those times, by a call on the list; tables sent;
/// the title's pipeline sets for the same draws.
static QUEUED: [Count; 7] = counts(17);
/// The list entries that sent held draws, with how often.
static QUEUE_BREAKS: std::sync::Mutex<Vec<(&'static str, u64)>> = std::sync::Mutex::new(Vec::new());

/// One held draw: the pipeline's state object, the layout set, topology, stencil reference, quad mask, blend
/// factor as the context has them sent; the four tables (root parameter or FFh, handle, the layout of its fill
/// or 0, the count of binds of that table so far); its root views in [`Queue::views`] (start, first shader view
/// parameter, their count, first unordered parameter, their count); its constants in [`Queue::words`] (start,
/// root parameter, dwords); the draw (list method, arguments).
#[derive(Clone, Copy)]
struct Held {
    state: u64,
    set: u64,
    topology: u8,
    stencil: u32,
    quad: u64,
    blend: [u64; 2],
    tables: [(u32, u64, u64, u32); 4],
    views: (u32, u8, u8, u8, u8),
    words: (u32, u8, u8),
    call: (u64, [u64; 6]),
}

/// A thread's held draws. `depth`: inside so many walks. `notes`, `serials`: per table, the handle and layout of
/// its last bind and the count of its binds. `host`: the state the list was last given by us (none: not known),
/// with its views and constants.
#[derive(Default)]
struct Queue {
    depth: u32,
    list: u64,
    held: Vec<Held>,
    views: Vec<u64>,
    words: Vec<u32>,
    notes: [(u64, u64); 4],
    serials: [u32; 4],
    host: Option<Held>,
    host_views: Vec<u64>,
    host_words: Vec<u32>,
    firsts: Vec<u64>,
    order: Vec<(u32, u32)>,
}

thread_local! {
    static QUEUE: std::cell::RefCell<Queue> = std::cell::RefCell::new(Queue::default());
    /// The flush running now leaves its sends out: its draw is taken from the context afterwards.
    static CAP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// [`before_draw`] for a draw routine whose draws can be held: true when the flush left its sends out and the
/// draw is to be given to [`queue_draw`].
#[inline(always)]
unsafe fn before_draw_held(layer: &Layer, ctx: u64) -> bool {
    if !queue_on() {
        // SAFETY: by the caller.
        unsafe { before_draw(layer, ctx) };
        return false;
    }
    let prev = CAP.replace(QUEUE.with_borrow(|q| q.depth != 0));
    // SAFETY: by the caller.
    unsafe { before_draw(layer, ctx) };
    CAP.replace(prev)
}

/// A bind of table `k` by a flush that leaves its sends out.
fn queue_note(k: usize, handle: u64, layout: u64) {
    QUEUE.with_borrow_mut(|q| {
        q.serials[k] = q.serials[k].wrapping_add(1);
        if layout != 0 || q.notes[k].0 != handle {
            q.notes[k] = (handle, layout);
        }
    });
}

/// Something is about to be sent to the list past the queue (a flush that sends, a compute flush): held draws
/// go first, and what the list has is no longer known.
fn queue_stale() {
    if !queue_on() {
        return;
    }
    let held = QUEUE.with_borrow_mut(|q| {
        if q.depth == 0 {
            return false;
        }
        q.host = None;
        !q.held.is_empty()
    });
    if held {
        // SAFETY: on the thread that records into the queue's list.
        unsafe { queue_flush() };
        QUEUE.with_borrow_mut(|q| q.host = None);
    }
}

/// The flush running now sends after all (the title's own function does it, or buffers of vertices go with it).
fn queue_immediate() {
    CAP.set(false);
    queue_stale();
}

/// The layer's call when a list entry comes while the thread holds draws.
fn queue_break(name: &'static str) {
    QUEUED[4].fetch_add(1, Relaxed);
    if let Ok(mut names) = QUEUE_BREAKS.lock() {
        match names.iter_mut().find(|n| n.0 == name) {
            Some(n) => n.1 += 1,
            None => names.push((name, 1)),
        }
    }
    // SAFETY: on the thread that records into the queue's list, inside one of its entries before it did anything.
    unsafe { queue_flush() };
}

/// A draw whose flush left its sends out: its state is read from the context, and it is held, or (a pipeline
/// whose picture goes by the order) sent now behind the held ones.
unsafe fn queue_draw(layer: &Layer, ctx: u64, slot: u64, arguments: [u64; 6]) {
    // SAFETY: by the caller: the title's context on the thread that records into it, after its flush.
    unsafe {
        let state: u64 = rd(ctx + PIPELINE_STATE);
        let list = list_of(layer, ctx);
        let set: u64 = rd(ctx + LAYOUT_SET);
        if QUEUE.with_borrow(|q| q.list != list && !q.held.is_empty()) {
            queue_flush();
        }
        let free = larp_hle::gpu_direct::order_free(state);
        if !free && QUEUE.with_borrow(|q| !q.held.is_empty()) {
            queue_flush();
        }
        QUEUE.with_borrow_mut(|q| {
            if q.list != list {
                q.list = list;
                q.host = None;
            }
            let mut tables = [(0xFFu32, 0u64, 0u64, 0u32); 4];
            for (k, t) in tables.iter_mut().enumerate() {
                let param = rd::<u8>(set + SET_PARAMS + k as u64);
                let bound: u64 = rd(ctx + TABLES_BOUND + 8 * k as u64);
                if param != 0xFF && bound != 0 {
                    *t = (u32::from(param), bound, if q.notes[k].0 == bound { q.notes[k].1 } else { 0 }, q.serials[k]);
                }
            }
            let (srvs, uavs) = (rd::<u8>(set + SET_SRVS + 1), rd::<u8>(set + SET_UAVS + 1));
            let views = (q.views.len() as u32, rd::<u8>(set + SET_SRVS), srvs, rd::<u8>(set + SET_UAVS), uavs);
            for i in 0..u64::from(srvs) {
                q.views.push(rd(ctx + ROOT_SRVS + 8 * i));
            }
            for i in 0..u64::from(uavs) {
                q.views.push(rd(ctx + ROOT_UAVS + 8 * i));
            }
            let count = rd::<u8>(set + SET_CONSTANTS + 1);
            let words = (q.words.len() as u32, rd::<u8>(set + SET_CONSTANTS), count);
            q.words.extend_from_slice(std::slice::from_raw_parts((ctx + CONSTANTS) as *const u32, usize::from(count)));
            q.held.push(Held {
                state,
                set,
                topology: rd(ctx + TOPOLOGY + SENT),
                stencil: rd(ctx + STENCIL_REF + SENT),
                quad: rd(ctx + QUAD_MASK + SENT),
                blend: rd(ctx + BLEND_FACTOR + SENT),
                tables,
                views,
                words,
                call: (slot, arguments),
            });
        });
        if free {
            let n = QUEUED[0].fetch_add(1, Relaxed) + 1;
            larp_hle::listhold::hold(true);
            if n.is_multiple_of(1 << 19) {
                let v: Vec<u64> = QUEUED.iter().map(|c| c.load(Relaxed)).collect();
                let mut names = QUEUE_BREAKS.lock().map(|n| n.clone()).unwrap_or_default();
                names.sort_by_key(|n| std::cmp::Reverse(n.1));
                tracing::info!(
                    "bandaid remake (LARP_REMAKE_QUEUE=1): {} draws held, {} sent as they came; held draws sent {} times ({} by a call on the list: {:?}); {} pipelines and {} tables sent with them",
                    v[0],
                    v[1],
                    v[2],
                    v[4],
                    &names[..names.len().min(8)],
                    v[3],
                    v[5]
                );
            }
        } else {
            QUEUED[1].fetch_add(1, Relaxed);
            queue_flush();
        }
    }
}

/// The held draws go to the list in the order of their pipelines (a pipeline's draws in the order they came;
/// the pipelines in the order of their first draw), then the list is given the state of the draw that came
/// last, which is the state the title's context takes it to have.
unsafe fn queue_flush() {
    larp_hle::listhold::hold(false);
    // (Held across the sends: they are list entries, none of which comes back here with nothing held.)
    QUEUE.with_borrow_mut(|q| {
        let n = q.held.len();
        if n == 0 {
            return;
        }
        QUEUED[2].fetch_add(1, Relaxed);
        if n == 1 {
            // SAFETY: by the caller.
            unsafe { queue_send(q, 0, true) };
        } else {
            let mut order = std::mem::take(&mut q.order);
            let mut firsts = std::mem::take(&mut q.firsts);
            order.clear();
            firsts.clear();
            for i in 0..n {
                let state = q.held[i].state;
                // (A stretch has few pipelines: looked for in the ones met so far, the latest first.)
                let k = match firsts.iter().rposition(|&f| f == state) {
                    Some(k) => k,
                    None => {
                        firsts.push(state);
                        firsts.len() - 1
                    }
                };
                order.push((k as u32, i as u32));
            }
            if firsts.len() != n {
                order.sort_unstable();
            }
            for &(_, i) in &order {
                // SAFETY: by the caller.
                unsafe { queue_send(q, i as usize, true) };
            }
            if order[n - 1].1 as usize != n - 1 {
                // SAFETY: by the caller.
                unsafe { queue_send(q, n - 1, false) };
            }
            q.order = order;
            q.firsts = firsts;
        }
        q.held.clear();
        q.views.clear();
        q.words.clear();
    });
}

/// Held draw `i`'s state to the list where it differs from what the list has, then (`draw`) its draw.
unsafe fn queue_send(q: &mut Queue, i: usize, draw: bool) {
    let r = q.held[i];
    let list = q.list;
    let host = q.host;
    // SAFETY: by the caller: the queue's list on its thread; the arguments as our flushes send them.
    unsafe {
        if host.is_none_or(|h| h.topology != r.topology) {
            let send: extern "system" fn(u64, u32) = std::mem::transmute(method(list, 0xA0));
            send(list, if r.topology == 6 || r.topology == 0x13 { 4 } else { u32::from(r.topology) });
        }
        // (A pipeline set takes the quad mask off: one is set again where the draw has none and the list one.)
        let mut quad = host.map_or(0, |h| h.quad);
        if host.is_none_or(|h| h.state != r.state) || (r.quad == u64::MAX && quad != u64::MAX) {
            QUEUED[3].fetch_add(1, Relaxed);
            let send: extern "system" fn(u64, u64) = std::mem::transmute(method(list, 0xC8));
            send(list, r.state);
            quad = u64::MAX;
        }
        if host.is_none_or(|h| h.stencil != r.stencil) {
            let send: extern "system" fn(u64, u32) = std::mem::transmute(method(list, 0xC0));
            send(list, r.stencil);
        }
        if r.quad != quad {
            let send: extern "system" fn(u64, u64) = std::mem::transmute(method(list, 0x470));
            send(list, r.quad);
        }
        if host.is_none_or(|h| h.blend != r.blend) {
            let send: extern "system" fn(u64, *const [u64; 2]) = std::mem::transmute(method(list, 0xB8));
            send(list, &r.blend);
        }
        let same = host.filter(|h| h.set == r.set);
        let at = r.views.0 as usize;
        let (srvs, uavs) = (usize::from(r.views.2), usize::from(r.views.4));
        let views = &q.views[at..at + srvs + uavs];
        let words = &q.words[r.words.0 as usize..r.words.0 as usize + usize::from(r.words.2)];
        let view_same = |n: usize| same.is_some() && q.host_views.get(n) == Some(&views[n]);
        let words_same = same.is_some() && q.host_words[..] == *words;
        let mut run = if direct() { larp_hle::gpu_direct::run(list) } else { None };
        for (k, &(param, handle, layout, serial)) in r.tables.iter().enumerate() {
            if param == 0xFF || same.is_some_and(|h| h.tables[k].1 == handle && h.tables[k].3 == serial) {
                continue;
            }
            QUEUED[5].fetch_add(1, Relaxed);
            match &mut run {
                Some(run) => run.table(false, param, handle, (layout != 0).then_some(layout)),
                None => {
                    // (A list that writes its calls down, `LARP_DEFER`: the bind by the list's method takes the
                    // thread's one note of a fill, which by now is a later draw's: put this table's back, as our
                    // flushes do. Without it the builders found the table described by nothing and dropped the draw.)
                    if layout != 0 {
                        larp_hle::tablefill::renote(handle, layout);
                    }
                    let bind: extern "system" fn(u64, u32, u64) = std::mem::transmute(method(list, 0x120));
                    bind(list, param, handle);
                }
            }
        }
        for n in 0..srvs + uavs {
            if view_same(n) {
                continue;
            }
            let (unordered, param) = if n < srvs { (false, u32::from(r.views.1) + n as u32) } else { (true, u32::from(r.views.3) + (n - srvs) as u32) };
            match &mut run {
                Some(run) => run.view(false, unordered, param, views[n]),
                None => {
                    let bind: extern "system" fn(u64, u32, u64) = std::mem::transmute(method(list, if unordered { 0x170 } else { 0x160 }));
                    bind(list, param, views[n]);
                }
            }
        }
        if !words_same && !words.is_empty() {
            match &mut run {
                Some(run) => run.constants(false, u32::from(r.words.1), words, 0),
                None => {
                    let send: extern "system" fn(u64, u32, u32, *const u32, u32) = std::mem::transmute(method(list, 0x140));
                    send(list, u32::from(r.words.1), words.len() as u32, words.as_ptr(), 0);
                }
            }
        }
        drop(run);
        q.host_views.clear();
        q.host_views.extend_from_slice(&q.views[at..at + srvs + uavs]);
        q.host_words.clear();
        q.host_words.extend_from_slice(&q.words[r.words.0 as usize..r.words.0 as usize + usize::from(r.words.2)]);
        let mut now = r;
        now.quad = r.quad;
        q.host = Some(now);
        if draw {
            let call: extern "system" fn(u64, u64, u64, u64, u64, u64, u64) -> u64 = std::mem::transmute(method(list, r.call.0));
            call(list, r.call.1[0], r.call.1[1], r.call.1[2], r.call.1[3], r.call.1[4], r.call.1[5]);
        }
    }
}

/// The title's draw-list walk with the queue open for its draws (its arguments passed on as they came).
extern "system" fn walk_queued(a: u64, b: u64, c: u64, d: u64, e: u64, f: u64, g: u64, h: u64) -> u64 {
    QUEUE.with_borrow_mut(|q| {
        if q.depth == 0 {
            q.host = None;
            q.list = 0;
        }
        q.depth += 1;
    });
    // SAFETY: the title's function as it was, with the arguments it was called with.
    let was: extern "system" fn(u64, u64, u64, u64, u64, u64, u64, u64) -> u64 = unsafe { std::mem::transmute(WALK_WAS.load(Relaxed)) };
    let result = was(a, b, c, d, e, f, g, h);
    let out = QUEUE.with_borrow_mut(|q| {
        q.depth -= 1;
        q.depth == 0
    });
    if out {
        // SAFETY: on the thread that recorded the walk.
        unsafe { queue_flush() };
    }
    result
}

/// The title's draw-list walk as it was.
static WALK_WAS: AtomicUsize = AtomicUsize::new(0);
const WALK_AT: usize = 0x4FF_4760;
const WALK_END: usize = 0x4FF_4871;

/// Something a queue of draws would have to be sent before (a compute dispatch, a flush the title's own function
/// does).
fn walk_break() {
    queue_stale();
}

/// Flushes whose bindings went in one run; the calls those runs made.
static DIRECT: [Count; 2] = counts(29);

/// The table binds of one flush, in order: root parameter, handle, and the layout of the fill just made (0: none).
#[derive(Default)]
struct Binds {
    n: usize,
    at: [(u32, u64, u64); 4],
    /// [`words_mode`]: the words the fill gathered for the table.
    words: [Option<larp_hle::gpu_direct::Words>; 4],
}

impl Binds {
    fn push(&mut self, param: u32, handle: u64, layout: u64) {
        self.at[self.n] = (param, handle, layout);
        self.n += 1;
    }

    fn push_gathered(&mut self, param: u32, handle: u64, layout: u64, words: Option<larp_hle::gpu_direct::Words>) {
        self.words[self.n] = words;
        self.push(param, handle, layout);
    }
}

/// The bindings of one flush sent in one run: the tables in `binds`, then with their mask bits (36, 37, 38) the
/// root shader views, the root unordered views and the constants, each `(first parameter, count, values)`. False
/// where the list takes no run (the caller sends them by the list's methods).
unsafe fn send_direct(list: u64, compute: bool, binds: &mut Binds, mask: u64, srvs: (u32, u32, u64), uavs: (u32, u32, u64), constants: (u32, u32, u64)) -> bool {
    let Some(mut run) = larp_hle::gpu_direct::run(list) else { return false };
    let mut calls = binds.n as u64;
    for i in 0..binds.n {
        let (param, handle, layout) = binds.at[i];
        match binds.words[i].take() {
            Some(words) if layout != 0 => run.table_words(compute, param, handle, layout, words),
            _ => run.table(compute, param, handle, (layout != 0).then_some(layout)),
        }
    }
    // SAFETY: by the caller: the values lie in the title's context.
    unsafe {
        if mask >> 36 & 1 != 0 {
            for i in 0..srvs.1 {
                run.view(compute, false, srvs.0 + i, rd(srvs.2 + 8 * u64::from(i)));
            }
            calls += u64::from(srvs.1);
        }
        if mask >> 37 & 1 != 0 {
            for i in 0..uavs.1 {
                run.view(compute, true, uavs.0 + i, rd(uavs.2 + 8 * u64::from(i)));
            }
            calls += u64::from(uavs.1);
        }
        if mask >> 38 & 1 != 0 && constants.1 != 0 {
            run.constants(compute, constants.0, std::slice::from_raw_parts(constants.2 as *const u32, constants.1 as usize), 0);
            calls += 1;
        }
    }
    DIRECT[0].fetch_add(1, Relaxed);
    DIRECT[1].fetch_add(calls, Relaxed);
    true
}

/// Tables filled by ours; of them compared with the title's fill; entries that differed.
static FILLS: [Count; 3] = counts(31);

/// Where a table fill finds the slots of its binding block (`block` above the context; the rest below the
/// block): pending marks and view objects of the first class of views, view objects of the second, pending
/// marks and view objects of the third; and the title's functions that make a pending slot's view
/// `(context, slot, view object, pending) -> view object`. `which`: 0 the graphics fill, 1 the compute one.
struct FillAt {
    which: usize,
    block: u64,
    pending1: u64,
    views1: u64,
    views2: u64,
    pending3: u64,
    views3: u64,
    make1: usize,
    make3: usize,
}

/// In place of the title's table fill `(binding block, layout, table)`: for each word of the layout (counts of
/// the three classes at `layout + 0Bh, 0Dh, 0Fh`, words from `+18h`: low 11 bits the slot, `(word >> 11) & 7FE0h`
/// the place in the table), the slot's view is made if it is pending (first and third class), and the 32 bytes
/// of its record are copied to the table: the record at `[view + 18h]` (third class `[view + 38h]`), or with no
/// view the engine's empty record for the word (first two classes: one of five by `(word >> 12) & 3`, the
/// fifth when bit 15 is set). Then the layer is told the table and its layout, as the hook on the title's does.
/// Written from the title's `+0x4d9efd0` and `+0x4eec8e0`.
unsafe fn fill(layer: &Layer, f: &FillAt, ctx: u64, layout: u64, table: u64) {
    // SAFETY: by the caller: the title's context, a layout of its bound set, table memory of the layout's size.
    unsafe {
        let block = ctx + f.block;
        let empty = |word: u32| if word & 0x8000 != 0 { 4u64 } else { u64::from(word >> 12 & 3) };
        let put = |record: u64, word: u32| {
            std::ptr::copy_nonoverlapping(record as *const u8, (table + u64::from(word >> 11 & 0x7FE0)) as *mut u8, 32);
        };
        let mut at = layout + 0x18;
        for _ in 0..rd::<u8>(layout + 0xB) {
            let word: u32 = rd(at);
            at += 4;
            let slot = u64::from(word & 0x7FF);
            let mut view: u64 = rd(block - f.views1 + 8 * slot);
            let pending: u16 = rd(block - f.pending1 + 2 * slot);
            if pending != 0 {
                wr(block - f.pending1 + 2 * slot, 0u16);
                view = if f.which == 0 && bind_mode() != 0 {
                    make_pending(layer, ctx, slot, view, u64::from(pending))
                } else {
                    let make: extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(f.make1);
                    make(ctx, slot, view, u64::from(pending))
                };
                wr(block - f.views1 + 8 * slot, view);
                forget_first(block, slot);
            }
            put(if view != 0 { rd(view + 0x18) } else { rd(layer.empty[0] as u64 + 8 * empty(word)) }, word);
        }
        for _ in 0..rd::<u8>(layout + 0xD) {
            let word: u32 = rd(at);
            at += 4;
            let view: u64 = rd(block - f.views2 + 8 * u64::from(word & 0x7FF));
            put(if view != 0 { rd(view + 0x18) } else { rd(layer.empty[1] as u64 + 8 * empty(word)) }, word);
        }
        for _ in 0..rd::<u8>(layout + 0xF) {
            let word: u32 = rd(at);
            at += 4;
            let slot = u64::from(word & 0x7FF);
            let mut view: u64 = rd(block - f.views3 + 8 * slot);
            let pending: u16 = rd(block - f.pending3 + 2 * slot);
            if pending != 0 {
                wr(block - f.pending3 + 2 * slot, 0u16);
                let make: extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(f.make3);
                view = make(ctx, slot, view, u64::from(pending));
                wr(block - f.views3 + 8 * slot, view);
            }
            put(rd(if view != 0 { view + 0x38 } else { layer.empty[2] as u64 }), word);
        }
        FILLS[0].fetch_add(1, Relaxed);
        if fill_mode() == 2 {
            let original = crate::hooks::table_fill_original(f.which);
            if original != 0 {
                thread_local! {
                    static SECOND: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
                }
                SECOND.with_borrow_mut(|second| {
                    second.clear();
                    second.resize(0x8000 + 32, 0);
                    let original: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(original);
                    original(block, layout, second.as_mut_ptr() as u64);
                    FILLS[1].fetch_add(1, Relaxed);
                    let words = u64::from(rd::<u8>(layout + 0xB)) + u64::from(rd::<u8>(layout + 0xD)) + u64::from(rd::<u8>(layout + 0xF));
                    for i in 0..words {
                        let place = (rd::<u32>(layout + 0x18 + 4 * i) >> 11 & 0x7FE0) as usize;
                        let ours: [u64; 4] = rd(table + place as u64);
                        let theirs: [u64; 4] = (second.as_ptr().add(place) as *const [u64; 4]).read_unaligned();
                        if ours != theirs && FILLS[2].fetch_add(1, Relaxed) < 8 {
                            tracing::error!(which = f.which, word = i, place, "LARP_REMAKE_FILL=check: our fill's entry {ours:x?} is not the title's {theirs:x?}");
                        }
                    }
                });
            }
        }
    }
    larp_hle::tablefill::filled(table, layout);
}

/// `LARP_REMAKE_WORDS` (with `LARP_REMAKE=1`, `LARP_REMAKE_FILL=1`, `LARP_REMAKE_BIND` and `LARP_REMAKE_DIRECT=1`; off
/// by default): `1`, a slot of the binding block keeps what its view was last decoded to (the record a fill
/// copies and the word a program reads for it), and our fill gathers a table from those: the table's words go
/// straight to where the card reads them ([`fill_words`]), with no pass over the table's records at the bind
/// that follows. `check`: every kept word is decoded again and compared, and the decoded one is used.
fn words_mode() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| {
        let mode = match std::env::var("LARP_REMAKE_WORDS").as_deref().map(str::trim) {
            Ok("1") => 1,
            Ok("check") => 2,
            _ => 0,
        };
        if mode != 0 && !(fill_mode() == 1 && bind_mode() != 0 && direct()) {
            tracing::warn!("LARP_REMAKE_WORDS: needs LARP_REMAKE=1, LARP_REMAKE_FILL=1, LARP_REMAKE_BIND and LARP_REMAKE_DIRECT=1; it is off");
            return 0;
        }
        if mode != 0 {
            tracing::info!(check = mode == 2, "bandaid remake (LARP_REMAKE_WORDS): a slot keeps its view's record and word, a table is gathered from them and its words written where the card reads them");
        }
        mode
    })
}

/// What a slot of a binding block keeps ([`words_mode`]): what the slot held when it was decoded (first class:
/// the view object's address; third class: the 64 bytes of the view object), the count of moved views then,
/// the record a fill copies for it, its word and what the word stands for (`GOT_*`; 0: nothing kept).
#[derive(Clone, Copy)]
#[repr(C)]
struct Kept {
    ident: [u64; 8],
    moved: u64,
    record: [u64; 4],
    word: u32,
    got: u8,
}

const KEPT_NONE: Kept = Kept { ident: [0; 8], moved: 0, record: [0; 4], word: 0, got: 0 };
/// Slots of a class in a block (a layout word names one in eleven bits).
const KEPT_SLOTS: usize = 1 << 11;

/// The kept slots of one binding block of the calling thread, by class (first and third), and the view heap
/// their words were decoded with.
struct Slots {
    block: u64,
    heap0: std::cell::Cell<u64>,
    first: *mut Kept,
    third: *mut Kept,
}

thread_local! {
    /// The thread's binding blocks ([`Slots`]); each lives as long as the thread.
    static SLOTS: std::cell::RefCell<Vec<&'static Slots>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Tables gathered; first-class entries and those taken from a slot's kept word; third-class entries and those
/// taken; second-class entries; (`check`) kept records that differed from the slot's, kept words that differed
/// from the record's.
static WORDS: [Count; 8] = counts(34);

/// The kept slots of `block`, made at the first ask.
fn slots_of(block: u64) -> &'static Slots {
    SLOTS.with_borrow_mut(|all| {
        if let Some(s) = all.iter().find(|s| s.block == block) {
            return *s;
        }
        let class = || Box::leak(vec![KEPT_NONE; KEPT_SLOTS].into_boxed_slice()).as_mut_ptr();
        let s: &'static Slots = Box::leak(Box::new(Slots { block, heap0: std::cell::Cell::new(0), first: class(), third: class() }));
        all.push(s);
        s
    })
}

/// [`words_mode`]: the first-class slot `slot` of `block` was written by one of ours (the binder, the maker of
/// a pending slot's view): what it kept stands no more.
#[inline(always)]
fn forget_first(block: u64, slot: u64) {
    if words_mode() == 0 {
        return;
    }
    SLOTS.with_borrow(|all| {
        if let Some(s) = all.iter().find(|s| s.block == block) {
            // SAFETY: a slot of the thread's own block (`slot` is below `KEPT_SLOTS`: 14 bits of a slot word
            // shifted by two, or a layout word's eleven); nothing else holds it now.
            unsafe { (*s.first.add(slot as usize & (KEPT_SLOTS - 1))).got = 0 };
        }
    });
}

/// [`fill`] with the table's words taken as it goes ([`words_mode`]): each record is copied to the table as
/// `fill` copies it, and its word is given to the list's gather of the table (`larp_gpu`'s `port::Gather`): from
/// what the slot keeps where that stands, decoded from the record otherwise (and then kept). What stands:
/// first class, the slot holds the view object it was decoded for, and either the word is a plain view's slot
/// with no staged view moved since, or the object is the block's own for the slot, whose record only our binder
/// and maker write (they forget the slot: [`forget_first`]); third class, the slot's view object reads byte for
/// byte as when it was decoded and its word names constants by their place (or none). The words, for the bind
/// ([`send_direct`]); none where the list takes no gather: the table is then filled by [`fill`] alone.
unsafe fn fill_words(layer: &Layer, f: &FillAt, ctx: u64, layout: u64, table: u64, list: u64, heap: &mut Option<Option<u64>>) -> Option<larp_hle::gpu_direct::Words> {
    use larp_hle::gpu_direct as g;
    // SAFETY: by the caller, as for `fill`.
    unsafe {
        let count = u32::from(rd::<u16>(layout + 8));
        // (The list's view heap, asked once a flush: `heap` is the flush's.)
        let heap0 = *heap.get_or_insert_with(|| g::gather_heap(list));
        let Some(mut w) = heap0.and_then(|heap0| g::words_with(heap0, table, layout, count)) else {
            fill(layer, f, ctx, layout, table);
            return None;
        };
        let check = words_mode() == 2;
        let block = ctx + f.block;
        let s = slots_of(block);
        if s.heap0.get() != w.heap0() {
            for i in 0..KEPT_SLOTS {
                (*s.first.add(i)).got = 0;
                (*s.third.add(i)).got = 0;
            }
            s.heap0.set(w.heap0());
        }
        let plain_ok = !g::short();
        // (Read before any decode it is to stand for.)
        let moved = g::moved();
        let empty = |word: u32| if word & 0x8000 != 0 { 4u64 } else { u64::from(word >> 12 & 3) };
        let put = |record: &[u64; 4], word: u32| ((table + u64::from(word >> 11 & 0x7FE0)) as *mut [u64; 4]).write_unaligned(*record);
        let differs = |which: usize, slot: u64, kept: &Kept, r: &[u64; 4], fresh: (Option<u32>, u8)| {
            if *r != kept.record {
                if WORDS[6].fetch_add(1, Relaxed) < 8 {
                    tracing::error!(which, slot, got = kept.got, "LARP_REMAKE_WORDS=check: the record a slot kept {:x?} is not the one its view has {r:x?}", kept.record);
                }
            } else if g::moved() == moved && !(kept.got == g::GOT_BYTES && fresh.1 == g::GOT_ONCE) && (fresh.1 != kept.got || fresh.0 != Some(kept.word)) && WORDS[7].fetch_add(1, Relaxed) < 8 {
                tracing::error!(which, slot, got = kept.got, word = kept.word, "LARP_REMAKE_WORDS=check: the word a slot kept is not the one its record gives {fresh:x?}");
            }
        };
        let mut n = [0u64; 5];
        let mut at = layout + 0x18;
        for _ in 0..rd::<u8>(layout + 0xB) {
            let word: u32 = rd(at);
            at += 4;
            let slot = u64::from(word & 0x7FF);
            let k = word >> 16 & 0x3FF;
            let kept = s.first.add(slot as usize);
            let mut view: u64 = rd(block - f.views1 + 8 * slot);
            let pending: u16 = rd(block - f.pending1 + 2 * slot);
            if pending != 0 {
                wr(block - f.pending1 + 2 * slot, 0u16);
                view = if f.which == 0 && bind_mode() != 0 {
                    make_pending(layer, ctx, slot, view, u64::from(pending))
                } else {
                    let make: extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(f.make1);
                    make(ctx, slot, view, u64::from(pending))
                };
                wr(block - f.views1 + 8 * slot, view);
                (*kept).got = 0;
            }
            n[0] += 1;
            let own = view == block + 0x1_FA20 + 32 * slot;
            let hit = view != 0
                && (*kept).ident[0] == view
                && match (*kept).got {
                    g::GOT_PLAIN => plain_ok && (*kept).moved == moved,
                    g::GOT_BYTES | g::GOT_FIXED => own,
                    _ => false,
                };
            if hit && !check {
                n[1] += 1;
                let r = (*kept).record;
                put(&r, word);
                if k < count {
                    if (*kept).got == g::GOT_BYTES { w.put_bytes(k, (*kept).word, &r) } else { w.put(k, (*kept).word) }
                }
                continue;
            }
            let r: [u64; 4] = rd(if view != 0 { rd::<u64>(view + 0x18) } else { rd::<u64>(layer.empty[0] as u64 + 8 * empty(word)) });
            put(&r, word);
            if k >= count {
                continue;
            }
            if hit {
                n[1] += 1;
                differs(0, slot, &*kept, &r, w.resolve(k, &r, false));
            }
            let (word, got) = w.decode(k, &r, false);
            *kept = if view != 0 && (got == g::GOT_PLAIN || own && (got == g::GOT_BYTES || got == g::GOT_FIXED)) {
                Kept { ident: [view, 0, 0, 0, 0, 0, 0, 0], moved, record: r, word, got }
            } else {
                KEPT_NONE
            };
        }
        for _ in 0..rd::<u8>(layout + 0xD) {
            let word: u32 = rd(at);
            at += 4;
            let view: u64 = rd(block - f.views2 + 8 * u64::from(word & 0x7FF));
            let r: [u64; 4] = rd(if view != 0 { rd::<u64>(view + 0x18) } else { rd::<u64>(layer.empty[1] as u64 + 8 * empty(word)) });
            put(&r, word);
            let k = word >> 16 & 0x3FF;
            if k < count {
                n[4] += 1;
                w.decode(k, &r, true);
            }
        }
        for _ in 0..rd::<u8>(layout + 0xF) {
            let word: u32 = rd(at);
            at += 4;
            let slot = u64::from(word & 0x7FF);
            let k = word >> 16 & 0x3FF;
            let mut view: u64 = rd(block - f.views3 + 8 * slot);
            let pending: u16 = rd(block - f.pending3 + 2 * slot);
            if pending != 0 {
                wr(block - f.pending3 + 2 * slot, 0u16);
                let make: extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(f.make3);
                view = make(ctx, slot, view, u64::from(pending));
                wr(block - f.views3 + 8 * slot, view);
            }
            n[2] += 1;
            let kept = s.third.add(slot as usize);
            let ident: [u64; 8] = if view != 0 { rd(view) } else { [0; 8] };
            let hit = view != 0 && (*kept).got == g::GOT_FIXED && (*kept).ident == ident;
            if hit && !check {
                n[3] += 1;
                let r = (*kept).record;
                put(&r, word);
                if k < count {
                    w.put(k, (*kept).word);
                }
                continue;
            }
            let r: [u64; 4] = rd(rd::<u64>(if view != 0 { view + 0x38 } else { layer.empty[2] as u64 }));
            put(&r, word);
            if k >= count {
                continue;
            }
            if hit {
                n[3] += 1;
                differs(2, slot, &*kept, &r, w.resolve(k, &r, false));
            }
            let (word, got) = w.decode(k, &r, false);
            *kept = if view != 0 && got == g::GOT_FIXED { Kept { ident, moved, record: r, word, got } } else { KEPT_NONE };
        }
        FILLS[0].fetch_add(1, Relaxed);
        for (all, mine) in WORDS[1..6].iter().zip(n) {
            all.fetch_add(mine, Relaxed);
        }
        let tables = WORDS[0].fetch_add(1, Relaxed) + 1;
        if tables.is_multiple_of(1 << 24) {
            let v = WORDS.each_ref().map(|c| c.load(Relaxed));
            let [gathered, placed] = g::gathered();
            tracing::info!(
                "bandaid remake (LARP_REMAKE_WORDS), since the start: {} tables gathered by our fill ({} ended at a bind, {} of them written at their own place); first-class entries {}, {} from the slot's kept word ({:.1}%); third-class entries {}, {} kept ({:.1}%); second-class entries {}; check: {} kept records differed, {} kept words differed",
                v[0], gathered, placed, v[1], v[2], v[2] as f64 * 100.0 / v[1].max(1) as f64, v[3], v[4], v[4] as f64 * 100.0 / v[3].max(1) as f64, v[5], v[6], v[7]
            );
        }
        larp_hle::tablefill::filled(table, layout);
        Some(w)
    }
}

/// Where the title's functions and globals this layer still uses lie (addresses in the mapped image).
struct Layer {
    /// `(binding block)`: gives the context a command list when it has none.
    acquire_list: usize,
    /// `(binding block)`: what the draw routine calls after its flush (pending barriers).
    after_flush: usize,
    /// `(key, wait)`: the engine's cache of pipelines by state, which gives the pipeline object for a key.
    pipeline_lookup: usize,
    /// The argument buffer of the indirect draw at an address and the address its offsets count from (qwords).
    draw_buffer: usize,
    draw_base: usize,
    /// `(binding block, &out, entries)`: transient table memory.
    table_memory: usize,
    /// `(context, layout, table)`: the fill of a table from the block's slots.
    fill: usize,
    /// 16 bytes the pending mask of the context is spread through.
    mask_const: usize,
    /// The command signature of the draw routine's indirect draw (a pointer), and of the indirect dispatch.
    signature: usize,
    dispatch_signature: usize,
    /// The command signatures of the two other kinds of indirect draw (pointers).
    signature_b: usize,
    signature_c: usize,
    /// The two compute flushes: on the main list, on the compute list.
    compute: [Flavor; 2],
    /// The two table fills (graphics, compute), and the engine's empty records: a table of pointers for the first
    /// class of views, one for the second, and one pointer for the third.
    fills: [FillAt; 2],
    empty: [usize; 3],
    /// What the slot binder of a buffer uses: `(format) -> bits` of an element, `(format) -> ` the view
    /// description's element word, the two format words of every buffer's resource description, and the engine's
    /// moved range of addresses (three qwords: from, length, to).
    format_bits: usize,
    format_element: usize,
    format_pair: usize,
    moved: usize,
    /// What the maker of a pending slot's view uses: `(context, bytes, alignment) -> ` memory of the frame's ring,
    /// and `(context, slot, memory, 0)`, which makes the memory the slot's tracked one.
    ring_memory: usize,
    track_slot: usize,
    /// The index buffers the plain draw puts in for a list of quads and for a fan (pointers), and the command
    /// signature of the indirect dispatches on the compute list (a pointer).
    quad_indices: usize,
    fan_indices: usize,
    list_signature: usize,
    /// What is added to a filled table's address to give the handle that is bound (a qword).
    handle_delta: usize,
}

static LAYER: OnceLock<Layer> = OnceLock::new();
/// The functions as they were (unused: ours run in their place).
static WAS: [AtomicUsize; 22] = [const { AtomicUsize::new(0) }; 22];
/// The title's flush of state as it was: called for the parts not ported.
const WAS_FLUSH_STATE: usize = 4;
/// The title's two slot binders of a buffer as they were (graphics, compute).
const WAS_BIND: usize = 20;
/// Draws, flushes of state, flushes of bindings, tables filled, tables bound, root views, constant blocks; then
/// flushes of state handed to the title's (for targets, depth bounds, scissors or viewports; for a shading
/// rate; for more vertex buffers than ours takes), pipelines set, pipelines looked up by state.
/// Then: compute flushes, compute tables filled, compute tables bound, indirect compute dispatches.
/// Then the same three of the flush on the compute list.
static N: [Count; 20] = counts(42);

// The context's fields (offsets from the context).
const PENDING: u64 = 0x20; // mask bits set since the last draw, spread through `mask_const`
const CALLBACK_COUNT: u64 = 0x1_2198; // pointer to a counter held up around the callback
const DREW: u64 = 0x1_21A4; // byte set by every draw
const CALLBACK: u64 = 0x1_22C0; // (context, mask, argument), with the argument after it
const LAYOUT_SET: u64 = 0x1_2328;
const MASK: u64 = 0x1_2520; // two qwords: what changed, and what was sent since
const BLOCK: u64 = 0x1_2780;
const LIST: u64 = 0x1_27C8;
const ROOT_SRVS: u64 = 0xDA40;
const ROOT_UAVS: u64 = 0xDA80;
// State wanted, with the value last sent 80h further on.
const BLEND_FACTOR: u64 = 0x1_2310;
const PIPELINE_KEY: u64 = 0x1_2320; // 16 bytes of the key a pipeline is looked up by
const PIPELINE: u64 = 0x1_2330; // the pipeline object given, or null: looked up from the state
const QUAD_MASK: u64 = 0x1_2360;
const STENCIL_REF: u64 = 0x1_2368;
const TOPOLOGY: u64 = 0x1_237D;
const SHADING_RATE: u64 = 0x1_2380;
const SENT: u64 = 0x80;
const KEY_MORE: u64 = 0x1_2410; // nine more bytes of the key
const VERTEX_BUFFERS: u64 = 0x1_2420; // buffer objects, with their count at 12530h and (stride, offset) at 12538h
const VERTEX_COUNT: u64 = 0x1_2530;
const VERTEX_PLACES: u64 = 0x1_2538;
const INDEX_BUFFER: u64 = 0x1_2638;
const PIPELINE_WAIT: u64 = 0x1_26E2; // byte: a pipeline still being made is waited for
const DEPTH_ORDER: u64 = 0x4_7A88;
const PIPELINE_STATE: u64 = 0x3_2148;
const TABLES_GIVEN: u64 = 0x3_2160; // four handles given from outside (0: the table is filled here)
const TABLES_BOUND: u64 = 0x3_2180; // four handles bound now
// Compute on the context's main list.
const COMPUTE_STATE: u64 = 0x10; // the compute state object: pipeline, root signature, layouts, root parameters
const COMPUTE_SRVS: u64 = 0xDAC0;
const COMPUTE_UAVS: u64 = 0xDB00;
// The compute state object's fields.
const CS_FLAGS: u64 = 0x50; // bits 56, 57: at 2 its pipeline is not set here
const CS_LAYOUTS: u64 = 0xE8; // four table layouts
const CS_PARAMS: u64 = 0x108; // four root parameter indices (FFh: none; all four FFh: no tables)
const CS_CONSTANTS: u64 = 0x10E; // root parameter, then count of dwords
const CS_SRVS: u64 = 0x110; // first root parameter, then count
const CS_UAVS: u64 = 0x112;
const CS_ROOT_SIGNATURE: u64 = 0x118;
const CS_PIPELINE: u64 = 0x120;
const CONSTANTS: u64 = 0x4_7A48;
// The layout set's fields.
const SET_LAYOUTS: u64 = 0x30; // four table layouts
const SET_PARAMS: u64 = 0x50; // four root parameter indices (FFh: no table)
const SET_CONSTANTS: u64 = 0x56; // root parameter, then count of dwords
const SET_SRVS: u64 = 0x58; // first root parameter, then count
const SET_UAVS: u64 = 0x5A;
/// Every bit of the mask that is a binding (tables, root views, constants).
const BINDINGS: u64 = 0x70_0000_F0FF;

#[inline(always)]
unsafe fn rd<T: Copy>(at: u64) -> T {
    // SAFETY: by the caller: a field of the title's context, layout set or list.
    unsafe { (at as *const T).read_unaligned() }
}

#[inline(always)]
unsafe fn wr<T>(at: u64, value: T) {
    // SAFETY: as `rd`.
    unsafe { (at as *mut T).write_unaligned(value) }
}

/// The list's method at `slot` of its table.
#[inline(always)]
unsafe fn method(list: u64, slot: u64) -> usize {
    // SAFETY: one of the layer's lists: its first qword is its method table.
    unsafe { rd::<usize>(rd::<u64>(list) + slot) }
}

/// The context's list, given one first if it has none.
#[inline(always)]
unsafe fn list_of(layer: &Layer, ctx: u64) -> u64 {
    // SAFETY: by the caller, the title's context.
    unsafe {
        let list: u64 = rd(ctx + LIST);
        if list != 0 {
            return list;
        }
        let acquire: extern "system" fn(u64) -> u64 = std::mem::transmute(layer.acquire_list);
        acquire(ctx + BLOCK);
        rd(ctx + LIST)
    }
}

/// In place of the title's flush of bindings `(context, mask)`: for each of the four tables of the bound layout
/// set, a table that changed (mask bits k, k+4, k+12) or has no handle is filled anew from the block's slots
/// (or takes the handle given from outside) and bound; one that did not is bound again when bit 16 asks; then
/// the root shader views (bit 36), the root unordered views (bit 37) and the constants (bit 38).
extern "system" fn flush_bindings(ctx: u64, mask: u64) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    N[2].fetch_add(1, Relaxed);
    // SAFETY: the title's context on the thread that records into it; the fields as the title's own flush
    // reads and writes them.
    unsafe {
        let set: u64 = rd(ctx + LAYOUT_SET);
        let list = list_of(layer, ctx);
        let bind_table: extern "system" fn(u64, u32, u64) = std::mem::transmute(method(list, 0x120));
        let direct = direct();
        let cap = CAP.get();
        if !cap {
            queue_stale();
        }
        let mut binds = Binds::default();
        let mut gather_heap = None;
        for k in 0..4u64 {
            let param = rd::<u8>(set + SET_PARAMS + k);
            if param == 0xFF {
                continue;
            }
            let bound: u64 = rd(ctx + TABLES_BOUND + 8 * k);
            if mask >> k & 0x1011 == 0 && bound != 0 {
                if mask >> 16 & 1 != 0 {
                    N[4].fetch_add(1, Relaxed);
                    if cap {
                        queue_note(k as usize, bound, 0);
                    } else if direct {
                        binds.push(u32::from(param), bound, 0);
                    } else {
                        bind_table(list, u32::from(param), bound);
                    }
                }
                continue;
            }
            let mut filled = 0u64;
            let mut gathered = None;
            let mut handle: u64 = rd(ctx + TABLES_GIVEN + 8 * k);
            if handle == 0 {
                let layout: u64 = rd(set + SET_LAYOUTS + 8 * k);
                let entries = u32::from(rd::<u16>(layout + 8));
                if entries == 0 {
                    continue;
                }
                let memory: extern "system" fn(u64, *mut u64, u32) -> u64 = std::mem::transmute(layer.table_memory);
                let mut table = 0u64;
                memory(ctx + BLOCK, &mut table, entries);
                if words_mode() != 0 && direct && !cap {
                    gathered = fill_words(layer, &layer.fills[0], ctx, layout, table, list, &mut gather_heap);
                } else if fill_mode() != 0 {
                    fill(layer, &layer.fills[0], ctx, layout, table);
                } else {
                    let fill: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(layer.fill);
                    fill(ctx, layout, table);
                }
                handle = table.wrapping_add(rd::<u64>(layer.handle_delta as u64));
                // (The layer's heaps have one address for the processor and the card: the fill's note is by it.)
                filled = if handle == table { layout } else { 0 };
                N[3].fetch_add(1, Relaxed);
            }
            wr(ctx + TABLES_BOUND + 8 * k, handle);
            N[4].fetch_add(1, Relaxed);
            if cap {
                queue_note(k as usize, handle, filled);
            } else if direct {
                binds.push_gathered(u32::from(rd::<u8>(set + SET_PARAMS + k)), handle, filled, gathered);
            } else {
                bind_table(list, u32::from(rd::<u8>(set + SET_PARAMS + k)), handle);
            }
        }
        if cap {
            // (Held: the draw's record takes the views and the constants from the context.)
            return 0;
        }
        if direct {
            let srvs = (u32::from(rd::<u8>(set + SET_SRVS)), u32::from(rd::<u8>(set + SET_SRVS + 1)), ctx + ROOT_SRVS);
            let uavs = (u32::from(rd::<u8>(set + SET_UAVS)), u32::from(rd::<u8>(set + SET_UAVS + 1)), ctx + ROOT_UAVS);
            let constants = (u32::from(rd::<u8>(set + SET_CONSTANTS)), u32::from(rd::<u8>(set + SET_CONSTANTS + 1)), ctx + CONSTANTS);
            if send_direct(list, false, &mut binds, mask, srvs, uavs, constants) {
                return 0;
            }
            // (No run: the tables by the method, then the rest below as without the switch.)
            for i in 0..binds.n {
                let (param, handle, layout) = binds.at[i];
                // (A list that writes its calls down, `LARP_NOTE_WORDS`: the words the fill gathered go into its notes.)
                if let Some(words) = binds.words[i].take()
                    && layout != 0
                    && larp_hle::gpu_direct::note_table_words(list, false, param, handle, layout, words).is_ok()
                {
                    continue;
                }
                // (Each table's own fill note again: the thread keeps one, and the last fill's stands there.)
                if layout != 0 {
                    larp_hle::tablefill::renote(handle, layout);
                }
                bind_table(list, param, handle);
            }
        }
        if mask >> 36 & 1 != 0 {
            let bind: extern "system" fn(u64, u32, u64) = std::mem::transmute(method(list, 0x160));
            let mut i = 0u64;
            while i < u64::from(rd::<u8>(set + SET_SRVS + 1)) {
                N[5].fetch_add(1, Relaxed);
                bind(list, u32::from(rd::<u8>(set + SET_SRVS)) + i as u32, rd(ctx + ROOT_SRVS + 8 * i));
                i += 1;
            }
        }
        if mask >> 37 & 1 != 0 {
            let bind: extern "system" fn(u64, u32, u64) = std::mem::transmute(method(list, 0x170));
            let mut i = 0u64;
            while i < u64::from(rd::<u8>(set + SET_UAVS + 1)) {
                N[5].fetch_add(1, Relaxed);
                bind(list, u32::from(rd::<u8>(set + SET_UAVS)) + i as u32, rd(ctx + ROOT_UAVS + 8 * i));
                i += 1;
            }
        }
        if mask >> 38 & 1 != 0 {
            let count = u32::from(rd::<u8>(set + SET_CONSTANTS + 1));
            if count != 0 {
                let send: extern "system" fn(u64, u32, u32, u64, u32) = std::mem::transmute(method(list, 0x140));
                N[6].fetch_add(1, Relaxed);
                send(list, u32::from(rd::<u8>(set + SET_CONSTANTS)), count, ctx + CONSTANTS, 0);
            }
        }
    }
    0
}

/// What every draw routine does before its draw: the mask of what changed is gathered (the pending bits spread
/// through the constant, with what stood from before), the engine's callback for the draw is run, and the state
/// or the bindings are flushed.
#[inline(always)]
unsafe fn before_draw(layer: &Layer, ctx: u64) {
    // SAFETY: by the caller: the title's context on the thread that records into it.
    unsafe {
        let pending: u64 = rd(ctx + PENDING);
        let spread: [u64; 2] = rd(layer.mask_const as u64);
        let stood: [u64; 2] = rd(ctx + MASK);
        let first = pending & spread[0] | stood[0];
        wr(ctx + MASK, [first, pending & spread[1] | stood[1]]);
        wr(ctx + PENDING, 0u64);
        let mut mask = first;
        let callback: usize = rd(ctx + CALLBACK);
        if first & 0x300_0000_0000 != 0 && callback != 0 {
            let counter = &*(rd::<u64>(ctx + CALLBACK_COUNT) as *const std::sync::atomic::AtomicU32);
            counter.fetch_add(0x400_0000, std::sync::atomic::Ordering::SeqCst);
            let callback: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(callback);
            callback(ctx, first, rd(ctx + CALLBACK + 8));
            counter.fetch_sub(0x400_0000, std::sync::atomic::Ordering::SeqCst);
            mask = rd(ctx + MASK);
        }
        if mask != 0 {
            let late: u64 = rd(ctx + PENDING);
            wr(ctx + PENDING, 0u64);
            wr(ctx + MASK + 8, rd::<u64>(ctx + MASK + 8) | late);
            wr(ctx + MASK, 0u64);
            // Anything but a binding changed: the flush of state (which ends in the flush of bindings).
            if mask & !BINDINGS != 0 {
                flush_state(ctx, mask | late);
            } else {
                flush_bindings(ctx, mask | late);
            }
        }
        if first & BINDINGS != 0 {
            wr(ctx + MASK + 8, rd::<u64>(ctx + MASK + 8) | BINDINGS);
        }
        wr(ctx + DREW, 1u8);
        let after: extern "system" fn(u64) -> u64 = std::mem::transmute(layer.after_flush);
        after(ctx + BLOCK);
    }
    let n = N[0].fetch_add(1, Relaxed) + 1;
    if n.is_multiple_of(1 << 19) {
        let v: Vec<u64> = N.iter().map(|c| c.load(Relaxed)).collect();
        tracing::info!(
            "bandaid remake (LARP_REMAKE=1), since the start: our draw routines {} draws; our flush of state {} calls ({} pipelines set, {} of them looked up by state), handed to the title's {} for targets, depth bounds, scissors or viewports, {} for a shading rate, {} for its vertex buffers; our flush of bindings {} calls, {} tables filled, {} bound, {} root views, {} constant blocks; our compute flush {} calls, {} tables filled, {} bound; our indirect compute dispatch {}; our flush on the compute list {} calls, {} tables filled, {} bound, {} dispatches on that list; our fill {} tables, {} compared with the title's, {} entries differing, {} pending views made by ours; {} flushes sent in one run, {} calls in them",
            v[0], v[1], v[10], v[11], v[7], v[8], v[9], v[2], v[3], v[4], v[5], v[6], v[12], v[13], v[14], v[15], v[16], v[17], v[18], v[19], FILLS[0].load(Relaxed), FILLS[1].load(Relaxed), FILLS[2].load(Relaxed), MADE.load(Relaxed), DIRECT[0].load(Relaxed), DIRECT[1].load(Relaxed)
        );
    }
}

/// In place of the title's draw routine `draw_indirect_a(context, item, offset)`: [`before_draw`], then the
/// item's indirect draw.
extern "system" fn draw_indirect_a(ctx: u64, item: u64, offset: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    // SAFETY: the title's context on the thread that records into it; `item` is the engine's draw item.
    unsafe {
        let list = list_of(layer, ctx);
        let held = before_draw_held(layer, ctx);
        if rd::<u64>(ctx + PIPELINE_STATE) != 0 {
            let arguments: u64 = rd(item + 0x20);
            let within = if rd::<u16>(item + 0x10) & 0x2040 != 0 { rd::<u32>(item + 0x14) } else { 0 };
            let draw: extern "system" fn(u64, u64, u32, u64, u64, u64, u64) = std::mem::transmute(method(list, 0x1E8));
            if held {
                queue_draw(layer, ctx, 0x1E8, [rd(layer.signature as u64), 1, arguments, u64::from(within.wrapping_add(offset)), 0, 0]);
            } else {
                draw(list, rd(layer.signature as u64), 1, arguments, u64::from(within.wrapping_add(offset)), 0, 0);
            }
        }
    }
    0
}

/// In place of the title's mesh draw `(context, count)`: [`before_draw`], then the list's mesh dispatch
/// `(count, 1, 1)`, whose value is passed back.
extern "system" fn draw_mesh(ctx: u64, count: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    // SAFETY: as `draw_indirect_a`.
    unsafe {
        let held = before_draw_held(layer, ctx);
        if rd::<u64>(ctx + PIPELINE_STATE) == 0 {
            return 0;
        }
        let list = list_of(layer, ctx);
        let dispatch: extern "system" fn(u64, u32, u32, u32) -> u64 = std::mem::transmute(method(list, 0x408));
        if held {
            queue_draw(layer, ctx, 0x408, [u64::from(count), 1, 1, 0, 0, 0]);
            0
        } else {
            dispatch(list, count, 1, 1)
        }
    }
}

/// In place of the title's indirect draw at an address `(context, address)`: [`before_draw`], then one indirect
/// draw from the engine's argument buffer at the address's offset in it.
extern "system" fn draw_indirect_at(ctx: u64, address: u64) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    // SAFETY: as `draw_indirect_a`.
    unsafe {
        let list = list_of(layer, ctx);
        let held = before_draw_held(layer, ctx);
        if rd::<u64>(ctx + PIPELINE_STATE) != 0 {
            let offset = address.wrapping_sub(rd(layer.draw_base as u64));
            let draw: extern "system" fn(u64, u64, u32, u64, u64, u64, u64) = std::mem::transmute(method(list, 0x1E8));
            if held {
                queue_draw(layer, ctx, 0x1E8, [rd(layer.signature as u64), 1, rd(layer.draw_buffer as u64), offset, 0, 0]);
            } else {
                draw(list, rd(layer.signature as u64), 1, rd(layer.draw_buffer as u64), offset, 0, 0);
            }
        }
    }
    0
}

/// In place of the title's indexed draw `(context, a, b, c, d)`: [`before_draw`], then the list's indexed draw
/// with the four values as given and a last one of zero.
extern "system" fn draw_indexed(ctx: u64, a: u32, b: u32, c: u32, d: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    // SAFETY: as `draw_indirect_a`.
    unsafe {
        let list = list_of(layer, ctx);
        before_draw(layer, ctx);
        if rd::<u64>(ctx + PIPELINE_STATE) != 0 {
            let draw: extern "system" fn(u64, u32, u32, u32, u32, u32) = std::mem::transmute(method(list, 0x68));
            draw(list, a, b, c, d, 0);
        }
    }
    0
}

/// In place of the title's plain draw `(context, vertices, instances, first vertex)`: a list of quads (topology
/// 13h) and a fan (6) are drawn indexed, with the engine's index buffer for each put in the context for the draw
/// and the context's own put back after it (the index buffer marked changed both times); anything else is the
/// list's plain draw.
extern "system" fn draw_plain(ctx: u64, vertices: u32, instances: u32, first: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    // SAFETY: as `draw_indirect_a`.
    unsafe {
        let list = list_of(layer, ctx);
        let indexed = match rd::<u8>(ctx + TOPOLOGY) {
            0x13 => Some((layer.quad_indices, vertices.wrapping_mul(6) >> 2)),
            6 => Some((layer.fan_indices, vertices.wrapping_mul(3).wrapping_sub(6))),
            _ => None,
        };
        let Some((indices, count)) = indexed else {
            before_draw(layer, ctx);
            if rd::<u64>(ctx + PIPELINE_STATE) != 0 {
                let draw: extern "system" fn(u64, u32, u32, u32, u32) = std::mem::transmute(method(list, 0x60));
                draw(list, vertices, instances, first, 0);
            }
            return 0;
        };
        let was: u64 = rd(ctx + INDEX_BUFFER);
        let theirs: u64 = rd(indices as u64);
        if was != theirs {
            wr(ctx + INDEX_BUFFER, theirs);
            wr(ctx + MASK + 3, rd::<u8>(ctx + MASK + 3) | 1);
        }
        before_draw(layer, ctx);
        if rd::<u64>(ctx + PIPELINE_STATE) != 0 {
            let draw: extern "system" fn(u64, u32, u32, u32, u32, u32) = std::mem::transmute(method(list, 0x68));
            draw(list, count, instances, 0, first, 0);
        }
        if rd::<u64>(ctx + INDEX_BUFFER) != was {
            wr(ctx + INDEX_BUFFER, was);
            wr(ctx + MASK + 3, rd::<u8>(ctx + MASK + 3) | 1);
        }
    }
    0
}

/// In place of the title's indexed draw of one instance `(context, indices, first index, base vertex)`:
/// [`before_draw`], then the list's indexed draw.
extern "system" fn draw_indexed_one(ctx: u64, indices: u32, first: u32, base: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    // SAFETY: as `draw_indirect_a`.
    unsafe {
        let list = list_of(layer, ctx);
        before_draw(layer, ctx);
        if rd::<u64>(ctx + PIPELINE_STATE) != 0 {
            let draw: extern "system" fn(u64, u32, u32, u32, u32, u32) = std::mem::transmute(method(list, 0x68));
            draw(list, indices, 1, first, base, 0);
        }
    }
    0
}

/// The indirect draw of an item with the command signature at `signature`, as `draw_indirect_a` does it.
#[inline(always)]
unsafe fn indirect_item(layer: &Layer, signature: usize, ctx: u64, item: u64, offset: u32) {
    // SAFETY: by the caller.
    unsafe {
        let list = list_of(layer, ctx);
        let held = before_draw_held(layer, ctx);
        if rd::<u64>(ctx + PIPELINE_STATE) != 0 {
            let within = if rd::<u16>(item + 0x10) & 0x2040 != 0 { rd::<u32>(item + 0x14) } else { 0 };
            let draw: extern "system" fn(u64, u64, u32, u64, u64, u64, u64) = std::mem::transmute(method(list, 0x1E8));
            if held {
                queue_draw(layer, ctx, 0x1E8, [rd(signature as u64), 1, rd(item + 0x20), u64::from(within.wrapping_add(offset)), 0, 0]);
            } else {
                draw(list, rd(signature as u64), 1, rd(item + 0x20), u64::from(within.wrapping_add(offset)), 0, 0);
            }
        }
    }
}

/// The indirect draw at an address with the command signature at `signature`, as `draw_indirect_at` does it.
#[inline(always)]
unsafe fn indirect_address(layer: &Layer, signature: usize, ctx: u64, address: u64) {
    // SAFETY: by the caller.
    unsafe {
        let list = list_of(layer, ctx);
        let held = before_draw_held(layer, ctx);
        if rd::<u64>(ctx + PIPELINE_STATE) != 0 {
            let offset = address.wrapping_sub(rd(layer.draw_base as u64));
            let draw: extern "system" fn(u64, u64, u32, u64, u64, u64, u64) = std::mem::transmute(method(list, 0x1E8));
            if held {
                queue_draw(layer, ctx, 0x1E8, [rd(signature as u64), 1, rd(layer.draw_buffer as u64), offset, 0, 0]);
            } else {
                draw(list, rd(signature as u64), 1, rd(layer.draw_buffer as u64), offset, 0, 0);
            }
        }
    }
}

/// In place of the title's four other indirect draws: of an item and at an address, each with the second and
/// the third command signature.
extern "system" fn draw_item_b(ctx: u64, item: u64, offset: u32) -> u64 {
    // SAFETY: as `draw_indirect_a`.
    if let Some(layer) = LAYER.get() { unsafe { indirect_item(layer, layer.signature_b, ctx, item, offset) } }
    0
}
extern "system" fn draw_at_b(ctx: u64, address: u64) -> u64 {
    // SAFETY: as `draw_indirect_a`.
    if let Some(layer) = LAYER.get() { unsafe { indirect_address(layer, layer.signature_b, ctx, address) } }
    0
}
extern "system" fn draw_item_c(ctx: u64, item: u64, offset: u32) -> u64 {
    // SAFETY: as `draw_indirect_a`.
    if let Some(layer) = LAYER.get() { unsafe { indirect_item(layer, layer.signature_c, ctx, item, offset) } }
    0
}
extern "system" fn draw_at_c(ctx: u64, address: u64) -> u64 {
    // SAFETY: as `draw_indirect_a`.
    if let Some(layer) = LAYER.get() { unsafe { indirect_address(layer, layer.signature_c, ctx, address) } }
    0
}

/// The key the engine's cache of pipelines is asked with (32 bytes, as its own flush builds it).
#[repr(C, align(16))]
struct PipelineKey([u8; 32]);

/// In place of the title's flush of state `(context, mask)`: each piece of state is sent when its bit of the
/// mask says it changed (the topology and the pipeline when they are other than those last sent), then the
/// bindings are flushed. A pipeline set makes the tables bound again and the root views and constants sent
/// again (mask bits 16, 36 to 38). The root signature, the shading rate and the depth order are not sent: the
/// layer below takes the first from the pipeline and has no use for the others.
extern "system" fn flush_state(ctx: u64, mut mask: u64) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    // SAFETY: the title's context on the thread that records into it; the fields as the title's own flush
    // reads and writes them.
    unsafe {
        // The parts not ported: the title's function does the whole flush (and calls our flush of bindings).
        let rate: u32 = rd(ctx + SHADING_RATE);
        let rate_sent: u32 = rd(ctx + SHADING_RATE + SENT);
        let mut cap = CAP.get();
        if !cap {
            queue_stale();
        }
        let reason = if mask & 0x5850_0000 != 0 {
            7
        } else if rate & 0xFF != rate_sent & 0xFF || (rate ^ rate_sent) & 0xFF_FF00 != 0 {
            8
        } else if mask >> 29 & 1 != 0 && rd::<u32>(ctx + VERTEX_COUNT) > 32 {
            9
        } else {
            0
        };
        if reason != 0 {
            if cap {
                queue_immediate();
            }
            walk_break();
            N[reason].fetch_add(1, Relaxed);
            let was: extern "system" fn(u64, u64) -> u64 = std::mem::transmute(WAS[WAS_FLUSH_STATE].load(Relaxed));
            return was(ctx, mask);
        }
        if cap && mask & (1 << 24 | 1 << 29) != 0 {
            // An index buffer or vertex buffers to send: this draw goes out as it comes.
            queue_immediate();
            cap = false;
        }
        N[1].fetch_add(1, Relaxed);
        let list = list_of(layer, ctx);
        let set: u64 = rd(ctx + LAYOUT_SET);
        let topology: u8 = rd(ctx + TOPOLOGY);
        if topology != rd::<u8>(ctx + TOPOLOGY + SENT) {
            wr(ctx + TOPOLOGY + SENT, topology);
            if !cap {
                let send: extern "system" fn(u64, u32) = std::mem::transmute(method(list, 0xA0));
                send(list, if topology == 6 || topology == 0x13 { 4 } else { u32::from(topology) });
            }
        }
        // The pipeline: the object the engine gave, or the one its cache has for the state.
        let given: u64 = rd(ctx + PIPELINE);
        let mut state = None;
        if given != 0 {
            if given != rd::<u64>(ctx + PIPELINE + SENT) {
                wr(ctx + PIPELINE + SENT, given);
                let mut pipeline = given;
                if rd::<u8>(ctx + PIPELINE_WAIT) == 1 {
                    // Still being made: waited for, as the title's flush does.
                    loop {
                        pipeline = rd(ctx + PIPELINE);
                        if rd::<u8>(pipeline + 0x1D) & 0x80 != 0 {
                            break;
                        }
                        std::hint::spin_loop();
                        if rd::<u8>(ctx + PIPELINE_WAIT) == 0 {
                            pipeline = rd(ctx + PIPELINE);
                            break;
                        }
                    }
                }
                state = Some(rd::<u64>(pipeline + 0x38));
            }
        } else if mask & 0x80FD_0000 != 0 {
            let mut key = PipelineKey([0; 32]);
            let words: [u64; 2] = rd(ctx + PIPELINE_KEY);
            key.0[0..8].copy_from_slice(&words[1].to_le_bytes());
            key.0[8..16].copy_from_slice(&words[0].to_le_bytes());
            key.0[0x10..0x12].copy_from_slice(&rd::<[u8; 2]>(ctx + 0x1_2378));
            key.0[0x12..0x14].copy_from_slice(&rd::<[u8; 2]>(ctx + 0x1_236E));
            key.0[0x14] = rd(ctx + 0x1_236C);
            key.0[0x15] = rd::<u8>(ctx + 0x1_237A) & 0x7F;
            key.0[0x16] = match topology {
                1 => 1,
                2 | 3 => 2,
                0x11 => 0x11,
                t if t < 0x20 => 4,
                _ => 0x20,
            };
            key.0[0x17..0x20].copy_from_slice(&rd::<[u8; 9]>(ctx + KEY_MORE));
            let lookup: extern "system" fn(*const PipelineKey, u32) -> u64 = std::mem::transmute(layer.pipeline_lookup);
            let pipeline = lookup(&key, u32::from(rd::<u8>(ctx + PIPELINE_WAIT)));
            wr(ctx + PIPELINE + SENT, pipeline);
            N[11].fetch_add(1, Relaxed);
            state = Some(rd::<u64>(pipeline + 0x38));
        }
        if let Some(state) = state {
            wr(ctx + PIPELINE_STATE, state);
            if state != 0 {
                // (The list's copy of the pipeline's 32 bytes, which the engine's inline code reads.)
                wr(list + 0x544, rd::<[u64; 4]>(state + 0x10));
                N[10].fetch_add(1, Relaxed);
                if !cap {
                    let send: extern "system" fn(u64, u64) = std::mem::transmute(method(list, 0xC8));
                    send(list, state);
                }
            }
            if rd::<u64>(ctx + QUAD_MASK) != u64::MAX {
                wr(ctx + QUAD_MASK + SENT, u64::MAX);
                mask |= 0x70_0021_0000;
            } else {
                mask |= 0x70_0001_0000;
            }
            let stages: u64 = rd(set + 0x10);
            wr(ctx + DEPTH_ORDER, if stages != 0 { rd::<u8>(stages + 0x55) >> 6 & 1 } else { 0u8 });
        }
        if mask >> 24 & 1 != 0 {
            let send: extern "system" fn(u64, *const [u64; 2]) = std::mem::transmute(method(list, 0x178));
            let buffer: u64 = rd(ctx + INDEX_BUFFER);
            if buffer != 0 {
                let width = u32::from(rd::<u16>(buffer + 0xC) & 0xFFF);
                let size = rd::<u32>(buffer + 8).wrapping_mul(width);
                let format: u32 = if width == 4 { 0x2A } else { 0x39 };
                send(list, &[rd(buffer + 0x38), u64::from(size) | u64::from(format) << 32]);
            } else {
                send(list, std::ptr::null());
            }
        }
        if mask >> 29 & 1 != 0 {
            let count = u64::from(rd::<u32>(ctx + VERTEX_COUNT));
            let mut views = [[0u64; 2]; 32];
            let mut n = 0usize;
            for i in 0..count {
                let buffer: u64 = rd(ctx + VERTEX_BUFFERS + 8 * i);
                if buffer != 0 {
                    let place: u64 = rd(ctx + VERTEX_PLACES + 8 * i);
                    let (stride, offset) = (place as u32, (place >> 32) as u32);
                    let size = (u32::from(rd::<u16>(buffer + 0xC) & 0xFFF)).wrapping_mul(rd::<u32>(buffer + 8)).wrapping_sub(offset);
                    views[n] = [rd::<u64>(buffer + 0x38).wrapping_add(u64::from(offset)), u64::from(size) | u64::from(stride) << 32];
                    n += 1;
                }
            }
            if n != 0 {
                let send: extern "system" fn(u64, u32, u32, *const [u64; 2]) = std::mem::transmute(method(list, 0x180));
                send(list, 0, n as u32, views.as_ptr());
            }
        }
        if mask >> 25 & 1 != 0 {
            let value: u32 = rd(ctx + STENCIL_REF);
            wr(ctx + STENCIL_REF + SENT, value);
            if !cap {
                let send: extern "system" fn(u64, u32) = std::mem::transmute(method(list, 0xC0));
                send(list, value);
            }
        }
        if mask >> 21 & 1 != 0 {
            let value: u64 = rd(ctx + QUAD_MASK);
            if rd::<u64>(ctx + QUAD_MASK + SENT) != value {
                let list = list_of(layer, ctx);
                wr(ctx + QUAD_MASK + SENT, value);
                if !cap {
                    let send: extern "system" fn(u64, u64) = std::mem::transmute(method(list, 0x470));
                    send(list, value);
                }
            }
        }
        if mask >> 26 & 1 != 0 {
            if !cap {
                let send: extern "system" fn(u64, u64) = std::mem::transmute(method(list, 0xB8));
                send(list, ctx + BLEND_FACTOR);
            }
            wr(ctx + BLEND_FACTOR + SENT, rd::<[u64; 2]>(ctx + BLEND_FACTOR));
        }
        let after: extern "system" fn(u64) -> u64 = std::mem::transmute(layer.after_flush);
        after(ctx + BLOCK);
        if mask & BINDINGS != 0 {
            flush_bindings(ctx, mask);
        }
    }
    0
}

/// In place of the title's compute flush on the context's main list `(context)`: the compute state's pipeline
/// when it is another than the one last set (it makes every graphics state due again); its root signature (not
/// sent: the layer takes it from the pipeline; the root views and constants become due); the pending barriers;
/// the four tables, filled anew when the mask (`context + 12528h`) says they changed or none is bound, bound
/// again on bit 17; root shader views (bit 36), root unordered views (bit 37), constants (bit 38); the mask cleared.
/// The flush on the context's compute list is the same with its own fields and helpers ([`Flavor`]); it sets every
/// pipeline, touches no graphics state and has no "no tables" mark.
unsafe fn compute_flush_as(ctx: u64, f: &Flavor) {
    N[f.count].fetch_add(1, Relaxed);
    queue_stale();
    // SAFETY: the title's context on the thread that records into it; the fields as the title's own flush
    // reads and writes them.
    unsafe {
        let mut list: u64 = rd(ctx + f.list);
        if list == 0 {
            let acquire: extern "system" fn(u64) -> u64 = std::mem::transmute(f.acquire);
            acquire(ctx + f.block);
            list = rd(ctx + f.list);
        }
        let state: u64 = rd(ctx + COMPUTE_STATE);
        let pipeline: u64 = rd(state + CS_PIPELINE);
        if rd::<u64>(ctx + f.pipeline) != pipeline && (!f.main || rd::<u64>(state + CS_FLAGS) & 0x300_0000_0000_0000 != 0x200_0000_0000_0000) {
            wr(ctx + f.pipeline, pipeline);
            wr(list + 0x544, rd::<[u64; 4]>(pipeline + 0x10));
            let send: extern "system" fn(u64, u64) = std::mem::transmute(method(list, 0xC8));
            send(list, pipeline);
            if f.main {
                wr(ctx + PIPELINE + SENT, 0u64);
                wr(ctx + MASK, 0x3FF_FFFD_FFFFu64);
            }
        }
        let signature: u64 = rd(state + CS_ROOT_SIGNATURE);
        if rd::<u64>(ctx + f.signature) != signature {
            wr(ctx + f.signature, signature);
            wr(ctx + f.mask + 4, rd::<u8>(ctx + f.mask + 4) | 0x70);
        }
        let after: extern "system" fn(u64) -> u64 = std::mem::transmute(f.after);
        after(ctx + f.block);
        let direct = direct();
        let mut binds = Binds::default();
        let mut gather_heap = None;
        let bind_table: extern "system" fn(u64, u32, u64) = std::mem::transmute(method(list, 0x118));
        if !f.main || rd::<u32>(state + CS_PARAMS) != u32::MAX {
            for k in 0..4u64 {
                let param = rd::<u8>(state + CS_PARAMS + k);
                if param == 0xFF {
                    continue;
                }
                let mask: u64 = rd(ctx + f.mask);
                let bound: u64 = rd(ctx + f.bound + 8 * k);
                if mask >> k & 0x1011 == 0 && bound != 0 {
                    if mask >> 17 & 1 != 0 {
                        N[f.count + 2].fetch_add(1, Relaxed);
                        if direct {
                            binds.push(u32::from(param), bound, 0);
                        } else {
                            bind_table(list, u32::from(param), bound);
                        }
                    }
                    continue;
                }
                let mut filled = 0u64;
                let mut gathered = None;
                let mut handle: u64 = rd(ctx + f.given + 8 * k);
                if handle == 0 {
                    let layout: u64 = rd(state + CS_LAYOUTS + 8 * k);
                    let memory: extern "system" fn(u64, *mut u64, u32) -> u64 = std::mem::transmute(f.table_memory);
                    let mut table = 0u64;
                    memory(ctx + f.block, &mut table, u32::from(rd::<u16>(layout + 8)));
                    if let (true, true, Some(layer)) = (words_mode() != 0, direct, LAYER.get()) {
                        gathered = fill_words(layer, &layer.fills[usize::from(!f.main)], ctx, layout, table, list, &mut gather_heap);
                    } else if let (true, Some(layer)) = (fill_mode() != 0, LAYER.get()) {
                        fill(layer, &layer.fills[usize::from(!f.main)], ctx, layout, table);
                    } else {
                        let fill: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(f.fill);
                        fill(ctx, layout, table);
                    }
                    handle = table.wrapping_add(rd::<u64>(f.handle_delta as u64));
                    filled = if handle == table { layout } else { 0 };
                    N[f.count + 1].fetch_add(1, Relaxed);
                }
                wr(ctx + f.bound + 8 * k, handle);
                N[f.count + 2].fetch_add(1, Relaxed);
                if direct {
                    binds.push_gathered(u32::from(rd::<u8>(state + CS_PARAMS + k)), handle, filled, gathered);
                } else {
                    bind_table(list, u32::from(rd::<u8>(state + CS_PARAMS + k)), handle);
                }
            }
        }
        if direct {
            let srvs = (u32::from(rd::<u8>(state + CS_SRVS)), u32::from(rd::<u8>(state + CS_SRVS + 1)), ctx + COMPUTE_SRVS);
            let uavs = (u32::from(rd::<u8>(state + CS_UAVS)), u32::from(rd::<u8>(state + CS_UAVS + 1)), ctx + COMPUTE_UAVS);
            let constants = (u32::from(rd::<u8>(state + CS_CONSTANTS)), u32::from(rd::<u8>(state + CS_CONSTANTS + 1)), ctx + f.constants);
            if send_direct(list, true, &mut binds, rd(ctx + f.mask), srvs, uavs, constants) {
                wr(ctx + f.mask, 0u64);
                return;
            }
            for i in 0..binds.n {
                let (param, handle, layout) = binds.at[i];
                // (A list that writes its calls down, `LARP_NOTE_WORDS`: the words the fill gathered go into its notes.)
                if let Some(words) = binds.words[i].take()
                    && layout != 0
                    && larp_hle::gpu_direct::note_table_words(list, true, param, handle, layout, words).is_ok()
                {
                    continue;
                }
                // (Each table's own fill note again: the thread keeps one, and the last fill's stands there.)
                if layout != 0 {
                    larp_hle::tablefill::renote(handle, layout);
                }
                bind_table(list, param, handle);
            }
        }
        for (bit, at, values, slot) in [(36u32, CS_SRVS, COMPUTE_SRVS, 0x158u64), (37, CS_UAVS, COMPUTE_UAVS, 0x168)] {
            if rd::<u64>(ctx + f.mask) >> bit & 1 != 0 {
                let bind: extern "system" fn(u64, u32, u64) = std::mem::transmute(method(list, slot));
                let mut i = 0u64;
                while i < u64::from(rd::<u8>(state + at + 1)) {
                    bind(list, u32::from(rd::<u8>(state + at)) + i as u32, rd(ctx + values + 8 * i));
                    i += 1;
                }
            }
        }
        if rd::<u64>(ctx + f.mask) >> 38 & 1 != 0 {
            let count = u32::from(rd::<u8>(state + CS_CONSTANTS + 1));
            if count != 0 {
                let send: extern "system" fn(u64, u32, u32, u64, u32) = std::mem::transmute(method(list, 0x138));
                send(list, u32::from(rd::<u8>(state + CS_CONSTANTS)), count, ctx + f.constants, 0);
            }
        }
        wr(ctx + f.mask, 0u64);
    }
}

/// Where one compute flush keeps its things: offsets in the context, the title's helpers it calls, and where its
/// counts go.
struct Flavor {
    main: bool,
    list: u64,
    block: u64,
    pipeline: u64,
    signature: u64,
    given: u64,
    bound: u64,
    mask: u64,
    constants: u64,
    acquire: usize,
    after: usize,
    table_memory: usize,
    fill: usize,
    handle_delta: usize,
    count: usize,
}

/// In place of the title's compute flush on the context's main list `(context)`.
extern "system" fn compute_flush(ctx: u64) -> u64 {
    if let Some(layer) = LAYER.get() {
        // SAFETY: the title's context on the thread that records into it.
        unsafe { compute_flush_as(ctx, &layer.compute[0]) }
    }
    0
}

/// In place of the title's compute flush on the context's compute list `(context)`.
extern "system" fn compute_list_flush(ctx: u64) -> u64 {
    if let Some(layer) = LAYER.get() {
        // SAFETY: the title's context on the thread that records into it.
        unsafe { compute_flush_as(ctx, &layer.compute[1]) }
    }
    0
}

/// What the compute dispatches on the main list do before their dispatch: the masks of what changed are gathered
/// as before a draw (the second one counts here), the engine's callback is run, and the compute state is flushed
/// when anything is due.
#[inline(always)]
unsafe fn before_dispatch(layer: &Layer, ctx: u64) {
    walk_break();
    // SAFETY: by the caller: the title's context on the thread that records into it.
    unsafe {
        let pending: u64 = rd(ctx + PENDING);
        let spread: [u64; 2] = rd(layer.mask_const as u64);
        let stood: [u64; 2] = rd(ctx + MASK);
        let second = pending & spread[1] | stood[1];
        wr(ctx + MASK, [pending & spread[0] | stood[0], second]);
        wr(ctx + PENDING, 0u64);
        let mut due = second;
        let mut flush = false;
        if second & 0x300_0000_0000 != 0 {
            let callback: usize = rd(ctx + CALLBACK);
            if callback == 0 {
                flush = true;
            } else {
                let counter = &*(rd::<u64>(ctx + CALLBACK_COUNT) as *const std::sync::atomic::AtomicU32);
                counter.fetch_add(0x400_0000, std::sync::atomic::Ordering::SeqCst);
                let callback: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(callback);
                callback(ctx, second, rd(ctx + CALLBACK + 8));
                counter.fetch_sub(0x400_0000, std::sync::atomic::Ordering::SeqCst);
                due = rd(ctx + MASK + 8);
            }
        }
        if flush || due != 0 {
            compute_flush(ctx);
        }
        if second & BINDINGS != 0 {
            wr(ctx + MASK, rd::<u64>(ctx + MASK) | BINDINGS);
        }
    }
}

/// In place of the title's indirect compute dispatch `(context, item, offset)`: [`before_dispatch`], then the
/// item's indirect dispatch.
extern "system" fn compute_dispatch_indirect(ctx: u64, item: u64, offset: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    N[15].fetch_add(1, Relaxed);
    // SAFETY: as `compute_flush`; `item` is the engine's argument object.
    unsafe {
        let list = list_of(layer, ctx);
        before_dispatch(layer, ctx);
        let within = if rd::<u16>(item + 0x10) & 0x2040 != 0 { rd::<u32>(item + 0x14) } else { 0 };
        let dispatch: extern "system" fn(u64, u64, u32, u64, u64, u64, u64) = std::mem::transmute(method(list, 0x1E8));
        dispatch(list, rd(layer.dispatch_signature as u64), 1, rd(item + 0x20), u64::from(within.wrapping_add(offset)), 0, 0);
    }
    0
}

/// In place of the title's indirect compute dispatch at an address `(context, address, offset)`:
/// [`before_dispatch`], then one indirect dispatch from the engine's argument buffer.
extern "system" fn compute_dispatch_at(ctx: u64, address: u64, offset: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    N[15].fetch_add(1, Relaxed);
    // SAFETY: as `compute_flush`.
    unsafe {
        let list = list_of(layer, ctx);
        before_dispatch(layer, ctx);
        let at = address.wrapping_add(u64::from(offset)).wrapping_sub(rd(layer.draw_base as u64));
        let dispatch: extern "system" fn(u64, u64, u32, u64, u64, u64, u64) = std::mem::transmute(method(list, 0x1E8));
        dispatch(list, rd(layer.dispatch_signature as u64), 1, rd(layer.draw_buffer as u64), at, 0, 0);
    }
    0
}

/// In place of the title's direct compute dispatch on the main list `(context, x, y, z)`: [`before_dispatch`],
/// then the list's dispatch.
extern "system" fn compute_dispatch(ctx: u64, x: u32, y: u32, z: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    // SAFETY: as `compute_flush`.
    unsafe {
        let list = list_of(layer, ctx);
        before_dispatch(layer, ctx);
        let dispatch: extern "system" fn(u64, u32, u32, u32) = std::mem::transmute(method(list, 0x70));
        dispatch(list, x, y, z);
    }
    0
}

/// The compute list of the context (acquired when it has none), and what the dispatches on it do before their
/// dispatch: the engine's callback is run on bits 40, 41 of the pending mask, and the list's compute state is
/// flushed when anything is pending (with those bits and no callback, always). `after_first`: one of them calls
/// the list's after-flush before all that.
#[inline(always)]
unsafe fn before_list_dispatch(layer: &Layer, ctx: u64, after_first: bool) -> u64 {
    // SAFETY: by the caller: the title's context on the thread that records into it.
    unsafe {
        let f = &layer.compute[1];
        let mut list: u64 = rd(ctx + f.list);
        if list == 0 {
            let acquire: extern "system" fn(u64) -> u64 = std::mem::transmute(f.acquire);
            acquire(ctx + f.block);
            list = rd(ctx + f.list);
        }
        if after_first {
            let after: extern "system" fn(u64) -> u64 = std::mem::transmute(f.after);
            after(ctx + f.block);
        }
        let mut pending: u64 = rd(ctx + PENDING);
        let mut flush = false;
        if pending & 0x300_0000_0000 != 0 {
            let callback: usize = rd(ctx + CALLBACK);
            if callback == 0 {
                flush = true;
            } else {
                let counter = &*(rd::<u64>(ctx + CALLBACK_COUNT) as *const std::sync::atomic::AtomicU32);
                counter.fetch_add(0x400_0000, std::sync::atomic::Ordering::SeqCst);
                let callback: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(callback);
                callback(ctx, pending, rd(ctx + CALLBACK + 8));
                counter.fetch_sub(0x400_0000, std::sync::atomic::Ordering::SeqCst);
                pending = rd(ctx + PENDING);
            }
        }
        if flush || pending != 0 {
            compute_flush_as(ctx, f);
        }
        list
    }
}

/// In place of the title's three dispatches on the compute list: direct `(context, x, y, z)`, indirect at an
/// address `(context, address)` and indirect of an item `(context, item, offset)`.
extern "system" fn list_dispatch(ctx: u64, x: u32, y: u32, z: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    N[19].fetch_add(1, Relaxed);
    // SAFETY: as `compute_flush`.
    unsafe {
        let list = before_list_dispatch(layer, ctx, false);
        let dispatch: extern "system" fn(u64, u32, u32, u32) = std::mem::transmute(method(list, 0x70));
        dispatch(list, x, y, z);
    }
    0
}
extern "system" fn list_dispatch_at(ctx: u64, address: u64) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    N[19].fetch_add(1, Relaxed);
    // SAFETY: as `compute_flush`.
    unsafe {
        let list = before_list_dispatch(layer, ctx, false);
        let at = address.wrapping_sub(rd(layer.draw_base as u64));
        let dispatch: extern "system" fn(u64, u64, u32, u64, u64, u64, u64) = std::mem::transmute(method(list, 0x1E8));
        dispatch(list, rd(layer.list_signature as u64), 1, rd(layer.draw_buffer as u64), at, 0, 0);
    }
    0
}
extern "system" fn list_dispatch_item(ctx: u64, item: u64, offset: u32) -> u64 {
    let Some(layer) = LAYER.get() else { return 0 };
    N[19].fetch_add(1, Relaxed);
    // SAFETY: as `compute_flush`; `item` is the engine's argument object.
    unsafe {
        let list = before_list_dispatch(layer, ctx, true);
        let within = if rd::<u16>(item + 0x10) & 0x2040 != 0 { rd::<u32>(item + 0x14) } else { 0 };
        let dispatch: extern "system" fn(u64, u64, u32, u64, u64, u64, u64) = std::mem::transmute(method(list, 0x1E8));
        dispatch(list, rd(layer.list_signature as u64), 1, rd(item + 0x20), u64::from(within.wrapping_add(offset)), 0, 0);
    }
    0
}

/// Places ours over the title's draw routines and its two flushes in the image at `base`. Before the title runs.
// ---------------------------------------------------------------------------------------------------------
// The model draw.

/// `LARP_REMAKE_MODEL` (with `LARP_REMAKE=1`; off by default): `1`, the title's loop over a model's sub-meshes
/// (`+0x43c5df0` with the one sub-mesh `+0x43c6070` inside it) runs as [`model_range`]. `check`: the title's own
/// runs, and for the ranges ours can foretell without calling anything (no visibility, effect, index or pass
/// callback installed, not the tessellated kind) the sub-meshes it sends on are compared with ours.
fn model_mode() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LARP_REMAKE_MODEL").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("check") => 2,
        _ => 0,
    })
}

const MODEL_RANGE: usize = 0x43C_5DF0; // (model, pass kind, first, end, shader group, bucket mask)
const MODEL_RANGE_END: usize = 0x43C_6070;
const MODEL_PASSES: usize = 0x4E7_E620; // (material, pass kind, model, sub-mesh): the technique's passes, bind, draw
const MODEL_PASSES_END: usize = 0x4E7_EE50;
const MODEL_TESSELLATE: usize = 0x325_A1D0; // (material, geometry, kind) -> kind to draw with (10h: not now)

/// The title's functions as they were: the range loop, the passes.
static MODEL_WAS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];
/// Ranges walked by ours; sub-meshes sent on; (`check`) ranges foretold, ranges not foretold, ranges that
/// differed.
static MODELS: [Count; 5] = counts(62);

thread_local! {
    /// `check`: what the title's passes function was called with inside the title's range loop, and what ours
    /// foretold: (material, kind, model, sub-mesh).
    static MODEL_SEEN: std::cell::RefCell<(Vec<[u64; 4]>, Vec<[u64; 4]>, u32)> = const { std::cell::RefCell::new((Vec::new(), Vec::new(), 0)) };
}

/// The title's loop over the sub-meshes `first..end` of `model` for one pass kind, as its `+0x43c5df0` and
/// `+0x43c6070` do it (read from both). `t`: the title's thread
/// block. For each sub-mesh that is to be drawn `emit(material, kind, sub-mesh)` is called, in the title's order.
/// - The model's render mask (`byte +34h`) against the phase bits of `mask`.
/// - Visibility `[t+1200h]` (only with a box array, `[model+18h]`): once with the array (0: nothing; 2: all,
///   and no more asking), then per sub-mesh with box `i + 1` (32 bytes each).
/// - The material: the override `[t+1298h]`, or the shader group's (`[group+10h]`) by the sub-mesh's shader
///   index (`word [[model+20h] + 2i]`). The bucket bits are the override's (`+3Ch`) unless its `byte +38h` bit 0
///   is set or they are all ones, else the sub-mesh's own material's; a draw needs a bucket bit (low byte) and
///   a phase bit (100h and up) in common with `mask`.
/// - The filters `[t+1118h](effect)`, `[t+1218h](sub-mesh)`; `[t+1138h]`: only that sub-mesh.
/// - A geometry whose `dword +30h & C0h` is 40h is left out; 80h: drawn as sub-mesh `i + 1`.
/// - Kind 4 (tessellated): the pass remap `[t+1128h](material, model, geometry, &sub-mesh, &kind)` (sub-mesh
///   -1: left out), then the title's tessellation step gives the kind (10h: not now).
/// `real` false: nothing is called; false is the answer where something would have had to be.
#[inline(always)]
unsafe fn model_walk(base: usize, t: u64, model: u64, kind: u32, first: i32, end: i32, group: u64, mask: u32, real: bool, emit: &mut dyn FnMut(u64, u32, u32)) -> bool {
    // SAFETY: by the caller: the title's model, shader group and thread block, on the thread that draws them.
    unsafe {
        if mask >> 8 & u32::from(rd::<u8>(model + 0x34)) == 0 {
            return true;
        }
        let boxes: u64 = rd(model + 0x18);
        let mut visible: usize = if boxes != 0 { rd(t + 0x1200) } else { 0 };
        if visible != 0 {
            if !real {
                return false;
            }
            let ask: extern "system" fn(u64) -> u32 = std::mem::transmute(visible);
            match ask(boxes) {
                0 => return true,
                2 => visible = 0,
                _ => {}
            }
        }
        let own = |i: u64| -> u64 { rd(rd::<u64>(group + 0x10) + 8 * u64::from(rd::<u16>(rd::<u64>(model + 0x20) + 2 * i))) };
        let passes = |bits: u32| bits & mask >= 0x100 && (bits & mask) as u8 != 0;
        let over: u64 = rd(t + 0x1298);
        let over_bits: u32 = if over != 0 && rd::<u8>(over + 0x38) & 1 == 0 { rd(over + 0x3C) } else { u32::MAX };
        let tessellate: extern "system" fn(u64, u64, u32) -> u32 = std::mem::transmute(base + MODEL_TESSELLATE);
        if rd::<u16>(model + 0x36) == 1 {
            let material = if over != 0 { over } else { own(0) };
            if !passes(if over_bits != u32::MAX { over_bits } else { rd(own(0) + 0x3C) }) {
                return true;
            }
            let index_filter: usize = rd(t + 0x1218);
            if index_filter != 0 {
                if !real {
                    return false;
                }
                let ask: extern "system" fn(u32) -> u8 = std::mem::transmute(index_filter);
                if ask(0) == 0 {
                    return true;
                }
            }
            let mut drawn = kind;
            if kind == 4 {
                if !real {
                    return false;
                }
                let geometry: u64 = rd(rd::<u64>(model + 8));
                let (mut index, mut remapped) = (0u32, kind);
                let remap: usize = rd(t + 0x1128);
                if remap != 0 {
                    let remap: extern "system" fn(u64, u64, u64, *mut u32, *mut u32) -> u64 = std::mem::transmute(remap);
                    remap(material, model, geometry, &mut index, &mut remapped);
                    if index == u32::MAX {
                        return true;
                    }
                }
                drawn = tessellate(material, geometry, remapped);
                if drawn == 0x10 {
                    return true;
                }
            }
            emit(material, drawn, 0);
            return true;
        }
        let mut one = |i: u32| -> bool {
            let geometry: u64 = rd(rd::<u64>(model + 8) + 8 * u64::from(i));
            let flags: u32 = rd(geometry + 0x30);
            if flags & 0xC0 == 0x40 {
                return true;
            }
            if visible != 0 {
                let ask: extern "system" fn(u64) -> u32 = std::mem::transmute(visible);
                if ask(rd::<u64>(model + 0x18) + (u64::from(i) << 5) + 0x20) == 0 {
                    return true;
                }
            }
            let over: u64 = rd(t + 0x1298);
            let material = if over != 0 { over } else { own(u64::from(i)) };
            let effect_filter: usize = rd(t + 0x1118);
            if effect_filter != 0 {
                if !real {
                    return false;
                }
                let ask: extern "system" fn(u64) -> u8 = std::mem::transmute(effect_filter);
                if ask(rd(material)) == 0 {
                    return true;
                }
            }
            if !passes(if over_bits != u32::MAX { over_bits } else { rd(own(u64::from(i)) + 0x3C) }) {
                return true;
            }
            let index_filter: usize = rd(t + 0x1218);
            if index_filter != 0 {
                if !real {
                    return false;
                }
                let ask: extern "system" fn(u32) -> u8 = std::mem::transmute(index_filter);
                if ask(i) == 0 {
                    return true;
                }
            }
            let (mut index, mut drawn) = (i, kind);
            if kind == 4 {
                if !real {
                    return false;
                }
                let mut remapped = kind;
                let remap: usize = rd(t + 0x1128);
                if remap != 0 {
                    let remap: extern "system" fn(u64, u64, u64, *mut u32, *mut u32) -> u64 = std::mem::transmute(remap);
                    remap(material, model, geometry, &mut index, &mut remapped);
                    if index == u32::MAX {
                        return true;
                    }
                }
                drawn = tessellate(material, geometry, remapped);
                if drawn == 0x10 {
                    return true;
                }
            } else if flags & 0xC0 == 0x80 {
                index = i.wrapping_add(1);
            }
            emit(material, drawn, index);
            true
        };
        let only: u32 = rd(t + 0x1138);
        if only != u32::MAX {
            return one(only);
        }
        let mut i = first;
        while i < end {
            if !one(i as u32) {
                return false;
            }
            i += 1;
        }
        true
    }
}

/// In place of the title's range loop `+0x43c5df0` ([`model_walk`]): each sub-mesh to draw goes to the title's
/// passes function, with the sub-mesh's number noted in the thread block (`[t+1210h]`) as the title notes it.
extern "system" fn model_range(model: u64, kind: u32, first: i32, end: i32, group: u64, mask: u32) -> u64 {
    let base = MATERIAL_BASE.load(Relaxed);
    // (`title_tls_block` gives `None` off a title thread; these run on its drawing threads only.)
    let t = crate::hooks::title_tls_block().expect("the title's thread block on its drawing thread") as u64;
    MODELS[0].fetch_add(1, Relaxed);
    // SAFETY: the title's arguments on its drawing thread; its passes function at its place in this build.
    unsafe {
        let passes: extern "system" fn(u64, u32, u64, u32) -> u64 = std::mem::transmute(MODEL_WAS[1].load(Relaxed).max(base + MODEL_PASSES));
        model_walk(base, t, model, kind, first, end, group, mask, true, &mut |material, drawn, index| {
            MODELS[1].fetch_add(1, Relaxed);
            wr(t + 0x1210, index);
            passes(material, drawn, model, index);
        });
    }
    0
}

/// `LARP_REMAKE_MODEL=check`: the title's range loop runs; what ours foretells is compared with what the
/// title's sends to its passes function ([`model_passes_seen`]).
extern "system" fn model_range_checked(model: u64, kind: u32, first: i32, end: i32, group: u64, mask: u32) -> u64 {
    let base = MATERIAL_BASE.load(Relaxed);
    // (`title_tls_block` gives `None` off a title thread; these run on its drawing threads only.)
    let t = crate::hooks::title_tls_block().expect("the title's thread block on its drawing thread") as u64;
    let mut ours = Vec::new();
    // SAFETY: as [`model_range`]; nothing of the title's is called (`real` false).
    let foretold = unsafe { model_walk(base, t, model, kind, first, end, group, mask, false, &mut |material, drawn, index| ours.push([material, u64::from(drawn), model, u64::from(index)])) };
    let start = MODEL_SEEN.with_borrow_mut(|s| {
        s.2 += 1;
        s.0.len()
    });
    // SAFETY: the title's function as it was, with its arguments.
    let was: extern "system" fn(u64, u32, i32, i32, u64, u32) -> u64 = unsafe { std::mem::transmute(MODEL_WAS[0].load(Relaxed)) };
    let result = was(model, kind, first, end, group, mask);
    MODEL_SEEN.with_borrow_mut(|s| {
        s.2 -= 1;
        let n = MODELS[0].fetch_add(1, Relaxed) + 1;
        if foretold {
            MODELS[2].fetch_add(1, Relaxed);
            if s.0[start..] != ours[..] && MODELS[4].fetch_add(1, Relaxed) < 8 {
                tracing::error!(kind, first, end, "LARP_REMAKE_MODEL=check: the title's range sent {:x?}, ours foretold {:x?}", &s.0[start..], ours);
            }
        } else {
            MODELS[3].fetch_add(1, Relaxed);
        }
        MODELS[1].fetch_add((s.0.len() - start) as u64, Relaxed);
        s.0.truncate(start);
        if n.is_multiple_of(1 << 20) {
            tracing::info!(
                "bandaid remake (LARP_REMAKE_MODEL=check): {} sub-mesh ranges, {} sub-meshes sent on; {} ranges foretold with nothing called, {} not (a callback or the tessellated kind), {} foretold wrongly",
                n,
                MODELS[1].load(Relaxed),
                MODELS[2].load(Relaxed),
                MODELS[3].load(Relaxed),
                MODELS[4].load(Relaxed)
            );
        }
    });
    result
}

/// `LARP_REMAKE_MODEL=check`: the title's passes function, noted while its range loop runs.
extern "system" fn model_passes_seen(material: u64, kind: u32, model: u64, index: u32) -> u64 {
    MODEL_SEEN.with_borrow_mut(|s| {
        if s.2 != 0 {
            s.0.push([material, u64::from(kind), model, u64::from(index)]);
        }
    });
    // SAFETY: the title's function as it was, with its arguments.
    let was: extern "system" fn(u64, u32, u64, u32) -> u64 = unsafe { std::mem::transmute(MODEL_WAS[1].load(Relaxed)) };
    was(material, kind, model, index)
}

/// Puts [`model_range`] (or the checking pair) in place.
fn model_place(base: usize) {
    let mode = model_mode();
    if mode == 0 {
        return;
    }
    let ours: &[(&str, usize, usize, usize, &AtomicUsize)] = if mode == 1 {
        &[("the model's sub-mesh loop", MODEL_RANGE, MODEL_RANGE_END, model_range as *const () as usize, &MODEL_WAS[0])]
    } else {
        &[
            ("the model's sub-mesh loop (checked)", MODEL_RANGE, MODEL_RANGE_END, model_range_checked as *const () as usize, &MODEL_WAS[0]),
            ("the technique's passes (noted)", MODEL_PASSES, MODEL_PASSES_END, model_passes_seen as *const () as usize, &MODEL_WAS[1]),
        ]
    };
    for &(name, rva, end, hook, was) in ours {
        // SAFETY: the places are of this exact image (the layer was found by its hash), no title code runs yet.
        match unsafe { larp_loader::detour_found(base + rva, base + end, hook, was) } {
            Ok(()) => tracing::info!("bandaid remake (LARP_REMAKE_MODEL): {name} at title+{rva:#x} replaced by ours"),
            Err(e) => tracing::error!("bandaid remake (LARP_REMAKE_MODEL): {name} at title+{rva:#x} not replaced: {e}"),
        }
    }
}

/// `LARP_REMAKE_MATERIAL=1` (with `LARP_REMAKE=1`; off by default): the title's material bind runs as
/// [`material_bind`].
pub(crate) fn material_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| on() && std::env::var("LARP_REMAKE_MATERIAL").is_ok_and(|v| v.trim() == "1")) && MATERIAL_BASE.load(Relaxed) != 0
}

/// The image's base once [`place`] ran for the build the places below were read from.
static MATERIAL_BASE: AtomicUsize = AtomicUsize::new(0);
/// Material binds by ours; textures it looked at and textures it changed; constant blocks it bound.
static MATERIALS: [Count; 4] = counts(67);
/// [`block_kept`]: constant blocks bound, those the slot held already, and (`check`) those whose record the
/// title's bind then changed.
static KEPT_BLOCKS: [Count; 3] = counts(71);

/// `LARP_REMAKE_KEEP` (with `LARP_REMAKE_MATERIAL=1`; off by default): `1`, a material's constant block that its
/// slot holds already is not bound again, so the slot's table is not marked changed and is not filled again for
/// a draw of the same material (the title binds every block at every item, which on the console writes a few
/// words and here makes the whole table anew). `check`: bound all the same, and the slot's record compared
/// before and after for the binds that would have been left out.
fn keep_mode() -> u8 {
    static ON: OnceLock<u8> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("LARP_REMAKE_KEEP").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("check") => 2,
        _ => 0,
    })
}

/// Whether the third-class slot of `word` (`slot * 4 + table`) of `ctx` holds the constant block of `size`
/// bytes at `address` already, exactly as the title's bind (`+0x4da8e30` > `+0x4da8e70`, then `+0x4da8e20`) and
/// the binder's clearing of the pending mark would leave it: the slot's view is its own record
/// (`ctx + 7440h + 64 * slot`, pointed at from `ctx + 5540h + 8 * slot`) with the block's size (`+8`, in 16s),
/// kind (`+0Ch`, low 12 bits 10h), place in the heap (`+14h`) and no memory of its own (`+20h`); the slot
/// tracks no memory (`ctx + DB40h + 8 * slot`) and has nothing pending (`ctx + 70C0h + 2 * slot`). Then binding
/// it again changes nothing but the table's changed bit.
#[inline(always)]
unsafe fn block_kept(base: usize, ctx: u64, word: u64, address: u64, size: u64) -> bool {
    // SAFETY: by the caller: the title's context on its recording thread.
    unsafe {
        let slot = word >> 2;
        let own = ctx + 0x7440 + 64 * slot;
        let place = (address as u32).wrapping_sub(rd::<u64>((base + MAT_HEAP_BASE) as u64) as u32);
        rd::<u64>(ctx + 0x5540 + 8 * slot) == own
            && rd::<u32>(own + 8) == (size >> 4) as u32
            && rd::<u16>(own + 0xC) & 0xFFF == 0x10
            && rd::<u32>(own + 0x14) == place
            && rd::<u64>(own + 0x20) == 0
            && rd::<u64>(ctx + 0xDB40 + 8 * slot) == 0
            && rd::<u16>(ctx + 0x70C0 + 2 * slot) == 0
    }
}

/// A constant block into its slot for [`material_bind`]: the title's bind, its release of the slot's tracked
/// memory and the pending mark cleared, unless the slot holds the block already ([`keep_mode`], [`block_kept`]).
#[inline(always)]
unsafe fn bind_block(base: usize, ctx: u64, word: u64, address: u64, size: u64) {
    // SAFETY: by the caller.
    unsafe {
        let mode = keep_mode();
        let n = KEPT_BLOCKS[0].fetch_add(1, Relaxed) + 1;
        let kept = mode != 0 && block_kept(base, ctx, word, address, size);
        if kept {
            KEPT_BLOCKS[1].fetch_add(1, Relaxed);
        }
        if n.is_multiple_of(1 << 22) {
            tracing::info!(
                "bandaid remake (LARP_REMAKE_KEEP): {} constant blocks bound by materials, {} held by their slot already ({:.1}%), {} of those changed by the title's bind (check)",
                n,
                KEPT_BLOCKS[1].load(Relaxed),
                KEPT_BLOCKS[1].load(Relaxed) as f64 * 100.0 / n as f64,
                KEPT_BLOCKS[2].load(Relaxed)
            );
        }
        if kept && mode == 1 {
            return;
        }
        let record = ctx + 0x7440 + 64 * (word >> 2);
        let before: Option<([u64; 8], [u64; 4])> = kept.then(|| (rd(record), rd(rd::<u64>(record + 0x38))));
        let block_fn: extern "system" fn(u64, u64, u64, u64) -> u64 = std::mem::transmute(base + MAT_BLOCK);
        let block_done: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(base + MAT_BLOCK_DONE);
        block_fn(ctx, word, address, size);
        block_done(ctx, word, 0);
        wr(ctx + 0x70C0 + 2 * (word >> 2), 0u16);
        if let Some(before) = before {
            let after: ([u64; 8], [u64; 4]) = (rd(record), rd(rd::<u64>(record + 0x38)));
            if after != before && KEPT_BLOCKS[2].fetch_add(1, Relaxed) < 8 {
                tracing::error!(word, size, "LARP_REMAKE_KEEP=check: a block its slot held was changed by the bind: {before:x?} -> {after:x?}");
            }
        }
    }
}

// What the material bind uses (rvas; read from the title's `+0x4da8bd0`).
const MAT_HEAP_BASE: usize = 0x75D_F140; // qword: what a block's address is counted from
const MAT_DEFAULT_SLOT: usize = 0x760_E1E2; // word: the slot word of a material's table bound as a buffer
const MAT_STAMP: usize = 0xA94_37AC; // dword: the frame's stamp, written beside each block bound
const MAT_CONSTANTS: usize = 0x4DA_1210; // (context, &dwords, count, slot): graphics root constants
const MAT_CONSTANTS_COMPUTE: usize = 0x4E8_9080; // the same for compute
const MAT_BLOCK: usize = 0x4DA_8E30; // (context, slot word, address, bytes): a constant block into its slot
const MAT_BLOCK_DONE: usize = 0x4DA_8E20; // (context, slot word, 0): lets go of the slot's tracked memory
const MAT_VIEW_DONE: usize = 0x4D9_DCB0; // (context, slot word, 0): the same for a view slot
const MAT_RESOURCE: usize = 0x4EE_12A0; // (the material's resources, index) -> the view to bind

/// In place of the title's material bind `(material, context, descriptor)`, `+0x4da8bd0`. The descriptor is
/// bytes: `[0]` the root constant slot the material's table goes to as an offset in the heap (bit 7: a compute
/// one; FFh: none, and then with `[1]` set the table is bound as a constant block of `[shader + CFDh] * 4`
/// bytes in the default slot), `[2]` the count of textures and their indices, then the count of constant blocks
/// and their indices. `material`: `[+0]` -> the shader's description -> (`[+0]` -> a byte, the table's index
/// among the blocks; `+18h` the blocks' sizes and `+28h` their slot words, `+30h` the textures' slot words, words
/// by index); `[+10h]` its resources; `[+30h]` its blocks, 16 bytes each (address, stamp). A slot word is
/// `slot * 4 + table`. Every block bound has the frame's stamp written beside it. The functions it calls are
/// the title's.
pub(crate) extern "system" fn material_bind(material: usize, ctx: usize, descriptor: usize) -> u64 {
    let base = MATERIAL_BASE.load(Relaxed);
    let (material, ctx64, mut at) = (material as u64, ctx as u64, descriptor as u64);
    // SAFETY: the title's material, context and descriptor, as its own function is given them; its functions
    // at their places in the build these were read from.
    unsafe {
        let at_base = |rva: usize| (base + rva) as u64;
        let stamp = |index: u64| wr(rd::<u64>(material + 0x30) + 16 * index + 8, u64::from(rd::<u32>(at_base(MAT_STAMP))));
        let table_index = || u64::from(rd::<u8>(rd::<u64>(rd::<u64>(material))));
        MATERIALS[0].fetch_add(1, Relaxed);
        let b0: u8 = rd(at);
        if b0 != 0xFF {
            let index = table_index();
            let address: u64 = rd(rd::<u64>(material + 0x30) + 16 * index);
            let offset = address.wrapping_sub(rd::<u64>(at_base(MAT_HEAP_BASE))) as u32;
            let set: extern "system" fn(u64, *const u32, u32, u32) -> u64 =
                std::mem::transmute(base + if b0 & 0x80 == 0 { MAT_CONSTANTS } else { MAT_CONSTANTS_COMPUTE });
            set(ctx64, &offset, 1, u32::from(b0 & 0x7F));
            stamp(table_index());
        } else if rd::<u8>(at + 1) != 0 {
            let shader: u64 = rd(material);
            let dwords = u64::from(rd::<u8>(shader + 0xCFD));
            let word = u64::from(rd::<u16>(at_base(MAT_DEFAULT_SLOT)));
            if dwords != 0 && word != 0 {
                let address: u64 = rd(rd::<u64>(material + 0x30) + 16 * table_index());
                bind_block(base, ctx64, word, address, dwords * 4);
            }
            stamp(table_index());
        }
        let textures = u64::from(rd::<u8>(at + 2));
        at += 3;
        if textures != 0 {
            let resource: extern "system" fn(u64, u64) -> u64 = std::mem::transmute(base + MAT_RESOURCE);
            let view_done: extern "system" fn(u64, u64, u64) -> u64 = std::mem::transmute(base + MAT_VIEW_DONE);
            for _ in 0..textures {
                let index = u64::from(rd::<u8>(at));
                let view = resource(rd::<u64>(material + 0x10), index);
                let word = u64::from(rd::<u16>(rd::<u64>(rd::<u64>(rd::<u64>(material)) + 0x30) + 2 * index));
                if word != 0 {
                    MATERIALS[1].fetch_add(1, Relaxed);
                    let slot = word >> 2;
                    if rd::<u64>(ctx64 + 0x40 + 8 * slot) != view {
                        MATERIALS[2].fetch_add(1, Relaxed);
                        wr(ctx64 + 0x40 + 8 * slot, view);
                        wr(ctx64 + PENDING, rd::<u64>(ctx64 + PENDING) | 1u64 << (word & 3));
                        view_done(ctx64, word, 0);
                        wr(ctx64 + 0x6200 + 2 * slot, 0u16);
                    }
                }
                at += 1;
            }
        }
        let blocks = u64::from(rd::<u8>(at));
        for k in 0..blocks {
            let index = u64::from(rd::<u8>(at + 1 + k));
            let shader: u64 = rd(rd::<u64>(material));
            let size = u64::from(rd::<u16>(rd::<u64>(shader + 0x18) + 2 * index));
            if size != 0 {
                let word = u64::from(rd::<u16>(rd::<u64>(shader + 0x28) + 2 * index));
                if word != 0 {
                    MATERIALS[3].fetch_add(1, Relaxed);
                    let address: u64 = rd(rd::<u64>(material + 0x30) + 16 * index);
                    bind_block(base, ctx64, word, address, size);
                }
            }
            stamp(index);
        }
    }
    0
}

pub fn place(blake3_hex: &str, base: usize) {
    if !on() {
        return;
    }
    let Some(layer) = larp_game::hooks::hooks(blake3_hex).and_then(|h| h.descriptor_tables).and_then(|t| t.layer) else {
        tracing::error!("bandaid remake (LARP_REMAKE=1): no layer known for this build; nothing replaced");
        return;
    };
    MATERIAL_BASE.store(base, Relaxed);
    model_place(base);
    if queue_on() {
        larp_hle::listhold::set_break(queue_break);
        // SAFETY: as the places above.
        match unsafe { larp_loader::detour_found(base + WALK_AT, base + WALK_END, walk_queued as *const () as usize, &WALK_WAS) } {
            Ok(()) => tracing::info!("bandaid remake (LARP_REMAKE_QUEUE): the draw-list walk at title+{WALK_AT:#x} runs with its draws held and sent in pipeline order"),
            Err(e) => tracing::error!("bandaid remake (LARP_REMAKE_QUEUE): the draw-list walk not taken: {e}"),
        }
    }
    let _ = LAYER.set(Layer {
        acquire_list: base + layer.acquire_list,
        after_flush: base + layer.after_flush,
        pipeline_lookup: base + layer.pipeline_lookup,
        draw_buffer: base + layer.draw_buffer,
        draw_base: base + layer.draw_base,
        table_memory: base + layer.table_memory,
        fill: base + layer.fill,
        mask_const: base + layer.mask_const,
        signature: base + layer.signature,
        dispatch_signature: base + layer.dispatch_signature,
        signature_b: base + layer.signature_b,
        signature_c: base + layer.signature_c,
        handle_delta: base + layer.handle_delta,
        quad_indices: base + layer.quad_indices,
        fan_indices: base + layer.fan_indices,
        list_signature: base + layer.list_signature,
        empty: [base + layer.empty[0], base + layer.empty[1], base + layer.empty[2]],
        format_bits: base + layer.format_bits,
        format_element: base + layer.format_element,
        format_pair: base + layer.format_pair,
        moved: base + layer.moved,
        ring_memory: base + layer.ring_memory,
        track_slot: base + layer.track_slot,
        fills: [
            FillAt { which: 0, block: BLOCK, pending1: 0xC580, views1: 0x1_2740, views2: 0xEDC0, pending3: 0xB6C0, views3: 0xD240, make1: base + layer.makers[0], make3: base + layer.makers[1] },
            FillAt { which: 1, block: 0x1_2300, pending1: 0xC100, views1: 0x1_22C0, views2: 0xE940, pending3: 0xB240, views3: 0xCDC0, make1: base + layer.makers[2], make3: base + layer.makers[3] },
        ],
        compute: [
            Flavor {
                main: true,
                list: LIST,
                block: BLOCK,
                pipeline: PIPELINE_STATE,
                signature: 0x3_2150,
                given: TABLES_GIVEN,
                bound: 0x4_79E0,
                mask: MASK + 8,
                constants: 0x4_75A0,
                acquire: base + layer.acquire_list,
                after: base + layer.after_flush,
                table_memory: base + layer.table_memory,
                fill: base + layer.fill,
                handle_delta: base + layer.handle_delta,
                count: 12,
            },
            Flavor {
                main: false,
                list: 0x1_2348,
                block: 0x1_2300,
                pipeline: 0x3_1CC8,
                signature: 0x3_1CD0,
                given: 0x3_1CE0,
                bound: 0x3_1D00,
                mask: PENDING,
                constants: 0x4_7120,
                acquire: base + layer.compute_list_acquire,
                after: base + layer.compute_list_after,
                table_memory: base + layer.compute_list_memory,
                fill: base + layer.compute_list_fill,
                handle_delta: base + layer.handle_delta,
                count: 16,
            },
        ],
    });
    let ours = [
        ("draw_indirect_a", layer.draw_a, draw_indirect_a as *const () as usize),
        ("flush of bindings", layer.flush_bindings, flush_bindings as *const () as usize),
        ("the mesh draw", layer.draw_mesh, draw_mesh as *const () as usize),
        ("the indirect draw at an address", layer.draw_at, draw_indirect_at as *const () as usize),
        ("flush of state", layer.flush_state, flush_state as *const () as usize),
        ("the compute flush", layer.compute_flush, compute_flush as *const () as usize),
        ("the indirect compute dispatch", layer.compute_dispatch, compute_dispatch_indirect as *const () as usize),
        ("the indexed draw", layer.draw_indexed, draw_indexed as *const () as usize),
        ("the indirect draw of an item, second signature", layer.draw_item_b, draw_item_b as *const () as usize),
        ("the indirect draw at an address, second signature", layer.draw_at_b, draw_at_b as *const () as usize),
        ("the indirect draw of an item, third signature", layer.draw_item_c, draw_item_c as *const () as usize),
        ("the indirect draw at an address, third signature", layer.draw_at_c, draw_at_c as *const () as usize),
        ("the indirect compute dispatch at an address", layer.compute_dispatch_at, compute_dispatch_at as *const () as usize),
        ("the compute flush on the compute list", layer.compute_list_flush, compute_list_flush as *const () as usize),
        ("the plain draw", layer.draw_plain, draw_plain as *const () as usize),
        ("the indexed draw of one instance", layer.draw_indexed_one, draw_indexed_one as *const () as usize),
        ("the direct compute dispatch", layer.compute_dispatch_direct, compute_dispatch as *const () as usize),
        ("the direct dispatch on the compute list", layer.list_dispatch, list_dispatch as *const () as usize),
        ("the indirect dispatch at an address on the compute list", layer.list_dispatch_at, list_dispatch_at as *const () as usize),
        ("the indirect dispatch of an item on the compute list", layer.list_dispatch_item, list_dispatch_item as *const () as usize),
    ];
    for ((name, f, hook), was) in ours.into_iter().zip(&WAS) {
        // SAFETY: the table is for this exact image (its hash), mapped at `base`, and no title code runs yet.
        match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, was) } {
            Ok(()) => tracing::info!("bandaid remake (LARP_REMAKE=1): {name} at title+{:#x} replaced by ours", f.rva),
            Err(e) => tracing::error!("bandaid remake (LARP_REMAKE=1): {name} at title+{:#x} not replaced: {e}", f.rva),
        }
    }
    if bind_mode() != 0 {
        let binders = [
            ("the slot binder of a buffer", layer.bind_buffer[0], bind_buffer_graphics as *const () as usize),
            ("the slot binder of a buffer on the compute list", layer.bind_buffer[1], bind_buffer_compute as *const () as usize),
        ];
        for ((name, f, hook), was) in binders.into_iter().zip(&WAS[WAS_BIND..]) {
            // SAFETY: as above.
            match unsafe { larp_loader::detour(base + f.rva, f.entry, f.rip_relative, hook, was) } {
                Ok(()) => tracing::info!("bandaid remake (LARP_REMAKE_BIND): {name} at title+{:#x} replaced by ours", f.rva),
                Err(e) => tracing::error!("bandaid remake (LARP_REMAKE_BIND): {name} at title+{:#x} not replaced: {e}", f.rva),
            }
        }
    }
}
