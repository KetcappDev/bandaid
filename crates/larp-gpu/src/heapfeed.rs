//! The title's graphics heap as one buffer in the card's memory, fed from
//! title memory at the moments the title states a range of it written.
//!
//! Title memory stays what the title reads and writes. The heap's title
//! buffer (the title's resource over its transient pool, frame heaps and
//! pools) gets one buffer in the card's memory, which shaders bind and
//! which is the layer's only copy of it (`crate::shadow`, the fed heap).
//! Its whole range goes up once when it is made ([`fill`]). After that the
//! title-side hooks call [`written`] with each range the title announces:
//! the bytes are taken from title memory into upload memory at once, on the
//! caller's thread, and a copy of them into the card buffer is queued.
//! Ahead of every host submission the copies queued so far go to the copy
//! queue (`crate::host`, `Host::copy_send`), and the submission's queue
//! waits for them (`Host::behind_copies`). Nothing comes back from the card
//! and nothing is compared: the card's own writes live in the card buffer
//! alone, and the ranges the card alone writes (the title's frame heaps 4
//! and 5, [`cards_own`]) are never a copy's destination.
//!
//! The feed knows nothing of the title's structures: the hooks turn the
//! title's calls into byte ranges.
//!
//! The feed's lock protects what the feed holds; upload memory is made with
//! no lock held, since every submission takes the lock, and the range it
//! was made for is worked out again under the lock before it is cut
//! (`Feed`).
//!
//! Diagnostics builds, `LARP_HEAP_CHECK=1`: the feed keeps a model in
//! the PC's memory of every byte it queued, the first fill's included, and
//! at each flip ([`flipped`]) compares title memory with it over the heap's
//! range but the transient pool ([`transient_pool`]), whose pages of
//! contexts still recording differ rightly. A difference is a CPU write no
//! announcement carried; one in the card's own ranges is a CPU write where
//! the design has the CPU write nothing. And at each list's submission
//! ([`Reads`]) it compares title memory with the model over the ranges of
//! the heap the list's binds read, the transient pool's included: a
//! difference there is bytes a list is sent to read that had not gone up
//! as they are, announced after the list or written after their
//! announcement.
//!
//! Such a difference is one of three things, which the submission alone
//! cannot tell apart: bytes the title wrote for the list's frame and
//! announced only after the submission (the card is stale for the list);
//! bytes inside a wide view that no shader of the list reads; bytes the
//! title already wrote for a later frame, or a list submitted late (a part
//! a queue held behind a wait). So each differing range is said with the
//! list's host queue, whether it is a released part, how many frame-heap
//! flips lie between the recording of its binds and its submission, the
//! program whose bind asked and the runs of differing bytes in it (where in
//! a view they lie); and it is followed ([`Follow`]) to the announcements
//! that cover its runs afterwards: which announcement, before the list's
//! flight landed or by which flip, and whether it carried the bytes the
//! list was sent beside, or never within [`FOLLOW_FLIPS`] flips.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::{CopyClass, CopyUp};
use crate::shadow::Shadow;
use crate::staging::{Made, Piece, Staging, Want};

mod fastcopy;
mod keep;
pub(crate) mod spans;
pub(crate) use spans::{card_writes, card_writes_buffer, regions_on};
pub(crate) use keep::keep as keep_upload;

/// Whether enqueue announcements are batched for [`written_all`]: `LARP_HEAPFEED_FAST_COPY` on and
/// `LARP_HEAPFEED_FAST_COPY_THREADS` above zero.
pub fn fast_copy_on() -> bool {
    fastcopy::on() && fastcopy::shared().has_helpers()
}

/// What the title's announcement was (for the counts only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A cache write-back of cached heap memory.
    WriteBack,
    /// The frame heaps' flip: what was allocated after the write-back job.
    Flip,
    /// A transient page released.
    TransientRelease,
    /// A kept transient page at a kick, up to its cursor.
    TransientKick,
    /// A transient page its context retired and still holds, at the enqueue
    /// of lists that read it.
    TransientRetired,
    /// The material constants pool.
    Material,
    /// The record pool.
    RecordPool,
    /// The instance lists a view's finish job fills (frame heap 5).
    InstanceLists,
    /// A write of the layer's own into title memory ([`layer_wrote`]).
    Layer,
}

#[cfg(feature = "diagnostics")]
impl Event {
    /// The announcement in words, for the check's lines.
    fn words(self) -> &'static str {
        match self {
            Event::WriteBack => "a cache write-back",
            Event::Flip => "the frame heaps' flip",
            Event::TransientRelease => "a transient release",
            Event::TransientKick => "a transient kick",
            Event::TransientRetired => "a retired transient page at an enqueue",
            Event::Material => "the material constants",
            Event::RecordPool => "the record pool",
            Event::InstanceLists => "a view's instance lists",
            Event::Layer => "a write of ours",
        }
    }
}

/// How many [`Event`]s there are.
const EVENTS: usize = 9;

/// Whether the title-side hooks are all in ([`hooked`]).
static HOOKED: AtomicBool = AtomicBool::new(false);

/// Whether the heap is not fed: said once, at the first ask for its title
/// buffer that finds it cannot be ([`feeding`], [`refused`]).
static NOT_FED: AtomicBool = AtomicBool::new(false);

/// The title-side hooks are all in: announcements will come. Without this
/// the heap is not fed.
pub fn hooked() {
    HOOKED.store(true, Ordering::Relaxed);
}

/// Whether the heap is fed here (or is to be, once its title buffer is
/// asked for): otherwise a hook has nothing to tell.
pub fn on() -> bool {
    HOOKED.load(Ordering::Relaxed) && !NOT_FED.load(Ordering::Acquire)
}

/// A title buffer `[start, start + len)` of the graphics heap is asked for
/// a copy (`crate::shadow`): whether the heap is fed. Says once why not.
pub(crate) fn feeding(start: u64, len: u64) -> bool {
    if NOT_FED.load(Ordering::Acquire) {
        return false;
    }
    if made() {
        return true;
    }
    if !HOOKED.load(Ordering::Relaxed) {
        refused(
            start,
            len,
            "the heap events' hooks, the title's statements that a range of the heap is written, are not all in \
             for this build (`apps/larp` `heap_events`)",
        );
        return false;
    }
    if !crate::titleviews::shown(start as usize, len as usize) {
        refused(start, len, "the runtime's views do not show all of its memory");
        return false;
    }
    true
}

/// The heap is not fed from now on, for `why`: each title buffer in it has
/// a host copy of its own, as other title memory (said once).
pub(crate) fn refused(start: u64, len: u64, why: &str) {
    if !NOT_FED.swap(true, Ordering::AcqRel) {
        tracing::warn!("the title's graphics heap {start:#x}+{len:#x} is not fed, its buffers have host copies of their own: {why}");
    }
}

/// Whether the card buffer is made ([`fill`]).
pub(crate) fn made() -> bool {
    RANGE[1].load(Ordering::Acquire) != 0
}

/// A title buffer `[start, start + len)` of the graphics heap that the fed
/// heap does not hold has a host copy of its own beside it (said once: the
/// heap has one title buffer over all of it, and that is what is fed).
pub(crate) fn beside(start: u64, len: u64) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::warn!(
            "the title's graphics heap: a title buffer {start:#x}+{len:#x} outside the fed heap's range has a host copy of its own (said once)"
        )
    });
}

/// A named part of the heap's title memory, `[from, to)`, for the check's
/// report ([`regions`]).
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub name: &'static str,
    pub from: usize,
    pub to: usize,
}

/// A copy queued: `len` bytes from `offset` of upload buffer `buffer` (cut
/// from arena `arena`, `crate::staging::Piece`), to offset `at` of the card
/// buffer.
pub(crate) struct Queued {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) offset: u64,
    pub(crate) arena: Option<usize>,
    pub(crate) at: u64,
    pub(crate) len: u64,
    pub(crate) inplace: bool,
    /// Whether this entry owns a standalone staging count in its arena (false
    /// for slices cut from an announcing thread's 64 KiB [`Tail`] chunk, which
    /// is released once via [`Feed::chunks`]).
    counted: bool,
}

/// Upload memory an announcing thread takes at once for its next copies
/// ([`Tail`]): one cut of the arena for many small announcements.
const CHUNK: u64 = 64 << 10;
/// An announcement of more than this is a piece of its own.
const CHUNK_PIECE_MOST: u64 = 16 << 10;
/// A thread's announcement that begins this many bytes or fewer behind the
/// end of its last one joins that one's copy, the bytes between taken from
/// title memory too ([`gap_most`]).
const GAP_MOST: u64 = 4096;
/// Copies queued after a thread's last one that are looked at for a join
/// ([`joins`]); with more, the announcement is a copy of its own.
const LOOK_BACK: usize = 64;

/// `LARP_OPT_FEED_MERGE=1`: opt-in 4 KiB per-thread gap coalescing on the
/// staged fed-heap fallback path (default OFF: bridging unannounced gaps can
/// copy stale or next-frame CPU memory over earlier snapshots; contiguous
/// `gap == 0` merging stays active).
fn opt_feed_merge() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("LARP_OPT_FEED_MERGE").ok().as_deref().map(str::trim),
            Some("1" | "true" | "on" | "yes")
        )
    })
}

fn gap_most() -> u64 {
    if opt_feed_merge() { GAP_MOST } else { 0 }
}

/// Whether an announcement of `[at, at + len)` (offsets in the card buffer)
/// joins the copy of `[last.0, last.0 + last.1)` its thread queued last.
fn joins(last: (u64, u64), mut later: impl ExactSizeIterator<Item = (u64, u64)>, at: u64, len: u64, gap: u64) -> Option<u64> {
    let end = last.0 + last.1;
    if at < end || at - end > gap || later.len() > LOOK_BACK {
        return None;
    }
    let to = at + len;
    later.all(|(a, n)| a >= to || a + n <= end).then_some(at - end)
}

#[derive(Clone, Copy)]
struct QueuedTake {
    src: usize,
    dst: *mut u8,
    len: usize,
    gap: usize,
}

impl QueuedTake {
    #[inline]
    fn run(self) {
        if self.gap == 0 {
            take(self.src, self.dst, self.len);
            return;
        }
        if crate::safecopy::copy_known(self.src as *const u8, self.dst, self.len) {
            return;
        }
        take(self.src, self.dst, self.gap);
        // SAFETY: inside the `len` bytes of upload memory.
        take(self.src + self.gap, unsafe { self.dst.add(self.gap) }, self.len - self.gap);
    }
}

struct Tail {
    generation: u64,
    arena: usize,
    offset: u64,
    data: *mut u8,
    len: u64,
    used: u64,
    entry: Option<usize>,
}

thread_local! {
    static TAIL: std::cell::RefCell<Tail> = const {
        std::cell::RefCell::new(Tail {
            generation: u64::MAX,
            arena: 0,
            offset: 0,
            data: std::ptr::null_mut(),
            len: 0,
            used: 0,
            entry: None,
        })
    };
}

/// The card buffer and what it is of.
struct Heap {
    /// Title memory `[start, end)`: the heap's title buffer.
    start: usize,
    end: usize,
    /// Its copy, the fed heap (`Shadow::fed`), which holds the card buffer.
    shadow: Arc<Shadow>,
    /// Persistently mapped ReBAR `GPU_UPLOAD` VRAM pointer (`0` when `DEFAULT`).
    mapped: usize,
}

/// What the feed holds, under one lock: an announcement takes its bytes and
/// queues its copy under it, so the copies are queued in the order the
/// bytes were taken, whatever threads announce.
///
/// The lock protects what the feed holds; the host's calls that make memory
/// (upload memory, `crate::staging`) are made with no lock held, since every
/// submission takes this lock ([`send`]). Where a range needs upload memory
/// not yet made, the announcement lets the lock go, has it made, takes the
/// lock again and goes on from that range ([`written`], [`fill`]).
struct Feed {
    heap: Option<Heap>,
    queued: Vec<Queued>,
    /// Arenas backing per-thread [`Tail`] chunks cut since the last drain.
    chunks: Vec<usize>,
    /// Generation incremented on each queue drain to invalidate thread [`Tail`]s.
    generation: u64,
    staging: Staging,
    /// The ranges the card alone writes, `[from, to)`, sorted and apart
    /// ([`cards_own`]).
    cards_own: Vec<(usize, usize)>,
    /// The heap's named parts ([`regions`]), for the check's report.
    #[cfg(feature = "diagnostics")]
    regions: Vec<Region>,
    /// With the check ([`check_on`]): the heap's bytes as the feed queued
    /// them, from the heap's start.
    #[cfg(feature = "diagnostics")]
    model: Option<Vec<u8>>,
    /// With the check: the differing ranges of lists' reads being followed
    /// to the announcements that cover them.
    #[cfg(feature = "diagnostics")]
    follow: Follow,
}

static FEED: Mutex<Feed> = Mutex::new(Feed {
    heap: None,
    queued: Vec::new(),
    chunks: Vec::new(),
    generation: 0,
    staging: Staging::new("upload memory of the fed graphics heap", uploads_made),
    cards_own: Vec::new(),
    #[cfg(feature = "diagnostics")]
    regions: Vec::new(),
    #[cfg(feature = "diagnostics")]
    model: None,
    #[cfg(feature = "diagnostics")]
    follow: Follow::new(),
});

/// Two-slot epoch flipped on drain (`SeqCst`) so ReBAR direct `written()` copies
/// and non-ReBAR staging copies run in parallel outside `FEED` while drains wait
/// only for copies from the drained epoch.
static EPOCH: AtomicUsize = AtomicUsize::new(0);
/// Generation bumped whenever [`cards_own`] updates so lock-free ReBAR writers
/// refresh their thread-local `CARDS_HERE` snapshot only once per frame flip.
static CARDS_GEN: AtomicU64 = AtomicU64::new(0);
static CARDS_SNAP: Mutex<Option<Arc<[(usize, usize)]>>> = Mutex::new(None);

thread_local! {
    static CARDS_HERE: std::cell::RefCell<(u64, Arc<[(usize, usize)]>)> =
        std::cell::RefCell::new((0, Arc::from([] as [(usize, usize); 0])));
}

/// `LARP_HEAPFEED_SHARD_INFLIGHT`: 16-shard cache-line-padded `IN_FLIGHT` epoch
/// counters + zero-`Arc::clone` `with_cards_own_here` on the ReBAR `written()`
/// fast path (eliminates 4 shared-cache-line `lock xadd`s/write across 8 workers).
/// Default ON; set `=0` to fall back to the single-line `IN_FLIGHT` + `Arc::clone`.
#[inline]
fn shard_inflight_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LARP_HEAPFEED_SHARD_INFLIGHT").ok().as_deref().map(str::trim),
            Some("0" | "false" | "off" | "no")
        )
    })
}

/// Calls `f` with this thread's cached snapshot of [`cards_own`] without taking
/// `FEED` and without cloning/dropping the shared `Arc` refcount cache line.
#[inline]
fn with_cards_own_here<R>(f: impl FnOnce(&[(usize, usize)]) -> R) -> R {
    let generation = CARDS_GEN.load(Ordering::Acquire);
    CARDS_HERE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.0 != generation {
            let snap = CARDS_SNAP
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| Arc::from([] as [(usize, usize); 0]));
            *slot = (generation, snap);
        }
        f(&slot.1)
    })
}

/// Returns this thread's cached snapshot of [`cards_own`] without taking `FEED`.
#[inline]
fn cards_own_here() -> Arc<[(usize, usize)]> {
    let generation = CARDS_GEN.load(Ordering::Acquire);
    CARDS_HERE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.0 != generation {
            let snap = CARDS_SNAP
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
                .unwrap_or_else(|| Arc::from([] as [(usize, usize); 0]));
            *slot = (generation, snap);
        }
        Arc::clone(&slot.1)
    })
}

/// Non-zero when the fed graphics heap is backed by persistently mapped ReBAR
/// `D3D12_HEAP_TYPE_GPU_UPLOAD` VRAM (`Shadow::fed_mapped`). Set once in [`fill`].
static MAPPED_BASE: AtomicUsize = AtomicUsize::new(0);
/// Set whenever a direct ReBAR BAR1 write has been issued since the last drain
/// so `Host::submit` waits for in-flight direct writes and flushes WC buffers.
static DIRECT_DIRTY: AtomicBool = AtomicBool::new(false);

/// Serializes draining + epoch-wait in `take_for_send`/`send` without ever
/// blocking `written()`.
static DRAIN_LOCK: Mutex<()> = Mutex::new(());

/// Per-epoch count of `written()` calls currently executing `take()` outside
/// `FEED` (unsharded fallback when `LARP_HEAPFEED_SHARD_INFLIGHT=0`).
static IN_FLIGHT: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// 16 cache-line-padded per-thread shards of `IN_FLIGHT` so 8 concurrent
/// subrender workers each update an L1-exclusive cache line with zero MESI bounce.
const IN_FLIGHT_SHARDS: usize = 16;

#[repr(align(128))]
struct InFlightShard([AtomicUsize; 2]);

static SHARD_IN_FLIGHT: [InFlightShard; IN_FLIGHT_SHARDS] =
    [const { InFlightShard([const { AtomicUsize::new(0) }; 2]) }; IN_FLIGHT_SHARDS];
static NEXT_IN_FLIGHT_SHARD: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn my_inflight_shard() -> usize {
    thread_local! {
        static IDX: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    }
    IDX.with(|c| {
        let i = c.get();
        if i != usize::MAX {
            i
        } else {
            let assigned = NEXT_IN_FLIGHT_SHARD.fetch_add(1, Ordering::Relaxed) & (IN_FLIGHT_SHARDS - 1);
            c.set(assigned);
            assigned
        }
    })
}

static WAIT_MTX: Mutex<()> = Mutex::new(());
static WAIT_CV: Condvar = Condvar::new();
static WAITERS: AtomicUsize = AtomicUsize::new(0);

struct InFlightGuard {
    slot: usize,
    shard: usize, // `usize::MAX` => unsharded `IN_FLIGHT[slot]`
}

impl InFlightGuard {
    #[inline]
    fn enter(slot: usize) -> Self {
        // `SeqCst` pairs with `EPOCH.fetch_xor(1, SeqCst)` and `wait_in_flight`'s
        // `SeqCst` load for the lock-free ReBAR Dekker handoff.
        if shard_inflight_on() {
            let shard = my_inflight_shard();
            SHARD_IN_FLIGHT[shard].0[slot].fetch_add(1, Ordering::SeqCst);
            Self { slot, shard }
        } else {
            IN_FLIGHT[slot].fetch_add(1, Ordering::SeqCst);
            Self { slot, shard: usize::MAX }
        }
    }
}

impl Drop for InFlightGuard {
    #[inline]
    fn drop(&mut self) {
        // `SeqCst` pairs with `WAITERS.fetch_add(1, SeqCst)` in `wait_in_flight`
        // so a waking thread can never miss a sleeping waiter.
        let prev = if self.shard != usize::MAX {
            SHARD_IN_FLIGHT[self.shard].0[self.slot].fetch_sub(1, Ordering::SeqCst)
        } else {
            IN_FLIGHT[self.slot].fetch_sub(1, Ordering::SeqCst)
        };
        if prev == 1 && WAITERS.load(Ordering::SeqCst) != 0 {
            let _g = WAIT_MTX.lock().unwrap_or_else(|e| e.into_inner());
            WAIT_CV.notify_all();
        }
    }
}

#[inline]
fn enter_epoch() -> InFlightGuard {
    loop {
        let slot = EPOCH.load(Ordering::Acquire) & 1;
        let g = InFlightGuard::enter(slot);
        if (EPOCH.load(Ordering::SeqCst) & 1) == slot {
            return g;
        }
        drop(g);
    }
}

#[inline]
fn any_in_flight(slot: usize) -> bool {
    if shard_inflight_on() {
        SHARD_IN_FLIGHT.iter().any(|s| s.0[slot].load(Ordering::SeqCst) != 0)
    } else {
        IN_FLIGHT[slot].load(Ordering::SeqCst) != 0
    }
}

/// Waits for every `written()` copy in `slot` to finish before submitting the
/// GPU copy list. Uses a short spin then blocks on a `Condvar` (never
/// `SwitchToThread`/`yield_now`, which cannot yield to lower-priority worker
/// threads on Windows and would cause priority-inversion starvation).
#[inline]
fn wait_in_flight(slot: usize) {
    if !any_in_flight(slot) {
        return;
    }
    for _ in 0..64 {
        std::hint::spin_loop();
        if !any_in_flight(slot) {
            return;
        }
    }
    WAITERS.fetch_add(1, Ordering::SeqCst);
    let mut g = WAIT_MTX.lock().unwrap_or_else(|e| e.into_inner());
    while any_in_flight(slot) {
        g = WAIT_CV.wait(g).unwrap_or_else(|e| e.into_inner());
    }
    drop(g);
    WAITERS.fetch_sub(1, Ordering::Release);
}

/// The transient pool's title range `[from, to)` ([`transient_pool`]).
static TRANSIENT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The title's transient pool is `[range.0, range.1)` of title memory: the
/// check leaves it out ([`flipped`]).
pub fn transient_pool(range: (usize, usize)) {
    TRANSIENT[0].store(range.0 as u64, Ordering::Relaxed);
    TRANSIENT[1].store(range.1 as u64, Ordering::Relaxed);
}

/// `LARP_HEAP_CHECK=1` (diagnostics builds): the check of what went up
/// against title memory, at each flip and at each list's submission.
#[cfg(feature = "diagnostics")]
pub(crate) fn check_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_HEAP_CHECK").is_some_and(|v| v == "1"))
}

fn feed() -> std::sync::MutexGuard<'static, Feed> {
    FEED.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn trim_uploads(finished: u64, now: u64) {
    keep::sweep();
    let released = match FEED.try_lock() {
        Ok(mut feed) => feed.staging.trim(finished, now),
        Err(_) => return,
    };
    if !released.is_empty() {
        tracing::debug!(arenas = released.len(), "fed graphics heap: released idle upload arenas");
    }
}

/// The heap's title range `[start, end)` once its card buffer is made (0, 0
/// before): asked with no lock. Set once, under the feed's lock.
static RANGE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether copies are queued (asked at every submission).
static QUEUED: AtomicBool = AtomicBool::new(false);

/// Since the last frame line: per [`Event`], copies queued and their bytes;
/// then ranges refused (in the card's own memory) and their bytes; ranges
/// dropped before the card buffer was made and their bytes; reads of title
/// memory that faulted and went through the kernel; microseconds the
/// feed's lock was held by announcements.
static COUNTS: [AtomicU64; 2 * EVENTS + 6] = [const { AtomicU64::new(0) }; 2 * EVENTS + 6];
const REFUSED: usize = 2 * EVENTS;
const DROPPED: usize = 2 * EVENTS + 2;
const FAULTED: usize = 2 * EVENTS + 4;
const HELD_US: usize = 2 * EVENTS + 5;

/// `LARP_HEAPFEED_FAST=0` disables thread-local batched counters, dirty-store
/// elision, and redundant per-write `_mm_sfence()` removal (default ON).
#[inline]
fn heapfeed_fast_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LARP_HEAPFEED_FAST").ok().as_deref().map(str::trim),
            Some("0" | "false" | "off" | "no")
        )
    })
}

struct LocalCounts {
    counts: [std::cell::Cell<u64>; 2 * EVENTS + 6],
    adds: std::cell::Cell<u32>,
}

thread_local! {
    static LOCAL_COUNTS: LocalCounts = const {
        LocalCounts {
            counts: [const { std::cell::Cell::new(0) }; 2 * EVENTS + 6],
            adds: std::cell::Cell::new(0),
        }
    };
}

#[inline]
fn count(at: usize, n: u64) {
    if !heapfeed_fast_on() {
        COUNTS[at].fetch_add(n, Ordering::Relaxed);
        return;
    }
    LOCAL_COUNTS.with(|l| {
        let c = &l.counts[at];
        c.set(c.get().wrapping_add(n));
        let adds = l.adds.get().wrapping_add(1);
        if adds >= 256 {
            l.adds.set(0);
            for (total, mine) in COUNTS.iter().zip(&l.counts) {
                let v = mine.replace(0);
                if v != 0 {
                    total.fetch_add(v, Ordering::Relaxed);
                }
            }
        } else {
            l.adds.set(adds);
        }
    });
}

/// Upload buffers made for the feed since the start: arenas, buffers of
/// their own; and their bytes.
static MADE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// [`Staging`]'s note of an upload buffer made.
fn uploads_made(arena: bool, bytes: u64) {
    let i = usize::from(!arena);
    MADE[i].fetch_add(1, Ordering::Relaxed);
    MADE[2 + i].fetch_add(bytes, Ordering::Relaxed);
}

/// Copies `len` bytes of title memory at `src` into `dst` (upload memory
/// of ours). The source lies in the heap's range, which the runtime's views
/// showed whole when the card buffer was made and which stays reserved for
/// the run, so it is read where it is; a fault all the same goes to the
/// kernel's read, and a range the kernel cannot read either is zeros.
fn take(src: usize, dst: *mut u8, len: usize) {
    if crate::safecopy::copy_known(src as *const u8, dst, len) {
        return;
    }
    count(FAULTED, 1);
    read_or_zero(src, dst, len);
}

fn read_or_zero(src: usize, dst: *mut u8, len: usize) {
    // SAFETY: `dst` is mapped upload memory of `len` bytes, written only
    // by this thread under the feed's lock.
    let into = unsafe { std::slice::from_raw_parts_mut(dst, len) };
    if !crate::host::read_title(src as *const u8, into) {
        into.fill(0);
    }
}

impl Feed {
    /// Title bytes `[from, to)` of the heap into upload memory, and their
    /// copy queued, in this one section of the feed's lock. `made`: upload
    /// memory made for this range's [`Want`] with the lock let go, taken
    /// first; what of it is not used stays there for the caller to drop
    /// with the lock let go. `Err`: the range needs upload memory not yet
    /// made, and nothing was taken or queued.
    fn queue(&mut self, start: usize, from: usize, to: usize, made: &mut Option<Made>) -> Result<(), Want> {
        if let Some(mapped) = self.heap.as_ref().and_then(|h| (h.mapped != 0).then_some(h.mapped as *mut u8)) {
            #[cfg(feature = "diagnostics")]
            if let Some(model) = &mut self.model {
                let beside = &mut model[from - start..to - start];
                take(from, beside.as_mut_ptr(), to - from);
                // SAFETY: `mapped` covers the full fed heap range.
                unsafe { std::ptr::copy_nonoverlapping(beside.as_ptr(), mapped.add(from - start), to - from) };
                DIRECT_DIRTY.store(true, Ordering::Release);
                return Ok(());
            }
            // SAFETY: `mapped` covers `[start, end)` and `from..to` lies inside it.
            let dst = unsafe { mapped.add(from - start) };
            take(from, dst, to - from);
            DIRECT_DIRTY.store(true, Ordering::Release);
            return Ok(());
        }
        let len = (to - from) as u64;
        let Piece { buffer, offset, data, arena } = self.staging.cut_from(len, made)?;
        // With the check: taken into the model, and from there into the
        // upload memory (write-combined: not read back).
        #[cfg(feature = "diagnostics")]
        if let Some(model) = &mut self.model {
            let beside = &mut model[from - start..to - start];
            take(from, beside.as_mut_ptr(), to - from);
            // SAFETY: `data` is mapped upload memory of `to - from` bytes,
            // apart from the model.
            unsafe { std::ptr::copy_nonoverlapping(beside.as_ptr(), data, to - from) };
            self.queued.push(Queued { buffer, offset, arena, at: (from - start) as u64, len, inplace: false, counted: true });
            QUEUED.store(true, Ordering::Release);
            queued_now(self.queued.len());
            return Ok(());
        }
        take(from, data, to - from);
        self.queued.push(Queued { buffer, offset, arena, at: (from - start) as u64, len, inplace: false, counted: true });
        QUEUED.store(true, Ordering::Release);
        queued_now(self.queued.len());
        Ok(())
    }

    /// Whether title memory `[from, to)` meets one of the card's own ranges.
    fn own_meets(&self, from: usize, to: usize) -> bool {
        let i = self.cards_own.partition_point(|&(_, b)| b <= from);
        self.cards_own.get(i).is_some_and(|&(a, _)| a < to)
    }

    /// Reserves upload memory (via per-thread 64 KiB [`Tail`] chunks + optional
    /// 4 KiB gap coalescing [`joins`]) and queues the copy metadata under `FEED`,
    /// returning the [`QueuedTake`] so the caller executes `take()` in parallel
    /// after releasing `FEED`.
    fn queue_deferred(&mut self, start: usize, from: usize, to: usize, made: &mut Option<Made>) -> Result<QueuedTake, Want> {
        let len = (to - from) as u64;
        let at = (from - start) as u64;
        let generation = self.generation;
        let taken = TAIL.with(|tail| -> Result<QueuedTake, Want> {
            let mut tail = tail.borrow_mut();
            let live = tail.generation == generation;
            // Join to this thread's last queued copy if within `gap_most()`.
            if live
                && let Some(index) = tail.entry
                && let Some(last) = self.queued.get(index)
                && !last.inplace
                && last.offset + last.len == tail.offset + tail.used
                && let Some(gap) =
                    joins((last.at, last.len), self.queued[index + 1..].iter().map(|q| (q.at, q.len)), at, len, gap_most())
                && tail.used + gap + len <= tail.len
                && (gap == 0 || !self.own_meets(from - gap as usize, from))
            {
                // SAFETY: inside the thread's chunk.
                let dst = unsafe { tail.data.add(tail.used as usize) };
                tail.used += gap + len;
                self.queued[index].len += gap + len;
                return Ok(QueuedTake { src: from - gap as usize, dst, len: (gap + len) as usize, gap: gap as usize });
            }
            // Small announcement cut from the thread's 64 KiB chunk.
            if len <= CHUNK_PIECE_MOST {
                let begin = tail.used.next_multiple_of(16);
                if !live || begin + len > tail.len {
                    let Piece { offset, data, arena, .. } = self.staging.cut_from(CHUNK, made)?;
                    let arena = arena.expect("a chunk is cut from an arena");
                    self.chunks.push(arena);
                    *tail = Tail { generation, arena, offset, data, len: CHUNK, used: 0, entry: None };
                }
                let begin = tail.used.next_multiple_of(16);
                let buffer = self.staging.buffer(tail.arena);
                tail.entry = Some(self.queued.len());
                tail.used = begin + len;
                self.queued.push(Queued {
                    buffer,
                    offset: tail.offset + begin,
                    arena: Some(tail.arena),
                    at,
                    len,
                    inplace: false,
                    counted: false,
                });
                // SAFETY: inside the thread's chunk.
                return Ok(QueuedTake { src: from, dst: unsafe { tail.data.add(begin as usize) }, len: len as usize, gap: 0 });
            }
            // Larger piece of its own; next small announcement does not join it.
            let Piece { buffer, offset, data, arena } = self.staging.cut_from(len, made)?;
            tail.entry = None;
            self.queued.push(Queued { buffer, offset, arena, at, len, inplace: false, counted: true });
            Ok(QueuedTake { src: from, dst: data, len: len as usize, gap: 0 })
        })?;
        QUEUED.store(true, Ordering::Release);
        queued_now(self.queued.len());
        Ok(taken)
    }

    /// Queues copies of `[from, to)` reading directly from placed section
    /// buffers in title RAM (`LARP_INPLACE=1`), with zero CPU memcpy and no
    /// upload staging memory.
    fn queue_in_place(&mut self, start: usize, from: usize, to: usize, sources: &[crate::inplace::Source]) {
        #[cfg(feature = "diagnostics")]
        if let Some(model) = &mut self.model {
            take(from, model[from - start..to - start].as_mut_ptr(), to - from);
        }
        for s in sources.iter().filter(|s| s.at < to && s.at + s.len as usize > from) {
            let (lo, hi) = (from.max(s.at), to.min(s.at + s.len as usize));
            self.queued.push(Queued {
                buffer: s.buffer.clone(),
                offset: s.offset + (lo - s.at) as u64,
                arena: None,
                at: (lo - start) as u64,
                len: (hi - lo) as u64,
                inplace: true,
                counted: false,
            });
        }
        QUEUED.store(true, Ordering::Release);
        queued_now(self.queued.len());
        crate::inplace::counted_in_place((to - from) as u64);
    }

    /// `LARP_FEED_SEND=ahead|prepared`, the feed's own thread, [`drain`] and [`prepare`]:
    /// [`Feed::take_queue`] of the first `most` copies, without taking their staging pieces, which is
    /// done by the number of the submission the copies go ahead of once it is known. The arenas of the
    /// threads' chunks come back to be taken with them when the whole queue is taken; taking part of
    /// it leaves them here, taken with the rest (a chunk's copies may lie in both). Every thread's
    /// chunk is closed ([`Tail`]), so no announcement joins a copy taken. The epoch is flipped for
    /// the caller to wait on ([`wait_in_flight`]) when anything is taken; the direct writes' flag is
    /// left to the submissions ([`Feed::take_queue`]).
    fn take_ahead(&mut self, most: usize) -> (Vec<Queued>, Vec<usize>, Option<usize>) {
        let ready = self.queued.len().min(most);
        if ready == 0 {
            return (Vec::new(), Vec::new(), None);
        }
        self.generation += 1;
        let (queued, chunks) = if ready == self.queued.len() {
            // Room for as many again, so the title's threads do not grow the vector from nothing under
            // the feed's lock after every send (its growth was 2 ms a frame of their time).
            let room = self.queued.len();
            (std::mem::replace(&mut self.queued, Vec::with_capacity(room)), std::mem::take(&mut self.chunks))
        } else {
            (self.queued.drain(..ready).collect(), Vec::new())
        };
        QUEUED.store(!self.queued.is_empty(), Ordering::Release);
        QUEUED_LEN.store(self.queued.len(), Ordering::Relaxed);
        let slot = EPOCH.fetch_xor(1, Ordering::SeqCst) & 1;
        (queued, chunks, Some(slot))
    }

    /// `LARP_FEED_SEND`: the staging pieces of `queued` and the chunks' arenas `chunks` taken by
    /// submission `number` (as [`Feed::take_queue`] takes them).
    fn taken_by(&mut self, queued: &[Queued], chunks: &[usize], number: u64) {
        for q in queued.iter().filter(|q| q.counted) {
            self.staging.taken(q.arena, number);
        }
        for &arena in chunks {
            self.staging.taken(Some(arena), number);
        }
    }

    fn take_queue(&mut self, number: u64) -> (Vec<Queued>, Option<usize>) {
        QUEUED.store(false, Ordering::Release);
        let direct_dirty = DIRECT_DIRTY.swap(false, Ordering::AcqRel);
        self.generation += 1;
        let queued = std::mem::take(&mut self.queued);
        for q in queued.iter().filter(|q| q.counted) {
            self.staging.taken(q.arena, number);
        }
        for arena in std::mem::take(&mut self.chunks) {
            self.staging.taken(Some(arena), number);
        }
        let wait_slot = if !queued.is_empty() || direct_dirty || MAPPED_BASE.load(Ordering::Acquire) != 0 {
            let slot = EPOCH.fetch_xor(1, Ordering::SeqCst) & 1;
            Some(slot)
        } else {
            None
        };
        (queued, wait_slot)
    }
}

/// No upload memory could be made for a range of the heap: it did not go
/// up (said once).
fn no_upload_memory() {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| tracing::warn!("the fed graphics heap: no upload memory; a range did not go up (said once)"));
}

/// The fed heap `shadow` (`Shadow::fed`) is made: it is registered, and its
/// whole range goes up from title memory, under the feed's lock (an
/// announcement is then either before it, and inside it, or after it, and
/// queued). Its upload memory is made first with no lock held
/// ([`Feed`]); the lock is then taken again, and if another fill came first
/// what was made is dropped with the lock let go. False if no upload memory
/// could be had for it (the heap is then not fed), or if another fill came
/// first.
pub(crate) fn fill(shadow: &Arc<Shadow>) -> bool {
    let (start, len) = shadow.span();
    let (start, end) = (start as usize, (start + len) as usize);
    let mapped = shadow.fed_mapped;
    let mut made: Option<Made> = None;
    loop {
        let mut feed = feed();
        if feed.heap.is_some() {
            drop(feed);
            drop(made);
            return false;
        }
        #[cfg(feature = "diagnostics")]
        if check_on() {
            feed.model = Some(vec![0; end - start]);
        }
        if mapped != 0 {
            #[cfg(feature = "diagnostics")]
            if let Some(model) = &mut feed.model {
                take(start, model.as_mut_ptr(), end - start);
                // SAFETY: `mapped` covers `end - start` bytes of GPU_UPLOAD VRAM.
                unsafe { std::ptr::copy_nonoverlapping(model.as_ptr(), mapped as *mut u8, end - start) };
            } else {
                take(start, mapped as *mut u8, end - start);
            }
            #[cfg(not(feature = "diagnostics"))]
            take(start, mapped as *mut u8, end - start);
            #[cfg(target_arch = "x86_64")]
            unsafe {
                std::arch::x86_64::_mm_sfence();
            }
        } else if let Err(want) = feed.queue(start, start, end, &mut made) {
            #[cfg(feature = "diagnostics")]
            {
                feed.model = None;
            }
            drop(feed);
            drop(made.take());
            match want.make() {
                Some(m) => {
                    made = Some(m);
                    continue;
                }
                None => {
                    no_upload_memory();
                    return false;
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        if check_on() {
            tracing::debug!(
                "the fed graphics heap's check (LARP_HEAP_CHECK=1): title memory against what went up, at each flip and at \
                 each list's submission over the ranges its binds read"
            );
        }
        feed.heap = Some(Heap { start, end, shadow: shadow.clone(), mapped });
        // (Before the range: a caller that finds the range finds the copy.)
        let _ = FED.set(shadow.clone());
        MAPPED_BASE.store(mapped, Ordering::Release);
        RANGE[0].store(start as u64, Ordering::Release);
        RANGE[1].store(end as u64, Ordering::Release);
        drop(feed);
        drop(made);
        if mapped == 0
            && crate::inplace::mode() != crate::inplace::Mode::Off
            && let Some(host) = crate::host::host()
        {
            crate::inplace::probe_heap(&host.device, start, end);
        }
        if mapped != 0 {
            tracing::info!(
                "the title's graphics heap {start:#x}+{len:#x}: direct ReBAR GPU_UPLOAD VRAM (LARP_REBAR_FED_HEAP=1); zero staging copies, zero copy-queue sync"
            );
        } else {
            tracing::info!(
                "the title's graphics heap {start:#x}+{len:#x}: one buffer in the card's memory, fed from title memory at the \
                 title's announcements through the copy queue; nothing compared, nothing fetched back, no guards"
            );
        }
        return true;
    }
}

/// The fed heap, if it holds title memory `[start, start + len)`: another
/// title buffer inside the heap's shares its copy.
pub(crate) fn holding(start: u64, len: u64) -> Option<Arc<Shadow>> {
    holds(start, len).then(|| feed().heap.as_ref().map(|h| h.shadow.clone())).flatten()
}

/// Whether title memory `[at, at + len)` lies in the fed heap (two loads).
pub(crate) fn holds(at: u64, len: u64) -> bool {
    let end = RANGE[1].load(Ordering::Acquire);
    end != 0 && at >= RANGE[0].load(Ordering::Acquire) && at.saturating_add(len) <= end
}

/// The fed heap's copy once its card buffer is made, with no lock: it is
/// made once and never let go (the feed holds it for the run), so what
/// is made on its buffer or answers with it needs no count of its own.
static FED: OnceLock<Arc<Shadow>> = OnceLock::new();

/// [`FED`], if title memory `[at, at + len)` lies in the fed heap.
pub(crate) fn copy_holding(at: u64, len: u64) -> Option<&'static Arc<Shadow>> {
    if !holds(at, len) {
        return None;
    }
    FED.get()
}

/// `LARP_PLAIN_VIEWS=1`: whether title memory `[at, at + len)` lies in the fed heap and its copy is made
/// ([`FED`], which lives for the run: a list need not hold it).
pub(crate) fn made_holding(at: u64, len: u64) -> bool {
    holds(at, len) && FED.get().is_some()
}

/// The card buffer, with the title range it is of (start, bytes), once it
/// is made.
pub(crate) fn card_buffer() -> Option<(ID3D12Resource, u64, u64)> {
    let feed = feed();
    let heap = feed.heap.as_ref()?;
    Some((heap.shadow.buffer.clone(), heap.start as u64, (heap.end - heap.start) as u64))
}

/// Calls `f(a, b)` for each subrange of `[from, to)` outside `skip` (sorted
/// and apart), in order, without allocating. Stops early if `f` returns false.
fn for_each_outside(from: usize, to: usize, skip: &[(usize, usize)], mut f: impl FnMut(usize, usize) -> bool) {
    let mut at = from;
    for &(a, b) in skip {
        if b <= from {
            continue;
        }
        if a >= to {
            break;
        }
        if a > at && !f(at, a) {
            return;
        }
        at = at.max(b);
        if at >= to {
            return;
        }
    }
    if at < to {
        let _ = f(at, to);
    }
}

/// `[from, to)` without the ranges in `skip` (sorted and apart), in order.
#[cfg(feature = "diagnostics")]
fn outside(from: usize, to: usize, skip: &[(usize, usize)]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    for_each_outside(from, to, skip, |a, b| {
        out.push((a, b));
        true
    });
    out
}

/// [`written`] of each range in turn. With `LARP_HEAPFEED_FAST_COPY` on and the card buffer in
/// direct ReBAR memory, a batch of at least `LARP_HEAPFEED_FAST_COPY_MIN` bytes is copied by this
/// thread and the copy helpers together, every byte landed before it returns.
pub fn written_all(ranges: &[(usize, usize, Event)]) {
    let direct = routed(ranges, |r| fast_copy_on() && on() && written_direct_all(r), written);
    #[cfg(feature = "diagnostics")]
    if !direct {
        fastcopy::tally(false, batch_bytes(ranges));
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = direct;
}

fn routed(ranges: &[(usize, usize, Event)], shared: impl FnOnce(&[(usize, usize, Event)]) -> bool, mut each: impl FnMut(usize, usize, Event)) -> bool {
    if shared(ranges) {
        return true;
    }
    for &(address, len, event) in ranges {
        each(address, len, event);
    }
    false
}

fn batch_bytes(ranges: &[(usize, usize, Event)]) -> usize {
    ranges.iter().fold(0usize, |sum, r| sum.saturating_add(r.1))
}

fn shares(stop: usize, mapped: usize, checking: bool, bytes: usize, min: usize) -> bool {
    stop != 0 && mapped != 0 && !checking && bytes >= min
}

fn written_direct_all(ranges: &[(usize, usize, Event)]) -> bool {
    let stop = RANGE[1].load(Ordering::Acquire) as usize;
    let start = RANGE[0].load(Ordering::Acquire) as usize;
    let mapped_base = MAPPED_BASE.load(Ordering::Acquire);
    #[cfg(feature = "diagnostics")]
    let checking = check_on();
    #[cfg(not(feature = "diagnostics"))]
    let checking = false;
    if !shares(stop, mapped_base, checking, batch_bytes(ranges), fastcopy::min_bytes()) {
        return false;
    }
    let _guard = enter_epoch();
    let heap = (start, stop, mapped_base);
    let mut plan = Plan::default();
    let met = if shard_inflight_on() {
        with_cards_own_here(|own| direct_plan(ranges, heap, own, &mut plan))
    } else {
        direct_plan(ranges, heap, &cards_own_here(), &mut plan)
    };
    if met && (!heapfeed_fast_on() || !DIRECT_DIRTY.load(Ordering::Relaxed)) {
        DIRECT_DIRTY.store(true, Ordering::Release);
    }
    let copier = Copiers { in_place: copy_in_place, read_or_zero };
    let shared = land(&plan, fastcopy::min_bytes(), fastcopy::shared(), copier, count);
    #[cfg(feature = "diagnostics")]
    fastcopy::tally(shared == Some(true), plan.pieces.iter().map(|p| p.len).sum());
    #[cfg(not(feature = "diagnostics"))]
    let _ = shared;
    if !plan.pieces.is_empty() && !heapfeed_fast_on() {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            std::arch::x86_64::_mm_sfence();
        }
    }
    true
}

fn copy_in_place(src: usize, dst: *mut u8, len: usize) -> bool {
    crate::safecopy::copy_known(src as *const u8, dst, len)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Copy(usize),
    Count(usize, u64),
}

#[derive(Default)]
struct Plan {
    pieces: Vec<fastcopy::Piece>,
    steps: Vec<Step>,
}

#[derive(Clone, Copy)]
struct Copiers {
    in_place: fastcopy::Copier,
    read_or_zero: fn(usize, *mut u8, usize),
}

fn shareable(pieces: &[fastcopy::Piece], min: usize) -> bool {
    pieces.len() >= 2
        && pieces.iter().map(|p| p.len).sum::<usize>() >= min
        && !fastcopy::overlapping(pieces)
        && !fastcopy::sharing_a_page(pieces)
}

fn land(plan: &Plan, min: usize, pool: &'static fastcopy::Pool, copier: Copiers, mut tally: impl FnMut(usize, u64)) -> Option<bool> {
    let landed = if shareable(&plan.pieces, min) { pool.run(&plan.pieces, copier.in_place) } else { None };
    for &step in &plan.steps {
        match step {
            Step::Copy(i) => {
                let p = plan.pieces[i];
                let fell = match &landed {
                    Some(landed) => landed.faulted[i],
                    None => !(copier.in_place)(p.src, p.dst as *mut u8, p.len),
                };
                if fell {
                    tally(FAULTED, 1);
                    (copier.read_or_zero)(p.src, p.dst as *mut u8, p.len);
                }
            }
            Step::Count(at, n) => tally(at, n),
        }
    }
    landed.map(|l| l.helped)
}

fn direct_plan(ranges: &[(usize, usize, Event)], heap: (usize, usize, usize), own: &[(usize, usize)], plan: &mut Plan) -> bool {
    let (start, stop, mapped) = heap;
    let mut met = false;
    for &(address, len, event) in ranges {
        let end = address.saturating_add(len);
        let (from, to) = (address.max(start), end.min(stop));
        if len == 0 || from >= to {
            continue;
        }
        met = true;
        let mut kept = 0usize;
        for_each_outside(from, to, own, |a, b| {
            plan.steps.push(Step::Copy(plan.pieces.len()));
            plan.pieces.push(fastcopy::Piece { src: a, dst: mapped + (a - start), len: b - a });
            kept += b - a;
            plan.steps.push(Step::Count(2 * event as usize, 1));
            plan.steps.push(Step::Count(2 * event as usize + 1, (b - a) as u64));
            true
        });
        if kept < to - from {
            plan.steps.push(Step::Count(REFUSED, 1));
            plan.steps.push(Step::Count(REFUSED + 1, (to - from - kept) as u64));
        }
    }
    met
}

/// These bytes of title memory, `[address, address + len)`, are final now
/// (`event`: what the title's announcement was). Cut to the heap's range:
/// their copy into the card buffer is queued, with the bytes as they are
/// now, ahead of the next host submission; what lies in the card's own
/// ranges ([`cards_own`]) is refused (counted). Before the card buffer is
/// made they are dropped (counted): its first fill carries them. Called
/// from any title thread.
///
/// Where a range needs upload memory not yet made, the feed's lock is let
/// go while it is made ([`Feed`]) and the announcement goes on from that
/// range with the lock taken again, the ranges worked out again with the
/// card's own ranges as they are then. Upload pieces are reserved and queued
/// under `FEED`, then `take()` runs in parallel outside `FEED` guarded by
/// `IN_FLIGHT[epoch]`, so `take_for_send`/`send` wait only for copies queued
/// prior to draining.
pub fn written(address: usize, len: usize, event: Event) {
    if len == 0 || !on() {
        return;
    }
    let end = address.saturating_add(len);
    // Outside the heap, once its range is known: no lock.
    let stop = RANGE[1].load(Ordering::Acquire) as usize;
    let start = RANGE[0].load(Ordering::Acquire) as usize;
    if stop != 0 && (address >= stop || end <= start) {
        return;
    }
    let mapped_base = MAPPED_BASE.load(Ordering::Acquire);
    // `LARP_FEED_REGIONS=1`: the two kinds read in place only mark their granules (`spans`). (Not with the heap
    // mapped for direct writes, which is written straight in below.)
    if mapped_base == 0 && matches!(event, Event::WriteBack | Event::TransientRelease) && spans::on() && spans::mark(address, len) {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let checking = check_on();
    #[cfg(not(feature = "diagnostics"))]
    let checking = false;
    // Lock-free ReBAR GPU_UPLOAD direct write fast path: skips `FEED.lock()`
    // completely via a SeqCst Dekker epoch handoff against `take_for_send`/`send`
    // and a thread-local `cards_own` snapshot.
    if stop != 0 && mapped_base != 0 && !checking {
        let from = address.max(start);
        let to = end.min(stop);
        if from < to {
            let _guard = enter_epoch();
            if !heapfeed_fast_on() || !DIRECT_DIRTY.load(Ordering::Relaxed) {
                DIRECT_DIRTY.store(true, Ordering::Release);
            }
            let mut kept = 0usize;
            let mut copy_outside = |own: &[(usize, usize)]| {
                for_each_outside(from, to, own, |a, b| {
                    let n = b - a;
                    // SAFETY: `mapped_base` covers `[start, stop)` of persistently mapped
                    // ReBAR `GPU_UPLOAD` VRAM and `start <= a < b <= stop`.
                    let dst = unsafe { (mapped_base as *mut u8).add(a - start) };
                    take(a, dst, n);
                    kept += n;
                    count(2 * event as usize, 1);
                    count(2 * event as usize + 1, n as u64);
                    true
                });
            };
            if shard_inflight_on() {
                with_cards_own_here(copy_outside);
            } else {
                let own = cards_own_here();
                copy_outside(&own);
            }
            // When `heapfeed_fast_on()`, skip the redundant per-write `_mm_sfence()`:
            // `_guard`'s Drop immediately executes `IN_FLIGHT[slot].fetch_sub(1, SeqCst)`
            // (`lock xadd` on x86-64), which is strictly stronger than `sfence` and
            // flushes all CPU Write-Combining buffers before `wait_in_flight` returns.
            if kept > 0 && !heapfeed_fast_on() {
                #[cfg(target_arch = "x86_64")]
                unsafe {
                    std::arch::x86_64::_mm_sfence();
                }
            }
            let passed = to - from;
            if kept < passed {
                count(REFUSED, 1);
                count(REFUSED + 1, (passed - kept) as u64);
            }
        }
        return;
    }
    // `LARP_INPLACE=1`: resolve placed section buffers for cache write-backs
    // and transient releases before taking `FEED` (skip when direct ReBAR
    // `GPU_UPLOAD` is active since direct VRAM writes beat copy-queue DMA).
    let mut in_place: Vec<crate::inplace::Source> = Vec::new();
    let in_place_ok = stop != 0
        && mapped_base == 0
        && matches!(event, Event::WriteBack | Event::TransientRelease)
        && crate::inplace::on()
        && crate::inplace::sources(address.max(start), end.min(stop) - address.max(start), &mut in_place);
    // Where the bytes not yet queued begin, and upload memory made for the
    // range there.
    let mut at = address;
    let mut made: Option<Made> = None;
    // Whether this announcement is counted among those refused in part.
    let mut refused = false;
    let measure_held = tracing::enabled!(tracing::Level::DEBUG);
    loop {
        let mut inline_copies: [QueuedTake; 8] = [QueuedTake { src: 0, dst: std::ptr::null_mut(), len: 0, gap: 0 }; 8];
        let mut inline_len = 0usize;
        let mut spill_copies: Vec<QueuedTake> = Vec::new();
        let mut in_flight_guard: Option<InFlightGuard> = None;
        let mut wanted: Option<(Want, usize)> = None;
        let mut direct_write = false;
        {
            let mut feed = feed();
            let held = measure_held.then(std::time::Instant::now);
            let Some(heap) = &feed.heap else {
                drop(feed);
                drop(made);
                count(DROPPED, 1);
                count(DROPPED + 1, len as u64);
                return;
            };
            let (start, from, to, mapped) = (heap.start, at.max(heap.start), end.min(heap.end), heap.mapped);
            if from < to {
                #[cfg(feature = "diagnostics")]
                let has_model = feed.model.is_some();
                #[cfg(not(feature = "diagnostics"))]
                let has_model = false;

                let mut kept = 0usize;
                if has_model {
                    #[cfg(feature = "diagnostics")]
                    {
                        let pieces = outside(from, to, &feed.cards_own);
                        for (a, b) in pieces {
                            if in_place_ok && mapped == 0 {
                                feed.queue_in_place(start, a, b, &in_place);
                                kept += b - a;
                                count(2 * event as usize, 1);
                                count(2 * event as usize + 1, (b - a) as u64);
                                if let Feed { follow, model: Some(model), .. } = &mut *feed {
                                    follow.stated(a, b, event, model, start);
                                }
                            } else {
                                match feed.queue(start, a, b, &mut made) {
                                    Ok(()) => {
                                        kept += b - a;
                                        count(2 * event as usize, 1);
                                        count(2 * event as usize + 1, (b - a) as u64);
                                        if let Feed { follow, model: Some(model), .. } = &mut *feed {
                                            follow.stated(a, b, event, model, start);
                                        }
                                    }
                                    Err(want) => {
                                        wanted = Some((want, a));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                } else {
                    let slot = EPOCH.load(Ordering::Acquire) & 1;
                    let mut ranges: [(usize, usize); 8] = [(0, 0); 8];
                    let mut ranges_len = 0usize;
                    let mut ranges_spill: Vec<(usize, usize)> = Vec::new();
                    for_each_outside(from, to, &feed.cards_own, |a, b| {
                        if ranges_len < ranges.len() {
                            ranges[ranges_len] = (a, b);
                            ranges_len += 1;
                        } else {
                            ranges_spill.push((a, b));
                        }
                        true
                    });
                    let mut process = |a: usize, b: usize| -> bool {
                        if mapped != 0 {
                            if in_flight_guard.is_none() {
                                in_flight_guard = Some(InFlightGuard::enter(slot));
                            }
                            direct_write = true;
                            let n = b - a;
                            // SAFETY: `mapped` covers `[start, end)` of GPU_UPLOAD VRAM.
                            let dst = unsafe { (mapped as *mut u8).add(a - start) };
                            let pt = QueuedTake { src: a, dst, len: n, gap: 0 };
                            if inline_len < inline_copies.len() {
                                inline_copies[inline_len] = pt;
                                inline_len += 1;
                            } else {
                                spill_copies.push(pt);
                            }
                            kept += n;
                            count(2 * event as usize, 1);
                            count(2 * event as usize + 1, n as u64);
                            return true;
                        }
                        if in_place_ok {
                            feed.queue_in_place(start, a, b, &in_place);
                            let n = b - a;
                            kept += n;
                            count(2 * event as usize, 1);
                            count(2 * event as usize + 1, n as u64);
                            return true;
                        }
                        match feed.queue_deferred(start, a, b, &mut made) {
                            Ok(pt) => {
                                if in_flight_guard.is_none() {
                                    in_flight_guard = Some(InFlightGuard::enter(slot));
                                }
                                let n = b - a;
                                if inline_len < inline_copies.len() {
                                    inline_copies[inline_len] = pt;
                                    inline_len += 1;
                                } else {
                                    spill_copies.push(pt);
                                }
                                kept += n;
                                count(2 * event as usize, 1);
                                count(2 * event as usize + 1, n as u64);
                                true
                            }
                            Err(want) => {
                                wanted = Some((want, a));
                                false
                            }
                        }
                    };
                    let mut ok = true;
                    for &(a, b) in &ranges[..ranges_len] {
                        if !process(a, b) {
                            ok = false;
                            break;
                        }
                    }
                    if ok {
                        for &(a, b) in &ranges_spill {
                            if !process(a, b) {
                                break;
                            }
                        }
                    }
                    if direct_write {
                        DIRECT_DIRTY.store(true, Ordering::Release);
                    }
                }
                // The card's own bytes passed over in this section.
                let passed = wanted.as_ref().map_or(to, |w| w.1) - from;
                if kept < passed {
                    if !refused {
                        count(REFUSED, 1);
                        refused = true;
                    }
                    count(REFUSED + 1, (passed - kept) as u64);
                }
            }
            drop(feed);
            if let Some(held) = held {
                count(HELD_US, held.elapsed().as_micros() as u64);
            }
        }
        // Copy reserved pieces (or direct ReBAR BAR1 writes) in parallel outside `FEED`.
        for &pt in &inline_copies[..inline_len] {
            pt.run();
        }
        for &pt in &spill_copies {
            pt.run();
        }
        if direct_write {
            #[cfg(target_arch = "x86_64")]
            unsafe {
                std::arch::x86_64::_mm_sfence();
            }
        }
        drop(in_flight_guard);
        // Made for a range that came out otherwise: dropped unlocked.
        drop(made.take());
        let Some((want, a)) = wanted else { return };
        match keep::make(want) {
            Some(m) => made = Some(m),
            None => {
                no_upload_memory();
                return;
            }
        }
        at = a;
    }
}

/// The layer itself wrote title memory `[at, at + len)` on the CPU (a value
/// a title list writes when it has run, what a card wrote put back, a title
/// copy carried out in memory: `crate::watch::our_write`,
/// `crate::queue::Written`): what of it lies in the fed heap goes up to the
/// card buffer as an announcement does, since title memory is the truth of
/// every byte the CPU writes there.
pub(crate) fn layer_wrote(at: usize, len: usize) {
    let (start, end) = (RANGE[0].load(Ordering::Acquire) as usize, RANGE[1].load(Ordering::Acquire) as usize);
    if end != 0 && at < end && at.saturating_add(len) > start {
        written(at, len, Event::Layer);
    }
}

/// The set of title address ranges `[from, to)` the card alone writes (the
/// title's frame heaps 4 and 5) is now `ranges`: what an announcement holds
/// there is refused ([`written`]). The hooks tell it at each frame flip.
pub fn cards_own(ranges: &[(usize, usize)]) {
    let mut own: Vec<(usize, usize)> = ranges.iter().copied().filter(|&(a, b)| a < b).collect();
    own.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::with_capacity(own.len());
    for (a, b) in own {
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    let snap: Arc<[(usize, usize)]> = Arc::from(joined.as_slice());
    feed().cards_own = joined;
    *CARDS_SNAP.lock().unwrap_or_else(|e| e.into_inner()) = Some(snap);
    CARDS_GEN.fetch_add(1, Ordering::Release);
}

/// The heap's named parts are now `named` (the title's frame heaps' buffers
/// and pools, as the hooks know them): the check reports the bytes that
/// differ by them. The hooks tell it at each frame flip.
pub fn regions(named: &[Region]) {
    #[cfg(feature = "diagnostics")]
    if check_on() {
        let mut feed = feed();
        if feed.regions.len() != named.len() || feed.regions.iter().zip(named).any(|(a, b)| (a.from, a.to) != (b.from, b.to)) {
            feed.regions = named.to_vec();
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = named;
}

/// The title's frame heaps flipped (after the flip's own [`written`]
/// calls): with the check, title memory is compared with what went up, the
/// flip is counted ([`FLIPS`]), and the differing ranges of lists' reads
/// that are followed far enough are settled ([`Follow::flipped`]).
pub fn flipped() {
    spans::flipped();
    #[cfg(feature = "diagnostics")]
    crate::passrec::flip();
    #[cfg(feature = "diagnostics")]
    if check_on() && on() {
        check();
        let flips = FLIPS.fetch_add(1, Ordering::Relaxed) + 1;
        let lines = feed().follow.flipped(flips);
        for line in lines {
            tracing::debug!("{line}");
        }
    }
}

/// The check's counts since the last report: flips checked, bytes that
/// differed, the 4 KiB pages they lay in, and of the bytes those in the
/// card's own ranges.
#[cfg(feature = "diagnostics")]
static CHECKED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// At a flip, with the check: title memory over the heap's range but the
/// transient pool against the model, under the feed's lock (no announcement
/// changes either meanwhile). One line when something differs: the bytes,
/// the 4 KiB pages they lie in, those in the card's own ranges, and the
/// first sixteen differing bytes with what went up and what is there now.
#[cfg(feature = "diagnostics")]
fn check() {
    const CHUNK: usize = 1 << 20;
    let feed = feed();
    let (Some(heap), Some(model)) = (&feed.heap, &feed.model) else { return };
    let transient = (TRANSIENT[0].load(Ordering::Relaxed) as usize, TRANSIENT[1].load(Ordering::Relaxed) as usize);
    // Not before the transient pool is known: its pages would be compared.
    if transient.0 >= transient.1 {
        return;
    }
    let skip = [transient];
    // The bytes that differ, by named part; the last count is of those in
    // none.
    let mut by_part = vec![0u64; feed.regions.len() + 1];
    let own = |at: usize| {
        let i = feed.cards_own.partition_point(|&(_, b)| b <= at);
        feed.cards_own.get(i).is_some_and(|&(a, _)| a <= at)
    };
    let mut now = vec![0u8; CHUNK];
    let (mut bytes, mut pages, mut in_own, mut unread) = (0u64, 0u64, 0u64, 0u64);
    let mut last_page = usize::MAX;
    // The first differing bytes: the address, what went up, what title
    // memory holds.
    let mut first: Vec<(usize, u8, u8)> = Vec::new();
    for (a, b) in outside(heap.start, heap.end, &skip) {
        let mut at = a;
        while at < b {
            let n = (b - at).min(CHUNK);
            let now = &mut now[..n];
            if !crate::safecopy::copy_known(at as *const u8, now.as_mut_ptr(), n) && !crate::host::read_title(at as *const u8, now) {
                unread += n as u64;
                at += n;
                continue;
            }
            let was = &model[at - heap.start..at - heap.start + n];
            if now != was {
                for (i, (&is, &went)) in now.iter().zip(was).enumerate().filter(|(_, (x, y))| x != y) {
                    let address = at + i;
                    bytes += 1;
                    if address >> 12 != last_page {
                        last_page = address >> 12;
                        pages += 1;
                    }
                    in_own += u64::from(own(address));
                    let part = feed.regions.iter().position(|r| (r.from..r.to).contains(&address));
                    by_part[part.unwrap_or(feed.regions.len())] += 1;
                    if first.len() < 16 {
                        first.push((address, went, is));
                    }
                }
            }
            at += n;
        }
    }
    let parts: Vec<String> = by_part
        .iter()
        .enumerate()
        .filter(|(_, n)| **n > 0)
        .map(|(i, n)| format!("{} {n}", feed.regions.get(i).map_or("elsewhere in the heap", |r| r.name)))
        .collect();
    drop(feed);
    for (c, v) in CHECKED.iter().zip([1, bytes, pages, in_own]) {
        c.fetch_add(v, Ordering::Relaxed);
    }
    if bytes > 0 || unread > 0 {
        let first: Vec<String> = first.iter().map(|(a, went, is)| format!("{a:#x} {went:02x}>{is:02x}")).collect();
        tracing::debug!(
            "the fed graphics heap at the flip: {bytes} bytes of title memory differ from what went up, in {pages} pages \
             of 4 KiB, {in_own} of them in the card's own ranges; by part: {}; the first (address, the byte that went \
             up > the byte there now) {}; {unread} bytes could not be read",
            parts.join(", "),
            first.join(", ")
        );
    }
}

/// The frame heaps' flips since the check began ([`flipped`]): the clock
/// the check measures lists and announcements by. The title records the
/// lists of frame k between the flip that begins k and the next one, and
/// states frame k's frame-heap bytes final at its write-back job (after
/// the first flip) and at the next flip's ranges.
#[cfg(feature = "diagnostics")]
static FLIPS: AtomicU64 = AtomicU64::new(0);

/// A program whose bind asked for a range: its stage and the first 8 bytes
/// of its hash, as other lines print programs.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Program {
    stage: &'static str,
    hash: u64,
}

#[cfg(feature = "diagnostics")]
fn program_words(program: Option<Program>) -> String {
    match program {
        Some(p) => format!("{} {:016x}", p.stage, p.hash),
        None => "no program (a bind outside a stage's roots and tables)".to_owned(),
    }
}

#[cfg(feature = "diagnostics")]
thread_local! {
    /// With the check: the program whose stage this thread binds
    /// ([`Binding`]).
    static PROGRAM: std::cell::Cell<Option<Program>> = const { std::cell::Cell::new(None) };
    /// With the check: the submission this thread prepares: its host
    /// queue ([`Submitting`], `usize::MAX` none), and whether its lists are
    /// a part a queue held behind a wait and released ([`Released`]).
    static SUBMITTING: std::cell::Cell<(usize, bool)> = const { std::cell::Cell::new((usize::MAX, false)) };
}

/// With the check, while a stage of a draw or dispatch is bound
/// (`crate::draw`, `State::bind`): the asks of the fed heap this thread
/// makes meanwhile are that stage's program's. Nothing without the check.
#[cfg(feature = "diagnostics")]
#[must_use]
pub(crate) struct Binding(Option<Option<Program>>);

#[cfg(feature = "diagnostics")]
impl Binding {
    /// The stage `stage` of the program whose hash is `hash` (as logged).
    pub(crate) fn stage(stage: &'static str, hash: &str) -> Binding {
        if !check_on() {
            return Binding(None);
        }
        let hash = hash.get(..16).and_then(|h| u64::from_str_radix(h, 16).ok()).unwrap_or(0);
        Binding(Some(PROGRAM.replace(Some(Program { stage, hash }))))
    }
}

#[cfg(feature = "diagnostics")]
impl Drop for Binding {
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            PROGRAM.set(before);
        }
    }
}

/// With the check, while `Host::submit` prepares a submission on this
/// thread: the host queue its lists go to (`crate::queues`).
#[cfg(feature = "diagnostics")]
#[must_use]
pub(crate) struct Submitting(Option<usize>);

#[cfg(feature = "diagnostics")]
impl Submitting {
    pub(crate) fn to(queue: usize) -> Submitting {
        if !check_on() {
            return Submitting(None);
        }
        let (before, held) = SUBMITTING.get();
        SUBMITTING.set((queue, held));
        Submitting(Some(before))
    }
}

#[cfg(feature = "diagnostics")]
impl Drop for Submitting {
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            SUBMITTING.set((before, SUBMITTING.get().1));
        }
    }
}

/// With the check, while a part a queue held behind a wait is submitted
/// (`crate::queue::release_held`): its lists are such a part.
#[cfg(feature = "diagnostics")]
#[must_use]
pub(crate) struct Released(Option<bool>);

#[cfg(feature = "diagnostics")]
impl Released {
    pub(crate) fn part() -> Released {
        if !check_on() {
            return Released(None);
        }
        let (queue, before) = SUBMITTING.get();
        SUBMITTING.set((queue, true));
        Released(Some(before))
    }
}

#[cfg(feature = "diagnostics")]
impl Drop for Released {
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            SUBMITTING.set((SUBMITTING.get().0, before));
        }
    }
}

/// Who asked for a range: the bind's kind (`crate::askwhy`), and the
/// program whose bind it was.
#[cfg(feature = "diagnostics")]
type Asker = (&'static str, Option<Program>);

/// With the check: the ranges of the fed heap a list's binds read (each
/// ask of the fed heap's copy, `Shadow::refresh`), each once, compared with
/// the model at the list's submission ([`Reads::check`]). Left out: asks
/// that declare no size, asks of what the card writes (unordered views, a
/// copy's destination), asks spanning a whole copy, and asks of more than
/// [`reads::WIDEST`] bytes (a view of a pool, a frame heap or the heap
/// itself that its stage reads a part of by an index: most of it is other
/// lists' memory, some still being written), each counted. A range asked
/// for twice in a list is its first asker's.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
pub(crate) struct Reads {
    /// The first address, the bytes, and who asked.
    ranges: Vec<(u64, u64, Asker)>,
    seen: std::collections::HashSet<(u64, u64)>,
    /// [`FLIPS`] when the first range was noted: the frame the list's
    /// binds were recorded in.
    recorded: u64,
}

/// The reads' counts since the last report: ranges compared and their
/// bytes; ranges that differed, their differing bytes, and of the ranges
/// those in the transient pool; asks left out for no size, for their kind;
/// ranges cut for the card's own memory; ranges that could not be read;
/// asks left out for their width.
#[cfg(feature = "diagnostics")]
static READS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
#[cfg(feature = "diagnostics")]
mod reads {
    pub(super) const RANGES: usize = 0;
    pub(super) const BYTES: usize = 1;
    pub(super) const DIFFER: usize = 2;
    pub(super) const DIFFER_BYTES: usize = 3;
    pub(super) const DIFFER_TRANSIENT: usize = 4;
    pub(super) const NO_SIZE: usize = 5;
    pub(super) const KIND: usize = 6;
    pub(super) const OWN: usize = 7;
    pub(super) const UNREAD: usize = 8;
    pub(super) const WIDE: usize = 9;
    /// The bytes of the widest ask compared.
    pub(super) const WIDEST: u64 = 1 << 20;
    /// The differing ranges said in full between two reports, at most:
    /// this many for each part of the heap, none of them said before (the
    /// ranges of a run's start do not use up the world's).
    pub(super) const SAID_MOST: u32 = 8;
    /// And in a whole run, at most: each differing range is looked for
    /// among those said.
    pub(super) const SAID_IN_ALL: usize = 1024;
    /// The readers the report names, the most differing ranges first.
    pub(super) const READERS_SAID: usize = 16;
}

/// The list being submitted, for the check ([`Reads::check`]): its host
/// queue (`usize::MAX`: not known), whether it is a part a queue held and
/// released, its submission's number (`crate::host::started`), and
/// [`FLIPS`] when its binds were recorded.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
struct Sent {
    queue: usize,
    held: bool,
    number: u64,
    recorded: u64,
}

/// A reader of a differing range in the tally: who asked, the heap's part,
/// the host queue, whether the list was a released part, and whether it was
/// submitted after a flip that followed the recording of its binds.
#[cfg(feature = "diagnostics")]
type ReaderKey = (Asker, &'static str, usize, bool, bool);

/// The differing ranges and their differing bytes since the last report, by
/// reader.
#[cfg(feature = "diagnostics")]
static READS_BY: Mutex<Vec<(ReaderKey, (u64, u64))>> = Mutex::new(Vec::new());

/// The differing ranges said in full so far (their first address and
/// bytes), and how many of each part of the heap since the last report
/// ([`reads::SAID_MOST`]).
#[cfg(feature = "diagnostics")]
type Said = (Vec<(usize, usize)>, Vec<(&'static str, u32)>);
#[cfg(feature = "diagnostics")]
static READS_SAID: Mutex<Said> = Mutex::new((Vec::new(), Vec::new()));

/// Whether the differing range `[a, b)` in `part` is to be said in full:
/// not said before, and its part's count not full.
#[cfg(feature = "diagnostics")]
fn say(a: usize, b: usize, part: &'static str) -> bool {
    let mut said = READS_SAID.lock().unwrap_or_else(|e| e.into_inner());
    let (ranges, parts) = &mut *said;
    if ranges.len() >= reads::SAID_IN_ALL || ranges.contains(&(a, b - a)) {
        return false;
    }
    let at = match parts.iter().position(|(p, _)| *p == part) {
        Some(at) => at,
        None => {
            parts.push((part, 0));
            parts.len() - 1
        }
    };
    if parts[at].1 >= reads::SAID_MOST {
        return false;
    }
    parts[at].1 += 1;
    ranges.push((a, b - a));
    true
}

#[cfg(feature = "diagnostics")]
impl Reads {
    /// A bind asks for `len` bytes at title address `address` of the fed
    /// heap (cut to the heap's end), by `ask`, for the program this thread
    /// binds ([`Binding`]).
    pub(crate) fn note(&mut self, address: u64, len: u64, ask: crate::askwhy::Ask) {
        use crate::askwhy::Who;
        if matches!(ask.who(), Who::RootUav | Who::TableUav | Who::CopyDest | Who::HeapViews | Who::RtWhole) {
            READS[reads::KIND].fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(declared) = ask.declared() else {
            READS[reads::NO_SIZE].fetch_add(1, Ordering::Relaxed);
            return;
        };
        let len = len.min(declared);
        if len > reads::WIDEST {
            READS[reads::WIDE].fetch_add(1, Ordering::Relaxed);
            return;
        }
        if len != 0 && self.seen.insert((address, len)) {
            if self.ranges.is_empty() {
                self.recorded = FLIPS.load(Ordering::Relaxed);
            }
            self.ranges.push((address, len, (ask.who_words(), PROGRAM.get())));
        }
    }

    /// At the list's submission, before the copies queued are sent: each
    /// range's bytes in title memory against the model, the submission
    /// as this thread prepares it ([`Submitting`], [`Released`]).
    pub(crate) fn check(&mut self) {
        if !self.ranges.is_empty() {
            let (queue, held) = SUBMITTING.get();
            compare(&self.ranges, Sent { queue, held, number: crate::host::started(), recorded: self.recorded });
        }
        self.ranges.clear();
        self.seen.clear();
    }

    /// At the list's reset.
    pub(crate) fn reuse(&mut self) {
        use crate::host::Reuse;
        self.ranges.reuse();
        self.seen.reuse();
    }
}

/// Differing bytes less than this far apart are one run.
#[cfg(feature = "diagnostics")]
const RUN_GAP: usize = 16;
/// The runs of a differing range said and followed, at most: its first.
#[cfg(feature = "diagnostics")]
const RUNS: usize = 8;
/// The bytes of title memory kept from a run's start at the submission,
/// against which an announcement's are held ([`Stated::same`]).
#[cfg(feature = "diagnostics")]
const SAMPLE: usize = 16;
/// The flips after a submission over which its differing ranges are
/// followed: as many as a frame heap has buffers at most, so a range of a
/// frame heap is not followed into its buffer's next frame.
#[cfg(feature = "diagnostics")]
const FOLLOW_FLIPS: u64 = 3;
/// The differing ranges followed at once, at most; more are counted.
#[cfg(feature = "diagnostics")]
const FOLLOW_MOST: usize = 4096;

/// An announcement ([`written`]) that covered the first byte of a run of
/// differing bytes after the list's submission.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
struct Stated {
    event: Event,
    /// Whether the list's flight had landed (`crate::host::finished`).
    landed: bool,
    /// Flips between the submission and the announcement.
    flips: u64,
    /// Whether the announcement carried, from the run's start, the bytes
    /// title memory held at the submission: the bytes the list was sent
    /// beside are the ones the title stated final then.
    same: bool,
}

/// A run of differing bytes of a followed range: title memory `[from, to)`,
/// the first [`SAMPLE`] bytes from `from` at the submission (`n` of them),
/// and the first announcement that covered `from`.
#[cfg(feature = "diagnostics")]
struct Run {
    from: usize,
    to: usize,
    now: [u8; SAMPLE],
    n: u8,
    stated: Option<Stated>,
}

/// A differing range of a list's reads, followed from the list's
/// submission until each of its runs is stated or [`FOLLOW_FLIPS`] flips
/// have passed.
#[cfg(feature = "diagnostics")]
struct Followed {
    /// Its number in the lines.
    id: u64,
    /// Whether the range was said in full: its outcome is said too.
    said: bool,
    /// Title memory `[at, at + len)`, in the heap's part `part`.
    at: usize,
    len: usize,
    part: &'static str,
    asker: Asker,
    sent: Sent,
    /// [`FLIPS`] at the submission.
    flip: u64,
    runs: Vec<Run>,
    /// The range's runs beyond those followed.
    more: u32,
}

#[cfg(feature = "diagnostics")]
impl Followed {
    /// The line said when a range said in full is settled.
    fn line(&self) -> String {
        let stated = self.runs.iter().filter(|r| r.stated.is_some()).count();
        let runs: Vec<String> = self
            .runs
            .iter()
            .map(|r| {
                let place = format!("+{:#x} ({} bytes)", r.from - self.at, r.to - r.from);
                match r.stated {
                    None => format!("{place}: not stated"),
                    Some(s) => format!(
                        "{place}: {} {} {} flips after the submission, {} bytes",
                        s.event.words(),
                        if s.landed { "after its flight landed," } else { "before its flight landed," },
                        s.flips,
                        if s.same { "the same" } else { "other" },
                    ),
                }
            })
            .collect();
        format!(
            "the fed graphics heap's range {} ({:#x} bytes at {:#x} in {}, read by a {} of {}, submission {}) followed to the \
             title's statements: {stated} of its first {} runs of differing bytes (of {}) stated by the flip {FOLLOW_FLIPS} \
             after the submission: {}",
            self.id,
            self.len,
            self.at,
            self.part,
            self.asker.0,
            program_words(self.asker.1),
            self.sent.number,
            self.runs.len(),
            self.runs.len() + self.more as usize,
            runs.join(", "),
        )
    }
}

/// The outcome of a settled range, by its first run: stated before the
/// list's flight landed (the same bytes, other bytes), after it landed and
/// before the next flip (same, other), by flip [`FOLLOW_FLIPS`] (same,
/// other), or not by then.
#[cfg(feature = "diagnostics")]
const OUTCOMES: usize = 7;

#[cfg(feature = "diagnostics")]
fn outcome(stated: Option<Stated>) -> usize {
    match stated {
        Some(s) if !s.landed => usize::from(!s.same),
        Some(s) if s.flips == 0 => 2 + usize::from(!s.same),
        Some(s) => 4 + usize::from(!s.same),
        None => 6,
    }
}

/// The ranges settled since the last report, by the heap's part, whether
/// the list was submitted after a flip that followed its recording, and
/// whether it was a released part ([`outcome`]); and the differing ranges
/// not followed ([`FOLLOW_MOST`]).
#[cfg(feature = "diagnostics")]
type OutcomeKey = (&'static str, bool, bool);
#[cfg(feature = "diagnostics")]
static SETTLED: Mutex<Vec<(OutcomeKey, [u64; OUTCOMES])>> = Mutex::new(Vec::new());
#[cfg(feature = "diagnostics")]
static UNFOLLOWED: AtomicU64 = AtomicU64::new(0);

/// The differing ranges being followed, under the feed's lock: a range is
/// added at its list's submission ([`compare`]), every announcement queued
/// marks the runs whose first byte it covers ([`Follow::stated`]), and at
/// each flip the ranges whose runs are all stated, or whose
/// [`FOLLOW_FLIPS`] flips have passed, are settled ([`Follow::flipped`]).
#[cfg(feature = "diagnostics")]
struct Follow {
    ranges: Vec<Followed>,
    /// Each followed run's first byte, its range's place in `ranges` and
    /// its place in that range's runs; sorted by the first byte when
    /// `sorted`.
    index: Vec<(usize, u32, u8)>,
    sorted: bool,
    next: u64,
}

#[cfg(feature = "diagnostics")]
impl Follow {
    const fn new() -> Follow {
        Follow { ranges: Vec::new(), index: Vec::new(), sorted: true, next: 0 }
    }

    /// A differing range `[at, at + now.len())` of a list's reads at its
    /// submission: `runs` its first runs of differing bytes (offsets from
    /// `at`), `more` the others, `now` title memory over it. Its number,
    /// unless [`FOLLOW_MOST`] are followed already.
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        at: usize,
        now: &[u8],
        part: &'static str,
        asker: Asker,
        sent: Sent,
        runs: &[(usize, usize)],
        more: u32,
        said: bool,
    ) -> Option<u64> {
        if self.ranges.len() >= FOLLOW_MOST {
            UNFOLLOWED.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let id = self.next;
        self.next += 1;
        let place = self.ranges.len() as u32;
        let index = &mut self.index;
        let runs = runs
            .iter()
            .enumerate()
            .map(|(k, &(from, to))| {
                let n = SAMPLE.min(now.len() - from);
                let mut sample = [0; SAMPLE];
                sample[..n].copy_from_slice(&now[from..from + n]);
                index.push((at + from, place, k as u8));
                Run { from: at + from, to: at + to, now: sample, n: n as u8, stated: None }
            })
            .collect();
        self.sorted = false;
        self.ranges.push(Followed {
            id,
            said,
            at,
            len: now.len(),
            part,
            asker,
            sent,
            flip: FLIPS.load(Ordering::Relaxed),
            runs,
            more,
        });
        Some(id)
    }

    /// An announcement `event` of `[from, to)` was queued, its bytes now in
    /// `model` (the heap's from `start`): each followed run whose first
    /// byte it covers and that nothing stated yet is stated by it.
    fn stated(&mut self, from: usize, to: usize, event: Event, model: &[u8], start: usize) {
        if self.index.is_empty() {
            return;
        }
        if !self.sorted {
            self.index.sort_unstable_by_key(|r| r.0);
            self.sorted = true;
        }
        let Follow { ranges, index, .. } = self;
        let (flips, finished) = (FLIPS.load(Ordering::Relaxed), crate::host::finished());
        let first = index.partition_point(|r| r.0 < from);
        for &(at, place, k) in index[first..].iter().take_while(|r| r.0 < to) {
            let range = &mut ranges[place as usize];
            let run = &mut range.runs[usize::from(k)];
            if run.stated.is_some() {
                continue;
            }
            let n = usize::from(run.n).min(to - at);
            run.stated = Some(Stated {
                event,
                landed: finished >= range.sent.number,
                flips: flips.saturating_sub(range.flip),
                same: model[at - start..at - start + n] == run.now[..n],
            });
        }
    }

    /// Flip `now` ([`FLIPS`]): the ranges whose runs are all stated, or
    /// whose [`FOLLOW_FLIPS`] flips have passed, are settled and counted;
    /// the lines of those said in full come back.
    fn flipped(&mut self, now: u64) -> Vec<String> {
        let mut lines = Vec::new();
        let before = self.ranges.len();
        let mut settled = SETTLED.lock().unwrap_or_else(|e| e.into_inner());
        self.ranges.retain(|r| {
            if now < r.flip + FOLLOW_FLIPS && r.runs.iter().any(|run| run.stated.is_none()) {
                return true;
            }
            let key = (r.part, r.flip > r.sent.recorded, r.sent.held);
            let at = match settled.iter().position(|(k, _)| *k == key) {
                Some(at) => at,
                None => {
                    settled.push((key, [0; OUTCOMES]));
                    settled.len() - 1
                }
            };
            settled[at].1[outcome(r.runs.first().and_then(|run| run.stated))] += 1;
            if r.said {
                lines.push(r.line());
            }
            false
        });
        if self.ranges.len() != before {
            self.index.clear();
            for (place, r) in self.ranges.iter().enumerate() {
                for (k, run) in r.runs.iter().enumerate() {
                    self.index.push((run.from, place as u32, k as u8));
                }
            }
            self.sorted = false;
        }
        lines
    }
}

/// The ranges a list being submitted reads in the fed heap (the first
/// address, the bytes, who asked), outside the card's own: title memory now
/// against the model, under the feed's lock (every announcement so far is
/// in the model, and its copy goes ahead of the submission). A range that
/// differs is counted by its reader ([`ReaderKey`]), followed ([`Follow`]),
/// and the first [`reads::SAID_MOST`] apart ones of each part since the
/// last report are said with
/// the list's submission, the runs of differing bytes, and sixteen bytes of
/// both from the first that differs.
#[cfg(feature = "diagnostics")]
fn compare(ranges: &[(u64, u64, Asker)], sent: Sent) {
    let add = |at: usize, n: u64| {
        READS[at].fetch_add(n, Ordering::Relaxed);
    };
    let mut feed = feed();
    let Feed { heap, model, follow, cards_own, regions, .. } = &mut *feed;
    let (Some(heap), Some(model)) = (heap.as_ref(), model.as_ref()) else { return };
    let transient = (TRANSIENT[0].load(Ordering::Relaxed) as usize, TRANSIENT[1].load(Ordering::Relaxed) as usize);
    let late = FLIPS.load(Ordering::Relaxed).saturating_sub(sent.recorded);
    let mut now: Vec<u8> = Vec::new();
    for &(address, len, asker) in ranges {
        let (from, to) = ((address as usize).max(heap.start), (address.saturating_add(len) as usize).min(heap.end));
        if from >= to {
            continue;
        }
        let pieces = outside(from, to, cards_own.as_slice());
        if pieces.iter().map(|&(a, b)| b - a).sum::<usize>() < to - from {
            add(reads::OWN, 1);
        }
        for (a, b) in pieces {
            now.resize(b - a, 0);
            if !crate::safecopy::copy_known(a as *const u8, now.as_mut_ptr(), b - a) && !crate::host::read_title(a as *const u8, &mut now) {
                add(reads::UNREAD, 1);
                continue;
            }
            add(reads::RANGES, 1);
            add(reads::BYTES, (b - a) as u64);
            let went = &model[a - heap.start..b - heap.start];
            if now.as_slice() == went {
                continue;
            }
            // The differing bytes, and their runs (offsets from `a`): the
            // first [`RUNS`] kept, the others counted.
            let mut runs: Vec<(usize, usize)> = Vec::new();
            let (mut differing, mut more, mut end, mut kept) = (0u64, 0u32, None::<usize>, false);
            for (i, _) in now.iter().zip(went).enumerate().filter(|(_, (x, y))| x != y) {
                differing += 1;
                if end.is_some_and(|e| i < e + RUN_GAP) {
                    if kept && let Some(run) = runs.last_mut() {
                        run.1 = i + 1;
                    }
                } else {
                    kept = runs.len() < RUNS;
                    if kept {
                        runs.push((i, i + 1));
                    } else {
                        more += 1;
                    }
                }
                end = Some(i + 1);
            }
            let first = runs.first().map_or(0, |r| r.0);
            let in_transient = (transient.0..transient.1).contains(&a);
            let part = if in_transient {
                "the transient pool"
            } else {
                regions.iter().find(|r| (r.from..r.to).contains(&a)).map_or("elsewhere in the heap", |r| r.name)
            };
            add(reads::DIFFER, 1);
            add(reads::DIFFER_BYTES, differing);
            add(reads::DIFFER_TRANSIENT, u64::from(in_transient));
            {
                let key = (asker, part, sent.queue, sent.held, late > 0);
                let mut by = READS_BY.lock().unwrap_or_else(|e| e.into_inner());
                match by.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, n)) => {
                        n.0 += 1;
                        n.1 += differing;
                    }
                    None => by.push((key, (1, differing))),
                }
            }
            let said = say(a, b, part);
            let id = follow.add(a, &now, part, asker, sent, &runs, more, said);
            if said {
                let hex = |bytes: &[u8]| bytes[first..bytes.len().min(first + 16)].iter().map(|b| format!("{b:02x}")).collect::<String>();
                let places: Vec<String> = runs.iter().map(|&(x, y)| format!("+{x:#x} ({} bytes)", y - x)).collect();
                tracing::warn!(
                    "the fed graphics heap at a list's submission (frame {}, submission {} to the {} queue{}, {late} flips after \
                     its binds were recorded): the {:#x} bytes at {a:#x} in {part} that a {} of {} reads differ from what \
                     went up in {differing} bytes, in {} runs (bytes under {RUN_GAP} apart are one run), the first {}; at \
                     +{first:#x}: went up {}, there now {}; the ask was {len:#x} bytes at {address:#x}; {}",
                    crate::frame::current(),
                    sent.number,
                    queue_words(sent.queue),
                    if sent.held { ", a part held behind a wait and released" } else { "" },
                    b - a,
                    asker.0,
                    program_words(asker.1),
                    runs.len() + more as usize,
                    places.join(", "),
                    hex(went),
                    hex(&now),
                    match id {
                        Some(id) => format!("followed as range {id}"),
                        None => format!("not followed ({FOLLOW_MOST} are)"),
                    },
                );
            }
        }
    }
}

/// A host queue's name for the check's lines.
#[cfg(feature = "diagnostics")]
fn queue_words(queue: usize) -> &'static str {
    if queue == usize::MAX { "unknown" } else { crate::queues::name(queue) }
}

/// The diagnostics report's lines of the check ([`CHECKED`], [`READS`],
/// [`SETTLED`]), per frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    if !check_on() {
        return;
    }
    let [flips, bytes, pages, own] = CHECKED.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::debug!(
        "the fed graphics heap's check per frame: {flips:.2} flips checked, {bytes:.0} bytes of title memory differing \
         from what went up, in {pages:.1} pages of 4 KiB, {own:.0} of the bytes in the card's own ranges"
    );
    let r = READS.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
    let mut by = std::mem::take(&mut *READS_BY.lock().unwrap_or_else(|e| e.into_inner()));
    by.sort_unstable_by_key(|&(_, (ranges, _))| std::cmp::Reverse(ranges));
    let (named, rest) = by.split_at(by.len().min(reads::READERS_SAID));
    let mut readers: Vec<String> = named
        .iter()
        .map(|&(((who, program), part, queue, held, late), (ranges, bytes))| {
            format!(
                "a {who} of {} in {part}, {} queue{}{}: {ranges} ({bytes} bytes)",
                program_words(program),
                queue_words(queue),
                if held { ", released parts" } else { "" },
                if late { ", submitted after a flip since their recording" } else { "" },
            )
        })
        .collect();
    if !rest.is_empty() {
        readers.push(format!(
            "{} other readers: {} ({} bytes)",
            rest.len(),
            rest.iter().map(|(_, (n, _))| n).sum::<u64>(),
            rest.iter().map(|(_, (_, b))| b).sum::<u64>()
        ));
    }
    tracing::debug!(
        "the fed graphics heap's reads at lists' submissions per frame: {:.1} ranges ({:.2} MB) of binds compared with \
         what went up, {:.2} differing ({:.1} bytes), {:.2} of them in the transient pool; not compared: {:.1} asks with \
         no size, {:.1} of what the card writes or of a whole copy, {:.1} wider than {} bytes, {:.2} ranges cut for the \
         card's own memory, {:.2} not readable; differing since the last line, by reader (ranges, not per frame): [{}]; \
         said in full since the start {} (at most {} apart ones of each part between two lines)",
        r[reads::RANGES],
        r[reads::BYTES] / 1e6,
        r[reads::DIFFER],
        r[reads::DIFFER_BYTES],
        r[reads::DIFFER_TRANSIENT],
        r[reads::NO_SIZE],
        r[reads::KIND],
        r[reads::WIDE],
        reads::WIDEST,
        r[reads::OWN],
        r[reads::UNREAD],
        readers.join(", "),
        READS_SAID.lock().unwrap_or_else(|e| e.into_inner()).0.len(),
        reads::SAID_MOST,
    );
    READS_SAID.lock().unwrap_or_else(|e| e.into_inner()).1.clear();
    let settled = std::mem::take(&mut *SETTLED.lock().unwrap_or_else(|e| e.into_inner()));
    let settled: Vec<String> = settled
        .iter()
        .map(|&((part, late, held), n)| {
            format!(
                "{part}, lists submitted {}{}: before their flights landed {}/{}, after and before the next flip {}/{}, by \
                 flip {FOLLOW_FLIPS} {}/{}, not stated {}",
                if late { "after a flip since their recording" } else { "in the frame they were recorded in" },
                if held { ", released parts" } else { "" },
                n[0],
                n[1],
                n[2],
                n[3],
                n[4],
                n[5],
                n[6],
            )
        })
        .collect();
    tracing::debug!(
        "the fed graphics heap's differing ranges settled since the last line (ranges, not per frame), by the first \
         announcement after the submission that covered the first byte of their first run of differing bytes, the \
         same/other bytes as title memory held there at the submission: [{}]; {} differing ranges not followed",
        settled.join("; "),
        UNFOLLOWED.swap(0, Ordering::Relaxed),
    );
}

/// For the frame line, when the heap is fed: per frame, the copies queued
/// and their megabytes by [`Event`], the ranges refused and dropped, and
/// the microseconds announcements held the feed's lock. (What the copy
/// queue was sent, and the submissions put behind it: `crate::host`
/// `copy_line`.)
pub(crate) fn line(frames: f64) {
    let c: [u64; 2 * EVENTS + 6] = std::array::from_fn(|i| COUNTS[i].swap(0, Ordering::Relaxed));
    if !made() {
        return;
    }
    #[cfg(feature = "diagnostics")]
    fastcopy::line(frames);
    let n = |v: u64| v as f64 / frames;
    let mb = |v: u64| v as f64 / 1e6 / frames;
    let e = |event: Event| (n(c[2 * event as usize]), mb(c[2 * event as usize + 1]));
    let [w, f, r, k, t, m, p, i, l] = [
        Event::WriteBack,
        Event::Flip,
        Event::TransientRelease,
        Event::TransientKick,
        Event::TransientRetired,
        Event::Material,
        Event::RecordPool,
        Event::InstanceLists,
        Event::Layer,
    ]
    .map(e);
    tracing::debug!(
        "the fed graphics heap per frame: copies queued (MB) at cache write-backs {:.1} ({:.2}), the frame heaps' flip \
         {:.1} ({:.2}), transient releases {:.1} ({:.2}), transient kicks {:.1} ({:.2}), retired transient pages still held at an \
         enqueue {:.1} ({:.2}), the material constants {:.1} \
         ({:.2}), the record pool {:.1} ({:.2}), views' instance lists {:.1} ({:.2}), writes of ours {:.1} ({:.2}); ranges refused in the card's own \
         memory {:.2} ({:.3} MB), dropped before \
         the card buffer was made {:.2} ({:.3} MB); the feed's lock held by announcements {:.0} microseconds; reads of \
         title memory that faulted {:.2}",
        w.0,
        w.1,
        f.0,
        f.1,
        r.0,
        r.1,
        k.0,
        k.1,
        t.0,
        t.1,
        m.0,
        m.1,
        p.0,
        p.1,
        i.0,
        i.1,
        l.0,
        l.1,
        n(c[REFUSED]),
        mb(c[REFUSED + 1]),
        n(c[DROPPED]),
        mb(c[DROPPED + 1]),
        n(c[HELD_US]),
        n(c[FAULTED]),
    );
    lie_line(frames);
    crate::inplace::line(frames);
    crate::heapahead::report(frames);
    crate::heapahead::catch_up_line(frames);
}

/// How the copies of the sends since the last line lie in the card buffer
/// ([`lie`]): sends, their copies; of the copies, sorted by where they go
/// in their send and each held against the furthest byte those before it
/// reach, those that begin before it, at it (and of these, those whose
/// upload piece also begins where that copy's ends), within [`LIE_NEAR`]
/// bytes behind it and those bytes, within [`LIE_CLOSE`] and those bytes,
/// and further.
static LIE: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
const LIE_NEAR: u64 = 64;
const LIE_CLOSE: u64 = 4096;

/// Counts how the copies of one send lie in the card buffer ([`LIE`]), for
/// what fewer and larger copies could be: copies that touch are one copy
/// if their upload pieces touch as well; copies with a gap between are one
/// only by a copy that writes the gap too.
fn lie(queued: &[Queued]) {
    let mut order: Vec<&Queued> = queued.iter().collect();
    order.sort_unstable_by_key(|q| q.at);
    let mut counts = [0u64; 10];
    (counts[0], counts[1]) = (1, order.len() as u64);
    // The copy before that reaches furthest.
    let mut reach: Option<&Queued> = None;
    for q in order {
        if let Some(r) = reach {
            let end = r.at + r.len;
            match q.at.checked_sub(end) {
                None => counts[2] += 1,
                Some(0) => {
                    counts[3] += 1;
                    counts[4] += u64::from(q.buffer == r.buffer && q.offset == r.offset + r.len);
                }
                Some(gap) if gap <= LIE_NEAR => (counts[5], counts[6]) = (counts[5] + 1, counts[6] + gap),
                Some(gap) if gap <= LIE_CLOSE => (counts[7], counts[8]) = (counts[7] + 1, counts[8] + gap),
                Some(_) => counts[9] += 1,
            }
            if q.at + q.len <= end {
                continue;
            }
        }
        reach = Some(q);
    }
    for (sum, n) in LIE.iter().zip(counts) {
        sum.fetch_add(n, Ordering::Relaxed);
    }
}

/// Behind [`line`], where sends were counted ([`lie`]).
fn lie_line(frames: f64) {
    let c = LIE.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
    if c[0] == 0.0 {
        return;
    }
    tracing::info!(
        "the fed graphics heap's copies by where they lie (LARP_CARD_TIMES), per frame: {:.1} sends of {:.1} copies; sorted by where they go in their send, each against the furthest byte those before it reach: {:.1} begin          before it, {:.1} at it ({:.1} of them with their upload pieces touching too), {:.1} within {LIE_NEAR} bytes          behind it ({:.0} bytes between), {:.1} within {LIE_CLOSE} ({:.1} KB between), {:.1} further; the first of          each send and those further make {:.1} blocks",
        c[0],
        c[1],
        c[2],
        c[3],
        c[4],
        c[5],
        c[6],
        c[7],
        c[8] / 1e3,
        c[9],
        c[0] + c[9],
    );
}

/// Whether copies or direct ReBAR BAR1 writes wait for a submission ([`send`]).
pub(crate) fn queued() -> bool {
    // (bandaid `LARP_FEED_REGIONS=1`: marked granules may wait; every submission looks.)
    spans::on()
        || QUEUED.load(Ordering::Acquire)
        || DIRECT_DIRTY.load(Ordering::Acquire)
        || (MAPPED_BASE.load(Ordering::Acquire) != 0
            && (IN_FLIGHT[0].load(Ordering::Acquire) != 0 || IN_FLIGHT[1].load(Ordering::Acquire) != 0))
}

// ---------------------------------------------------------------- bandaid: LARP_FEED_SEND
//
// The feed's own thread and its sends (`ahead`, `drain`, `prepare`, `prepared_send`); the glue is the
// queue: a take flips the epoch and waits for the announcements still copying
// their bytes (`wait_in_flight`, under `DRAIN_LOCK`), and the
// staging pieces (each copy's own and the threads' chunks) are taken by `Feed::taken_by`.
// `LARP_FEED_SEND=lean` is the layer's own send (one batched `copy_send`), so only `ahead` and `prepared`
// take a path of their own.

/// How many copies are queued: written under the feed's lock while the feed's own thread runs, read with
/// none by that thread ([`ahead`]).
static QUEUED_LEN: AtomicUsize = AtomicUsize::new(0);

/// A copy was queued, `len` now in the queue (under the feed's lock): the feed's own thread ([`ahead`]),
/// if there is one, is woken at the first and when a batch is there. (Nothing else with no thread.)
#[inline]
fn queued_now(len: usize) {
    if let Some(Some(thread)) = AHEAD.get() {
        QUEUED_LEN.store(len, Ordering::Relaxed);
        if len == 1 || len == AHEAD_BATCH.load(Ordering::Relaxed) {
            thread.unpark();
        }
    }
}

/// The feed's own thread ([`ahead`]), to wake; `Some(None)`: asked and not there (today's path).
static AHEAD: OnceLock<Option<std::thread::Thread>> = OnceLock::new();

/// How many queued copies wake the feed's own thread before its millisecond is over ([`ahead`]).
static AHEAD_BATCH: AtomicUsize = AtomicUsize::new(usize::MAX);

/// `LARP_FEED_SEND=ahead` or `ahead:<copies>` (off by default): the fed heap's copies go to the copy
/// queue from a thread of the feed's own, `larp-feed-send`, as they are queued, and not from the
/// submitting thread inside the title's execute, which sends only what was queued since that thread's
/// last batch (the tail). The thread is woken by the first copy queued, waits up to a millisecond for
/// more or until `<copies>` (256) are there, and sends them as `Host::feed_copy_send` does. Nothing
/// orders the copy queue against lists sent earlier, so a copy may run as soon as its bytes are in
/// upload memory; what must hold is the order of the copies and that a submission's queue is behind
/// every copy queued before it: [`DRAIN_LOCK`] and `Host::feed_copy_send`.
///
/// `LARP_FEED_SEND=prepared` or `prepared:<copies>`: the same thread records the lists only, and the
/// submissions execute them ([`prepare`], [`prepared_send`]).
///
/// False, and today's path, where the thread could not be started or the process has fewer than four
/// processors (the thread would take time from the threads it is to relieve). The thread is not placed:
/// the system runs it where there is room.
pub(crate) fn ahead() -> bool {
    AHEAD
        .get_or_init(|| {
            let value = std::env::var("LARP_FEED_SEND").ok()?;
            let value = value.trim();
            let (rest, prepare) = match value.strip_prefix("ahead") {
                Some(rest) => (rest, false),
                None => (value.strip_prefix("prepared")?, true),
            };
            let batch = rest.strip_prefix(':').and_then(|n| n.parse::<usize>().ok()).unwrap_or(256).max(1);
            let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
            if processors < 4 {
                tracing::warn!(processors, "the fed graphics heap: no thread of its own for its sends with fewer than four processors (LARP_FEED_SEND=ahead is off)");
                return None;
            }
            AHEAD_BATCH.store(batch, Ordering::Relaxed);
            PREPARE.store(prepare, Ordering::Relaxed);
            match std::thread::Builder::new().name("larp-feed-send".into()).spawn(move || ahead_thread(batch, prepare)) {
                Ok(handle) => {
                    if prepare {
                        tracing::info!(batch, "the fed graphics heap: a thread of its own records its copies' lists ahead of the submissions, which execute them and send the tail (LARP_FEED_SEND=prepared)");
                    } else {
                        tracing::info!(batch, "the fed graphics heap: a thread of its own sends its copies ahead of the submissions, which send the tail (LARP_FEED_SEND=ahead)");
                    }
                    Some(handle.thread().clone())
                }
                Err(e) => {
                    tracing::warn!(error = %e, "the fed graphics heap: its thread could not be started (LARP_FEED_SEND=ahead is off)");
                    AHEAD_BATCH.store(usize::MAX, Ordering::Relaxed);
                    None
                }
            }
        })
        .is_some()
}

/// The feed's own thread ([`ahead`]).
fn ahead_thread(batch: usize, prepare_only: bool) {
    crate::front::critical();
    let Some(host) = crate::host::host() else { return };
    loop {
        // Nothing queued: asleep until an announcement queues the first copy ([`queued_now`]; a wake
        // that came before the sleep ends it at once).
        while !QUEUED.load(Ordering::Acquire) {
            std::thread::park();
        }
        // Up to a millisecond for more, or until a batch is there.
        let since = std::time::Instant::now();
        while QUEUED_LEN.load(Ordering::Relaxed) < batch {
            match std::time::Duration::from_millis(1).checked_sub(since.elapsed()) {
                Some(left) if !left.is_zero() => std::thread::park_timeout(left),
                _ => break,
            }
        }
        let cap = batch.saturating_mul(2);
        let did = if prepare_only { prepare(host, cap) } else { drain(host, None) };
        if !did && QUEUED.load(Ordering::Acquire) {
            // Copies are queued and could not be taken now (a submission is taking them): aside for a
            // moment, not asleep.
            let since = std::time::Instant::now();
            while since.elapsed().as_micros() < 50 {
                std::thread::yield_now();
            }
        }
    }
}

/// The upload buffers of their own of `queued` (no arena) given back to the upload pool for
/// submission `number` (`keep::keep`) or let go once submission `sent` (`None`: the submissions running
/// now) has finished; the buffers placed in title memory ([`Queued::inplace`]) named by them, each once,
/// in one retirement.
fn retire_copies(queued: impl IntoIterator<Item = Queued>, number: u64, sent: Option<u64>) {
    use windows::core::Interface;
    let mut in_place: Vec<ID3D12Resource> = Vec::new();
    for q in queued {
        if q.inplace {
            if !in_place.iter().any(|b| b.as_raw() == q.buffer.as_raw()) {
                in_place.push(q.buffer);
            }
        } else if q.arena.is_none() {
            if let Some(buffer) = keep::keep(q.buffer, number) {
                match sent {
                    Some(number) => crate::host::retire_at(number, buffer),
                    None => crate::host::retire(buffer),
                }
            }
        }
    }
    if !in_place.is_empty() {
        match sent {
            Some(number) => crate::host::retire_at(number, in_place),
            None => crate::host::retire(in_place),
        }
    }
}

/// The copies of `queued` as `Host::feed_copy_send` takes them.
fn feed_copies(queued: &[Queued]) -> Vec<crate::host::FeedCopy<'_>> {
    queued.iter().map(|q| crate::host::FeedCopy { from: &q.buffer, offset: q.offset, at: q.at, len: q.len }).collect()
}

/// [`ahead`]'s send, by the feed's own thread (`number` `None`) and by submission `number` for the
/// tail: every copy queued so far goes to the copy queue in the order queued, under [`DRAIN_LOCK`]. The
/// staging pieces are taken, and upload buffers of their own retired, by the submission's number, or
/// for the feed's thread by the number `Host::feed_copy_send` gives (the first submission that begins
/// after the lists are on the copy queue); until a piece is taken its arena is not used again
/// (`Staging::taken`). False if it sent nothing.
fn drain(host: &crate::host::Host, number: Option<u64>) -> bool {
    let _drain = DRAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (queued, chunks, buffer, wait_slot) = {
        let mut feed = feed();
        match number {
            Some(number) => {
                // (`LARP_FEED_REGIONS=1`: a submission takes the marked granules; the feed's own thread leaves
                // them: taken early they would go up again at the submission.)
                if spans::on() {
                    spans::gather(&mut feed);
                }
                // (As the submission takes it: its pieces by `number`, the direct writes waited for.)
                let (queued, wait_slot) = feed.take_queue(number);
                QUEUED_LEN.store(0, Ordering::Relaxed);
                (queued, Vec::new(), feed.heap.as_ref().map(|heap| heap.shadow.buffer.clone()), wait_slot)
            }
            None => {
                let (queued, chunks, wait_slot) = feed.take_ahead(usize::MAX);
                (queued, chunks, feed.heap.as_ref().map(|heap| heap.shadow.buffer.clone()), wait_slot)
            }
        }
    };
    // The announcements still taking the bytes of what was taken.
    if let Some(slot) = wait_slot {
        wait_in_flight(slot);
    }
    if queued.is_empty() {
        return false;
    }
    // (No card buffer: nothing is queued without one; the pieces are let go all the same.)
    let sent = match &buffer {
        Some(buffer) => host.feed_copy_send(number, buffer, &feed_copies(&queued)),
        None => host.feed_copy_send(number, &queued[0].buffer, &[]),
    };
    if number.is_none() {
        feed().taken_by(&queued, &chunks, sent);
    }
    retire_copies(queued, sent, Some(sent));
    true
}

/// Whether the feed's own thread only prepares (`LARP_FEED_SEND=prepared`, [`prepare`]); set once
/// before the thread starts.
static PREPARE: AtomicBool = AtomicBool::new(false);

/// A submission is inside [`prepared_send`] and takes what is queued itself: set by it under the
/// feed's lock, read by the feed's own thread under that lock ([`prepare`]), cleared once the
/// submission has every prepared batch.
static SUBMITTING: AtomicBool = AtomicBool::new(false);

/// The feed's own thread has taken copies from the queue and not yet put their batch among the
/// prepared: set under the feed's lock ([`prepare`]), so a submission that had the lock afterwards
/// knows whether a batch ahead of its tail is still coming.
static PREPARING: AtomicBool = AtomicBool::new(false);

/// Copies taken from the queue with their lists recorded and closed ([`prepare`]), and the arenas of
/// the threads' chunks taken with them.
struct Batch {
    queued: Vec<Queued>,
    chunks: Vec<usize>,
    lists: crate::host::FeedLists,
}

/// The batches prepared and not yet executed, in the order their copies were queued: put by the
/// feed's own thread ([`prepare`], the only one that puts), taken whole by a submission
/// ([`prepared_send`]). The lock protects that list alone; it is taken with the feed's lock held
/// (by a submission) and with no lock held (by the feed's thread), never the other way round.
static PREPARED: Mutex<Vec<Batch>> = Mutex::new(Vec::new());

/// `LARP_FEED_SEND=prepared` or `prepared:<copies>` (off by default): the feed's own thread
/// ([`ahead`]) does the processor work of the fed heap's sends as the copies are queued, and sends
/// nothing: it takes up to `cap` copies from the head of the queue (waiting, under [`DRAIN_LOCK`], for
/// the announcements still taking their bytes), works out their runs, records and closes their lists
/// (`Host::feed_copy_prepare`) and puts the batch among the prepared. The submitting thread executes
/// the prepared lists where it sends today ([`prepared_send`]), so the copy queue gets the same copies
/// in the same order at the same point of the submission as with the switch off.
///
/// The cap bounds how long a submission can wait for the batch in hand. False if nothing was taken.
fn prepare(host: &crate::host::Host, cap: usize) -> bool {
    let drain_lock = DRAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (queued, chunks, buffer, wait_slot) = {
        let mut feed = feed();
        // A submission inside its send takes the queue itself (and whatever is queued behind what
        // it took is for the next send, to be prepared once it has let go).
        if SUBMITTING.load(Ordering::SeqCst) {
            return false;
        }
        let Some(buffer) = feed.heap.as_ref().map(|heap| heap.shadow.buffer.clone()) else {
            return false;
        };
        let (queued, chunks, wait_slot) = feed.take_ahead(cap);
        if queued.is_empty() {
            return false;
        }
        PREPARING.store(true, Ordering::SeqCst);
        (queued, chunks, buffer, wait_slot)
    };
    if let Some(slot) = wait_slot {
        wait_in_flight(slot);
    }
    drop(drain_lock);
    let lists = host.feed_copy_prepare(&buffer, &feed_copies(&queued));
    PREPARED.lock().unwrap_or_else(|e| e.into_inner()).push(Batch { queued, chunks, lists });
    PREPARING.store(false, Ordering::SeqCst);
    true
}

/// [`send`] under `LARP_FEED_SEND=prepared`, ahead of host submission `number`'s lists (under the
/// submission lock, one at a time): the lists the feed's own thread prepared go to the copy queue in
/// one call, in the order their copies were queued, and behind them the tail, the copies queued
/// since its last batch, as `Host::feed_copy_send` sends them.
///
/// The order: under the feed's lock this thread marks itself ([`SUBMITTING`]) and takes the queue,
/// so the feed's thread takes nothing more; a batch it took before that ([`PREPARING`]) is waited
/// for (at most one, of at most its cap of copies); then everything prepared is ahead of the tail
/// in the queue's order, and what is queued from here on waits for the next send.
fn prepared_send(host: &crate::host::Host, number: u64) {
    let drain_lock = DRAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (mut batches, tail, buffer, wait_slot) = {
        let mut feed = feed();
        SUBMITTING.store(true, Ordering::SeqCst);
        // (`LARP_FEED_REGIONS=1`: a submission takes the marked granules.)
        if spans::on() {
            spans::gather(&mut feed);
        }
        // (As the submission takes it: its pieces by `number`, the direct writes waited for.)
        let (tail, wait_slot) = feed.take_queue(number);
        QUEUED_LEN.store(0, Ordering::Relaxed);
        let batches = std::mem::take(&mut *PREPARED.lock().unwrap_or_else(|e| e.into_inner()));
        for batch in &batches {
            feed.taken_by(&batch.queued, &batch.chunks, number);
        }
        (batches, tail, feed.heap.as_ref().map(|heap| heap.shadow.buffer.clone()), wait_slot)
    };
    if let Some(slot) = wait_slot {
        wait_in_flight(slot);
    }
    drop(drain_lock);
    // A batch the feed's thread had in hand when this thread took the lock: ahead of the tail.
    if PREPARING.load(Ordering::SeqCst) {
        let mut turns = 0u32;
        while PREPARING.load(Ordering::SeqCst) {
            turns += 1;
            if turns < 256 { std::hint::spin_loop() } else { std::thread::yield_now() }
        }
    }
    let late = std::mem::take(&mut *PREPARED.lock().unwrap_or_else(|e| e.into_inner()));
    SUBMITTING.store(false, Ordering::SeqCst);
    if !late.is_empty() {
        let mut feed = feed();
        for batch in &late {
            feed.taken_by(&batch.queued, &batch.chunks, number);
        }
        drop(feed);
        batches.extend(late);
    }
    if !batches.is_empty() {
        let (lists, queued): (Vec<crate::host::FeedLists>, Vec<Vec<Queued>>) =
            batches.into_iter().map(|batch| (batch.lists, batch.queued)).unzip();
        host.feed_copy_execute(number, lists);
        // A buffer of its own is kept until this submission has finished; an arena's piece by its
        // arena.
        retire_copies(queued.into_iter().flatten(), number, None);
    }
    if tail.is_empty() {
        return;
    }
    let Some(buffer) = buffer else { return };
    host.feed_copy_send(Some(number), &buffer, &feed_copies(&tail));
    retire_copies(tail, number, None);
}

/// Drains queued fed-heap copies for submission `number` so `Host::submit`
/// can batch them with disjoint `small_send` copies in one `copy_send` call.
pub(crate) fn take_for_send(number: u64) -> Option<(Vec<Queued>, ID3D12Resource)> {
    let _drain = DRAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if MAPPED_BASE.load(Ordering::Acquire) != 0 && !QUEUED.load(Ordering::Acquire) {
        DIRECT_DIRTY.store(false, Ordering::Release);
        let slot = EPOCH.fetch_xor(1, Ordering::SeqCst) & 1;
        wait_in_flight(slot);
        return None;
    }
    let (queued, buffer, wait_slot) = {
        let mut feed = feed();
        // `LARP_FEED_REGIONS=1`: a submission takes the marked granules.
        if spans::on() {
            spans::gather(&mut feed);
        }
        let (queued, wait_slot) = feed.take_queue(number);
        let heap = feed.heap.as_ref()?;
        (queued, heap.shadow.buffer.clone(), wait_slot)
    };
    if let Some(slot) = wait_slot {
        wait_in_flight(slot);
    }
    drop(_drain);
    if queued.is_empty() {
        return None;
    }
    if crate::cardzones::times() {
        lie(&queued);
    }
    Some((queued, buffer))
}

/// Ahead of host submission `number`'s lists: every copy queued so far goes
/// to the copy queue (`Host::copy_send`), in the order queued, the staging
/// pieces taken by `number`. The submission's queue goes behind them where
/// its lists are sent (`Host::behind_copies`).
pub(crate) fn send(host: &crate::host::Host, number: u64) {
    // `LARP_FEED_SEND=ahead|prepared`: the tail, behind what the feed's own thread sent or prepared.
    if ahead() {
        if PREPARE.load(Ordering::Relaxed) {
            prepared_send(host, number);
        } else {
            let _ = drain(host, Some(number));
        }
        return;
    }
    let _drain = DRAIN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if MAPPED_BASE.load(Ordering::Acquire) != 0 && !QUEUED.load(Ordering::Acquire) {
        DIRECT_DIRTY.store(false, Ordering::Release);
        let slot = EPOCH.fetch_xor(1, Ordering::SeqCst) & 1;
        wait_in_flight(slot);
        return;
    }
    let (queued, buffer, wait_slot) = {
        let mut feed = feed();
        // `LARP_FEED_REGIONS=1`: a submission takes the marked granules.
        if spans::on() {
            spans::gather(&mut feed);
        }
        let (queued, wait_slot) = feed.take_queue(number);
        let Some(heap) = &feed.heap else { return };
        (queued, heap.shadow.buffer.clone(), wait_slot)
    };
    if let Some(slot) = wait_slot {
        wait_in_flight(slot);
    }
    drop(_drain);
    if queued.is_empty() {
        return;
    }
    if crate::cardzones::times() {
        lie(&queued);
    }
    // `LARP_HEAP_COPY_COMPACT=1`: the copies cut to the last writer of each byte (`crate::heapcopies`); the
    // queue's entries stay as they are for what they hold below.
    let compacted = (queued.len() > 1 && crate::host::heap_copy_compact())
        .then(|| crate::host::compact_feed(&queued.iter().map(|q| (q.offset, q.at, q.len)).collect::<Vec<_>>()))
        .flatten();
    let copies: Vec<CopyUp> = match compacted {
        Some(chunks) => chunks
            .into_iter()
            .map(|(i, offset, at, len)| CopyUp {
                class: CopyClass::Heap,
                to: buffer.clone(),
                from: queued[i].buffer.clone(),
                offset,
                at,
                len,
                upload_guard: None,
            })
            .collect(),
        None => queued
            .iter()
            .map(|q| CopyUp {
                class: CopyClass::Heap,
                to: buffer.clone(),
                from: q.buffer.clone(),
                offset: q.offset,
                at: q.at,
                len: q.len,
                upload_guard: None,
            })
            .collect(),
    };
    host.copy_send(number, &copies);
    // A buffer of its own is kept in the upload pool or retired until this
    // submission has finished; an arena's piece by its arena; in-place
    // section buffers deduplicated once per submission.
    let mut in_place: Vec<ID3D12Resource> = Vec::new();
    for q in queued {
        if q.inplace {
            use windows::core::Interface;
            if !in_place.iter().any(|b| b.as_raw() == q.buffer.as_raw()) {
                in_place.push(q.buffer);
            }
        } else if q.arena.is_none() {
            if let Some(buf) = keep::keep(q.buffer, number) {
                crate::host::retire(buf);
            }
        }
    }
    if !in_place.is_empty() {
        crate::host::retire(in_place);
    }
}

#[cfg(test)]
mod fast_copy_tests {
    use super::*;
    use std::time::Duration;

    const PAGE: usize = 4096;

    fn plain_copy(src: usize, dst: *mut u8, len: usize) {
        unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst, len) };
    }

    fn plain_in_place(src: usize, dst: *mut u8, len: usize) -> bool {
        plain_copy(src, dst, len);
        true
    }

    const PLAIN: Copiers = Copiers { in_place: plain_in_place, read_or_zero: plain_copy };

    static BUDGETS: Mutex<Vec<(usize, u32)>> = Mutex::new(Vec::new());

    fn readable(src: usize, len: usize) -> bool {
        let mut budgets = BUDGETS.lock().unwrap();
        for page in src / PAGE..=(src + len - 1) / PAGE {
            if let Some(b) = budgets.iter_mut().find(|b| b.0 == page && b.1 > 0) {
                b.1 -= 1;
                return false;
            }
        }
        true
    }

    fn oracle_in_place(src: usize, dst: *mut u8, len: usize) -> bool {
        if readable(src, len) {
            return plain_in_place(src, dst, len);
        }
        unsafe { std::ptr::write_bytes(dst, 0xee, len / 2) };
        false
    }

    fn oracle_read_or_zero(src: usize, dst: *mut u8, len: usize) {
        if readable(src, len) {
            plain_copy(src, dst, len);
        } else {
            unsafe { std::ptr::write_bytes(dst, 0, len) };
        }
    }

    const ORACLE: Copiers = Copiers { in_place: oracle_in_place, read_or_zero: oracle_read_or_zero };

    fn noise(len: usize, seed: u64) -> Vec<u8> {
        let mut x = seed | 1;
        (0..len)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    fn serial_direct(
        ranges: &[(usize, usize, Event)],
        (start, stop, mapped): (usize, usize, usize),
        own: &[(usize, usize)],
        copier: Copiers,
        tally: &mut Vec<(usize, u64)>,
    ) {
        for &(address, len, event) in ranges {
            if len == 0 {
                continue;
            }
            let end = address.saturating_add(len);
            if address >= stop || end <= start {
                continue;
            }
            let (from, to) = (address.max(start), end.min(stop));
            let mut kept = 0usize;
            for_each_outside(from, to, own, |a, b| {
                let dst = (mapped + (a - start)) as *mut u8;
                if !(copier.in_place)(a, dst, b - a) {
                    tally.push((FAULTED, 1));
                    (copier.read_or_zero)(a, dst, b - a);
                }
                kept += b - a;
                tally.push((2 * event as usize, 1));
                tally.push((2 * event as usize + 1, (b - a) as u64));
                true
            });
            if kept < to - from {
                tally.push((REFUSED, 1));
                tally.push((REFUSED + 1, (to - from - kept) as u64));
            }
        }
    }

    struct Case {
        title: Vec<u8>,
        own: Vec<(usize, usize)>,
        ranges: Vec<(usize, usize, Event)>,
    }

    fn case(seed: u64) -> Case {
        let title = noise(3 << 20, seed);
        let start = title.as_ptr() as usize;
        let stop = start + title.len();
        let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        let mut next = |most: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x as usize) % most
        };
        let mut own = Vec::new();
        let mut at = start + next(1 << 16);
        while at < stop - (1 << 16) {
            let len = PAGE + next(40_000);
            own.push((at, (at + len).min(stop)));
            at += len + 1 + next(400_000);
        }
        let events = [Event::TransientRelease, Event::TransientRetired, Event::WriteBack];
        let mut ranges = Vec::new();
        let mut at = start - 100;
        while at < stop - 300_000 {
            let len = 1 + next(300_000);
            ranges.push((at, len, events[ranges.len() % 3]));
            at += len + PAGE + next(50_000);
        }
        ranges.push((at, 200_000, Event::TransientRelease));
        ranges.push((start - 8192, 4096, Event::TransientRetired));
        ranges.push((stop + 300_000, 4096, Event::TransientRetired));
        ranges.push((start + 77, 0, Event::TransientRelease));
        for i in (1..ranges.len()).rev() {
            ranges.swap(i, next(i + 1));
        }
        Case { title, own, ranges }
    }

    fn heap_of(c: &Case, card: &mut [u8]) -> (usize, usize, usize) {
        let start = c.title.as_ptr() as usize;
        (start, start + c.title.len(), card.as_mut_ptr() as usize)
    }

    fn shared_land(c: &Case, pool: &'static fastcopy::Pool, copier: Copiers) -> (Vec<u8>, Vec<(usize, u64)>, bool, Option<bool>) {
        let mut card = vec![0x5au8; c.title.len()];
        let heap = heap_of(c, &mut card);
        let mut plan = Plan::default();
        let met = direct_plan(&c.ranges, heap, &c.own, &mut plan);
        let mut tally = Vec::new();
        let shared = land(&plan, 0, pool, copier, |at, n| tally.push((at, n)));
        (card, tally, met, shared)
    }

    fn serial_land(c: &Case, copier: Copiers) -> (Vec<u8>, Vec<(usize, u64)>) {
        let mut card = vec![0x5au8; c.title.len()];
        let heap = heap_of(c, &mut card);
        let mut tally = Vec::new();
        serial_direct(&c.ranges, heap, &c.own, copier, &mut tally);
        (card, tally)
    }

    fn leaked(helpers: usize) -> &'static fastcopy::Pool {
        Box::leak(Box::new(fastcopy::Pool::new(helpers, Duration::from_micros(50))))
    }

    fn plan_of(c: &Case) -> Plan {
        let mut plan = Plan::default();
        let start = c.title.as_ptr() as usize;
        direct_plan(&c.ranges, (start, start + c.title.len(), 0x1000), &c.own, &mut plan);
        plan
    }

    #[test]
    fn shared_landing_matches_the_serial_fast_path_byte_for_byte_and_count_for_count() {
        for helpers in [0, 1, 3] {
            let pool = leaked(helpers);
            for seed in 1..5u64 {
                let c = case(seed);
                assert!(!fastcopy::overlapping(&plan_of(&c).pieces));
                let (want, want_tally) = serial_land(&c, PLAIN);
                let (got, got_tally, met, shared) = shared_land(&c, pool, PLAIN);
                assert!(met);
                assert_eq!(shared.is_some(), helpers > 0, "helpers {helpers} seed {seed}");
                assert!(want == got, "helpers {helpers} seed {seed}: card bytes differ");
                assert_eq!(want_tally, got_tally, "helpers {helpers} seed {seed}: counts differ");
            }
        }
    }

    #[test]
    fn shared_landing_through_the_fault_safe_copier_matches_the_serial_one() {
        let _w4_guard = crate::w4::TEST_GATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let pool = leaked(2);
        let real = Copiers { in_place: copy_in_place, read_or_zero };
        for seed in 7..9u64 {
            let c = case(seed);
            let (want, want_tally) = serial_land(&c, real);
            let (got, got_tally, _, shared) = shared_land(&c, pool, real);
            assert!(shared.is_some());
            assert!(want == got, "seed {seed}: card bytes differ");
            assert_eq!(want_tally, got_tally);
        }
    }

    fn with_budgets<R>(budgets: &[(usize, u32)], f: impl FnOnce() -> R) -> R {
        *BUDGETS.lock().unwrap() = budgets.to_vec();
        let r = f();
        BUDGETS.lock().unwrap().clear();
        r
    }

    #[test]
    fn a_faulted_piece_gets_one_in_place_attempt_then_its_fallback_in_serial_order() {
        let c = case(21);
        let plan = plan_of(&c);
        let mut big = plan.pieces.iter().filter(|p| p.len > 8 * PAGE).map(|p| p.src);
        let (one, two, three) = (big.next().unwrap(), big.next().unwrap(), big.next().unwrap());
        let page = |a: usize| a / PAGE;
        let fail_once = [(page(one + 2 * PAGE), 1)];
        let fail_twice = [(page(one + 2 * PAGE), 2)];
        let scenarios: [&[(usize, u32)]; 4] = [
            &fail_once,
            &fail_twice,
            &[(page(one + 2 * PAGE), u32::MAX)],
            &[(page(one + 2 * PAGE), 1), (page(two), 2), (page(three + PAGE), 1), (page(three + 5 * PAGE), 1)],
        ];
        let (clean, _) = serial_land(&c, PLAIN);
        let once = with_budgets(&fail_once, || serial_land(&c, ORACLE).0);
        let twice = with_budgets(&fail_twice, || serial_land(&c, ORACLE).0);
        assert!(once == clean && twice != clean, "fail-once must land the bytes and fail-twice zeros");
        for helpers in [0, 2] {
            let pool = leaked(helpers);
            for (k, budgets) in scenarios.iter().enumerate() {
                let (want, want_tally) = with_budgets(budgets, || serial_land(&c, ORACLE));
                let (got, got_tally, _, shared) = with_budgets(budgets, || shared_land(&c, pool, ORACLE));
                assert!(want_tally.contains(&(FAULTED, 1)), "scenario {k}: nothing faulted");
                assert_eq!(shared.is_some(), helpers > 0);
                assert!(want == got, "helpers {helpers} scenario {k}: card bytes differ");
                assert_eq!(want_tally, got_tally, "helpers {helpers} scenario {k}: counts differ");
            }
        }
        let mut doubled = case(22);
        let first = (doubled.title.as_ptr() as usize + 0x10_0000, 16 * PAGE, Event::TransientRetired);
        doubled.ranges = vec![first, (first.0 + PAGE, PAGE, Event::TransientRetired), first];
        doubled.own.clear();
        let budgets = [(page(first.0 + PAGE), 2)];
        let pool = leaked(2);
        let (want, want_tally) = with_budgets(&budgets, || serial_land(&doubled, ORACLE));
        let (got, got_tally, _, shared) = with_budgets(&budgets, || shared_land(&doubled, pool, ORACLE));
        assert!(shared.is_none(), "a batch writing one byte twice is not shared");
        assert!(want == got && want_tally == got_tally);
    }

    #[test]
    fn only_two_or_more_pieces_apart_in_card_and_title_pages_reaching_min_are_shareable() {
        let at = |o: usize, len: usize| fastcopy::Piece { src: 0x10_0000 + o, dst: 0x90_0000 + o, len };
        assert!(!shareable(&[], 0));
        assert!(!shareable(&[at(0, 1 << 20)], 0));
        assert!(shareable(&[at(0, 300), at(PAGE, 700)], 1000));
        assert!(!shareable(&[at(0, 300), at(PAGE, 700)], 1001));
        assert!(!shareable(&[at(0, 300), at(300, 700)], 0));
        let far = fastcopy::Piece { src: 0x20_0000, dst: 0x90_0000 + 299, len: 10 };
        assert!(!shareable(&[at(0, 300), far], 0));
        assert!(shareable(&[at(0, 299), far], 0));
    }

    #[test]
    fn a_batch_not_shared_goes_range_by_range_in_order_and_a_shared_one_not_again() {
        let ranges = [
            (0x1000, 0x400, Event::TransientRelease),
            (0x9000, 0, Event::TransientRetired),
            (0x1000, 0x400, Event::TransientRetired),
        ];
        let mut sent = Vec::new();
        assert!(!routed(&ranges, |_| false, |a, n, e| sent.push((a, n, e))));
        assert_eq!(sent, ranges.to_vec());
        let mut offered = Vec::new();
        sent.clear();
        assert!(routed(&ranges, |r| {
            offered.extend_from_slice(r);
            true
        }, |a, n, e| sent.push((a, n, e))));
        assert_eq!(offered, ranges.to_vec());
        assert!(sent.is_empty());
    }

    #[test]
    fn only_a_direct_unchecked_batch_of_at_least_min_bytes_is_shared() {
        assert!(shares(0x2000, 0x9000, false, 1000, 1000));
        assert!(shares(0x2000, 0x9000, false, 1001, 1000));
        assert!(!shares(0x2000, 0x9000, false, 999, 1000));
        assert!(!shares(0, 0x9000, false, 1 << 30, 1000));
        assert!(!shares(0x2000, 0, false, 1 << 30, 1000));
        assert!(!shares(0x2000, 0x9000, true, 1 << 30, 1000));
        assert_eq!(batch_bytes(&[(0, usize::MAX, Event::Layer), (0, 5, Event::Layer)]), usize::MAX);
        assert_eq!(batch_bytes(&[(0, 7, Event::Layer), (0, 5, Event::Layer)]), 12);
    }

    #[test]
    fn ranges_wholly_outside_the_heap_meet_nothing_and_copy_nothing() {
        let title = noise(1 << 16, 3);
        let start = title.as_ptr() as usize;
        let stop = start + title.len();
        let ranges = [
            (start - 4096, 4096, Event::TransientRetired),
            (stop, 1 << 20, Event::TransientRelease),
            (start + 64, 0, Event::TransientRelease),
        ];
        let mut plan = Plan::default();
        assert!(!direct_plan(&ranges, (start, stop, 0x1000), &[], &mut plan));
        assert!(plan.pieces.is_empty() && plan.steps.is_empty());
    }

    #[test]
    fn a_range_under_the_cards_own_memory_is_refused_there_and_counted() {
        let start = 0x100_0000usize;
        let stop = start + 0x10_0000;
        let mapped = 0x900_0000usize;
        let own = [(start + 0x100, start + 0x200), (start + 0x800, start + 0x900)];
        let mut plan = Plan::default();
        assert!(direct_plan(&[(start, 0x1000, Event::TransientRetired)], (start, stop, mapped), &own, &mut plan));
        assert_eq!(
            plan.pieces,
            vec![
                fastcopy::Piece { src: start, dst: mapped, len: 0x100 },
                fastcopy::Piece { src: start + 0x200, dst: mapped + 0x200, len: 0x600 },
                fastcopy::Piece { src: start + 0x900, dst: mapped + 0x900, len: 0x700 },
            ]
        );
        let e = 2 * Event::TransientRetired as usize;
        let (c, n) = (Step::Copy, Step::Count);
        assert_eq!(
            plan.steps,
            vec![c(0), n(e, 1), n(e + 1, 0x100), c(1), n(e, 1), n(e + 1, 0x600), c(2), n(e, 1), n(e + 1, 0x700), n(REFUSED, 1), n(REFUSED + 1, 0x200)]
        );
    }
}
