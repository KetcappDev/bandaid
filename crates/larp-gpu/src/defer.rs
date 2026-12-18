//! bandaid, stage 1: a title list's calls are only written down on the
//! title's thread and translated by threads of ours (`LARP_DEFER=1`, off
//! by default).
//!
//! From its reset a list is *noting*: each call that can be put off
//! appends a [`Note`] (its arguments, copies of what they point at, and
//! what the call would have read from the thread's own notes or from
//! descriptors that may be written again right after: `crate::tablefill`'s
//! fill note, the target and depth view records). At the list's close the
//! notes go to the threads of [`start`], which run them in order through
//! the methods there were before (`crate::list::replay`) on the list's own
//! host list and state. Whoever needs the list translated ([`settle`]: the
//! title's execute, a reset, a release, any call that is not written down)
//! takes the translation over if no thread has begun it, or waits for the
//! one that has. A call that is not written down while the list is noting
//! makes the calling thread run the notes so far itself; the rest of that
//! list is then recorded directly, as without the switch.
//!
//! What is read later than before: all that the console's card reads when
//! the list runs (table records, layouts, constants, vertex and index
//! bytes, indirect arguments). Pipelines named are held from the note to
//! the end of the translation (the title may release one before it submits
//! the list, `crate::draw` `bind`).

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::descriptor::RtvRecord;
use crate::draw::{IndexView, VertexView};

/// A list's phases ([`Slot::phase`]).
pub(crate) const DIRECT: u8 = 0;
pub(crate) const NOTING: u8 = 1;
pub(crate) const QUEUED: u8 = 2;
pub(crate) const RUNNING: u8 = 3;

/// A call written down. Places (`at`) are into the vectors of [`Notes`].
#[derive(Clone, Copy)]
pub(crate) enum Note {
    Reset(usize),
    Close,
    Pipeline(usize),
    Topology(u32),
    Viewports { at: u32, count: u32 },
    Scissors { at: u32, count: u32 },
    BlendFactor(Option<[f32; 4]>),
    StencilRef(u32),
    DepthBounds(f32, f32),
    QuadMask(u64),
    Heaps { at: u32, count: u32 },
    Table { compute: bool, slot: u32, handle: u64, noted: Option<u64> },
    /// `crate::port`: after a [`Note::Table`], the words of that table as its fill left it, at `at` of the
    /// notes' words.
    Port { compute: bool, slot: u32, at: u32 },
    Constants { compute: bool, slot: u32, offset: u32, at: u32, count: u32 },
    View { compute: bool, slot: u32, address: u64, size: u64 },
    IndexBuffer(Option<IndexView>),
    VertexBuffers { start: u32, count: u32, at: u32, clear: bool },
    Targets(u32),
    Draw([u32; 4]),
    DrawIndexed([u32; 5]),
    Dispatch { x: u32, y: u32, z: u32, threads: bool },
    DispatchMesh(u32),
    ExecuteIndirect { signature: usize, max: u32, arguments: usize, offset: u64, count: usize, count_offset: u64 },
    BarrierGroups { at: u32, count: u32 },
    Clear(u32),
    CopyBufferRegion { dst: usize, dst_offset: u64, src: usize, src_offset: u64, len: u64 },
    CopyResource { dst: usize, src: usize },
    UploadBlock { at: u64, size: u64 },
    /// A bottom-of-pipe write that ends no host list: a 32-bit value (kind 0), a 64-bit one
    /// (1), the card's clock (2), the system's (3).
    Write { address: u64, value: u64, kind: u8 },
}

/// The targets of a call, with the view records read at the call.
#[derive(Clone)]
pub(crate) struct Targets {
    pub(crate) handles: Vec<u64>,
    pub(crate) depth: u64,
    pub(crate) views: Vec<Option<RtvRecord>>,
    pub(crate) depth_view: Option<RtvRecord>,
}

/// A clear, with the view record read at the call.
pub(crate) struct Clear {
    pub(crate) record: Option<RtvRecord>,
    pub(crate) depth_clear: bool,
    pub(crate) color: Option<[f32; 4]>,
    pub(crate) flags: u32,
    pub(crate) depth: f32,
    pub(crate) stencil: u8,
    pub(crate) rects: Vec<[i32; 4]>,
}

/// The calls of a list written down, in order.
#[derive(Default)]
pub(crate) struct Notes {
    /// `crate::port`: the view heap the title bound last in these notes (0: none yet).
    pub(crate) heap0: u64,
    /// `crate::port`: the notes' place in the order of lists, live from before their first ported fill; the
    /// state that replays them takes it over (`crate::draw`'s `State::port_words`).
    pub(crate) port_live: std::sync::Mutex<crate::descriptor::stage::Live>,
    pub(crate) notes: Vec<Note>,
    /// Root constants' words.
    pub(crate) words: Vec<u32>,
    /// Heaps; barrier groups (per call: the groups' two words each with the
    /// records' place in this vector for their address, then the records).
    pub(crate) wide: Vec<u64>,
    pub(crate) vertex: Vec<VertexView>,
    pub(crate) viewports: Vec<windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT>,
    pub(crate) rects: Vec<windows::Win32::Foundation::RECT>,
    pub(crate) targets: Vec<Targets>,
    pub(crate) clears: Vec<Clear>,
    /// Pipelines held until the notes have run.
    pub(crate) pins: Vec<usize>,
    /// Draws written down since the list's reset or its last cut ([`cut`]).
    pub(crate) draws: u32,
    /// The persistent tables bound now (`crate::tablefill`): graphics or compute, root slot,
    /// the table's index.
    bound: Vec<(bool, u32, u32)>,
    /// One of `bound` came since the last draw, dispatch or indirect execution.
    bound_new: bool,
    /// The persistent tables a draw, dispatch or indirect execution of these notes was written
    /// down with bound: counted in [`TABLE_PENDING`] until the notes have run.
    pending: Vec<u32>,
    /// `LARP_XLATE_EARLY=count`, [`early_drew`]: the note count at the last stretch that would have been handed
    /// over.
    early_mark: usize,
}

impl Notes {
    pub(crate) fn clear(&mut self) {
        self.early_mark = 0;
        self.heap0 = 0;
        self.port_live.get_mut().unwrap_or_else(|e| e.into_inner()).end();
        self.notes.clear();
        self.words.clear();
        self.wide.clear();
        self.vertex.clear();
        self.viewports.clear();
        self.rects.clear();
        self.targets.clear();
        self.clears.clear();
        self.draws = 0;
        self.ran();
        self.bound.clear();
        self.bound_new = false;
    }

    /// A table is bound at a root slot: remembered if it is a persistent one (bound with no
    /// fill note at a persistent table's address).
    pub(crate) fn table_bound(&mut self, compute: bool, slot: u32, handle: u64, noted: Option<u64>) {
        if let Some(k) = self.bound.iter().position(|b| b.0 == compute && b.1 == slot) {
            self.bound.swap_remove(k);
        }
        if noted.is_none()
            && let Some(i) = crate::tablefill::persistent_at(handle)
            && (i as usize) < TABLES
        {
            self.bound.push((compute, slot, i));
            self.bound_new = true;
        }
    }

    /// A draw, dispatch or indirect execution was written down: it reads the persistent tables
    /// bound now as they are now, so a write into one of them waits for these notes
    /// ([`before_table_write`]).
    #[inline]
    pub(crate) fn worked(&mut self) {
        if self.bound_new {
            self.bound_new = false;
            for &(_, _, i) in &self.bound {
                if !self.pending.contains(&i) {
                    self.pending.push(i);
                    TABLE_PENDING[i as usize].fetch_add(1, Ordering::AcqRel);
                }
            }
        }
    }

    /// The notes have run (or are dropped): no write waits for them any more.
    fn ran(&mut self) {
        for i in self.pending.drain(..) {
            TABLE_PENDING[i as usize].fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Holds `pipeline` until the notes have run.
    pub(crate) fn pin(&mut self, pipeline: crate::object::This) -> usize {
        if !pipeline.is_null() {
            crate::object::add_ref(pipeline);
            self.pins.push(pipeline as usize);
        }
        pipeline as usize
    }
}

/// The most persistent tables counted each on its own ([`TABLE_PENDING`]); one past them is
/// not tracked (none is: the title has a few hundred).
const TABLES: usize = 4096;
/// Per persistent table: the stretches of notes not yet run that hold a draw written down with
/// the table bound.
static TABLE_PENDING: [AtomicU32; TABLES] = [const { AtomicU32::new(0) }; TABLES];
/// The lists whose calls are written down, with what they keep for this: for a write into a
/// persistent table, which cuts the lists that drew with it ([`before_table_write`]).
static LISTS: Mutex<Vec<(usize, Arc<Slot>)>> = Mutex::new(Vec::new());

/// What a list keeps for this.
pub(crate) struct Slot {
    /// In [`LISTS`].
    listed: std::sync::atomic::AtomicBool,
    /// `LARP_PLACE=demand`: the translating thread running the notes now (its number + 1; 0: none, or a thread of
    /// the title's).
    pub(crate) runner: AtomicU32,
    pub(crate) phase: AtomicU8,
    pub(crate) notes: Mutex<Notes>,
    /// The pieces cut off the recording so far ([`cut`]), in order, until the list's thread
    /// takes their host lists ([`take_pieces`]).
    pieces: Mutex<Vec<Arc<Piece>>>,
    /// How many those are (read on every call of the list's, so not behind the lock).
    pub(crate) pieces_out: AtomicU32,
    /// `LARP_EXEC_AGE`: when the list was closed (us since the first list).
    t_close: AtomicU64,
    /// `list/thin.rs`, `LARP_XLATE_EARLY`: the stretches of the recording handed to the translating threads
    /// while the title still records ([`hand_over`]), in order.
    stream: Mutex<Stream>,
    /// How many of those are handed over and not yet run (read without the lock).
    streaming: AtomicU32,
}

/// `list/thin.rs` `Recording`'s `chunks` and `scheduled`, `LARP_XLATE_EARLY`: what a list keeps of its stretches
/// handed over while the title records it.
#[derive(Default)]
struct Stream {
    /// Handed over, not yet begun, in the order written.
    chunks: VecDeque<Notes>,
    /// A thread runs them now ([`stream_run`]): no other begins one.
    busy: bool,
    /// A [`Job::Stream`] was given or a thread runs them: nothing more to give until that thread finds none
    /// left. While it is set, the list's close leaves its last notes to that thread ([`queue`]).
    scheduled: bool,
    /// The pipeline the title had set at the last hand-over (each stretch holds it until it has run).
    pipeline: usize,
    /// A run stretch's vectors, for the next hand-over.
    spare: Option<Notes>,
}

/// `LARP_EXEC_AGE=<ms>`, off by default: a translating thread takes first the list that has waited longest in the
/// line once it has waited more than this since its close (the executes stood for lists that waited 3-5 ms in the
/// line); otherwise the line's order.
fn exec_age_us() -> u64 {
    static AGE: OnceLock<u64> = OnceLock::new();
    *AGE.get_or_init(|| {
        let ms = std::env::var("LARP_EXEC_AGE").ok().and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(0.0);
        if ms > 0.0 {
            tracing::info!("deferred lists: a list waiting more than {ms} ms since its close is taken first (LARP_EXEC_AGE)");
        }
        (ms * 1000.0) as u64
    })
}

/// The next job off `ready`: by [`exec_age_us`] if on, else the first.
fn next_job(ready: &mut VecDeque<Job>) -> Option<Job> {
    let age = exec_age_us();
    if age > 0 && ready.len() > 1 {
        let now = now_us();
        let oldest = ready
            .iter()
            .enumerate()
            .filter_map(|(i, j)| match j {
                Job::List(_, s) => {
                    let closed = s.t_close.load(Ordering::Relaxed);
                    (closed != 0 && now.saturating_sub(closed) > age).then_some((closed, i))
                }
                Job::Piece(..) | Job::Stream(..) => None,
            })
            .min();
        if let Some((_, i)) = oldest
            && i != 0
        {
            return ready.remove(i);
        }
    }
    ready.pop_front()
}

/// Us since the first ask (for [`Slot`]'s times).
fn now_us() -> u64 {
    static BASE: OnceLock<std::time::Instant> = OnceLock::new();
    BASE.get_or_init(std::time::Instant::now).elapsed().as_micros() as u64
}

impl Slot {
    pub(crate) fn new() -> Arc<Slot> {
        Arc::new(Slot {
            listed: std::sync::atomic::AtomicBool::new(false),
            phase: AtomicU8::new(DIRECT),
            runner: AtomicU32::new(0),
            notes: Mutex::new(Notes::default()),
            pieces: Mutex::new(Vec::new()),
            pieces_out: AtomicU32::new(0),
            t_close: AtomicU64::new(0),
            stream: Mutex::new(Stream::default()),
            streaming: AtomicU32::new(0),
        })
    }
}

/// A stretch of a list's calls cut off while the title still records the list
/// (`LARP_DEFER_PIECE=<draws>`): translated on its own, into a host list and a draw state of
/// its own, so that the stretches of one long list are translated side by side. Its notes
/// begin with what the title had set when the stretch began ([`cut`]), so the state needs
/// nothing from the stretch before. The host list becomes a part of the title's list ahead
/// of the one the list ends in (`crate::list`'s `Part`, as the parts after a wait for a
/// memory value are), and its state goes with it to the submission.
pub(crate) struct Piece {
    phase: AtomicU8,
    notes: Mutex<Notes>,
    /// The host list and state it was translated into, once it is ([`DIRECT`]).
    made: Mutex<Option<(crate::host::HostList, crate::draw::State)>>,
}

// SAFETY: D3D12 objects are free-threaded (as `crate::list`'s idle lists say); a piece's host
// list is used by the one thread that runs the piece, then put behind `made`'s lock and taken
// out once, by the list's thread.
unsafe impl Send for Piece {}
// SAFETY: as above; everything in it is behind a lock or atomic.
unsafe impl Sync for Piece {}

/// Whether lists are written down now (`LARP_DEFER=1` at the start; the in-game menu switches it, [`set_on`]).
/// Read at each list's reset: a list keeps the way it began until its next reset.
static ON: AtomicU8 = AtomicU8::new(0);
/// Whether the builders were ever started (a list written down may still wait for them after the switch is off).
static EVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[inline]
pub(crate) fn on() -> bool {
    match ON.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => {
            let on = std::env::var("LARP_DEFER").is_ok_and(|v| v.trim() == "1");
            if on {
                start_once();
            }
            let _ = ON.compare_exchange(0, if on { 2 } else { 1 }, Ordering::Relaxed, Ordering::Relaxed);
            ON.load(Ordering::Relaxed) == 2
        }
    }
}

/// Whether any list may have been written down: the builders were started at some time.
#[inline]
pub(crate) fn ever() -> bool {
    on() || EVER.load(Ordering::Relaxed)
}

/// The builders' threads, started once.
fn start_once() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        EVER.store(true, Ordering::Relaxed);
        start();
    });
}

/// Lists written down and translated by the builders from their next reset on (`on`), or recorded directly on the
/// title's threads; from the in-game menu. Lists already written down are translated as before.
pub fn set_on(on: bool) {
    let _ = self::on();
    if on {
        start_once();
    }
    ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
    tracing::info!(on, "deferred lists: builders switched in the in-game menu");
}

/// Whether the builders take the lists now.
pub fn now() -> bool {
    on()
}

thread_local! {
    /// The list whose notes this thread runs.
    static REPLAYING: Cell<usize> = const { Cell::new(0) };
    /// With [`REPLAYING`], for a piece: the host list and state its notes run on, in place of
    /// the list's own.
    static PIECE: Cell<(*const crate::host::HostList, *const crate::list::RecorderCell<crate::draw::State>)> =
        const { Cell::new((std::ptr::null(), std::ptr::null())) };
}

/// Whether this thread runs notes of `list` now.
#[inline]
pub(crate) fn replaying_list(list: usize) -> bool {
    REPLAYING.get() == list
}

/// If this thread runs a piece of `list` now: the host list its calls go to.
#[inline]
pub(crate) fn piece_host<'a>(list: usize) -> Option<&'a crate::host::HostList> {
    if REPLAYING.get() != list {
        return None;
    }
    // SAFETY: set by `run_piece` for the time it runs the notes, to a host list it owns.
    unsafe { PIECE.get().0.as_ref() }
}

/// If this thread runs a piece of `list` now: the state its calls go to.
#[inline]
pub(crate) fn piece_state<'a>(list: usize) -> Option<&'a crate::list::RecorderCell<crate::draw::State>> {
    if REPLAYING.get() != list {
        return None;
    }
    // SAFETY: as in `piece_host`.
    unsafe { PIECE.get().1.as_ref() }
}

/// After how many draws a list's recording is cut (`LARP_DEFER_PIECE`; 0, the default: never).
#[inline]
pub(crate) fn piece() -> u32 {
    static N: AtomicU32 = AtomicU32::new(u32::MAX);
    match N.load(Ordering::Relaxed) {
        u32::MAX => {
            let n = std::env::var("LARP_DEFER_PIECE").ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0).min(1 << 20);
            N.store(n, Ordering::Relaxed);
            n
        }
        n => n,
    }
}

/// Whether this thread runs a list's notes now.
#[inline]
pub(crate) fn replaying() -> bool {
    REPLAYING.get() != 0
}

/// Work for the translating threads: a list's notes after its close, or a piece of one.
enum Job {
    List(usize, Arc<Slot>),
    Piece(usize, Arc<Piece>),
    /// `list/thin.rs`, `LARP_XLATE_EARLY`: the stretches of a list still recorded ([`hand_over`]).
    Stream(usize, Arc<Slot>),
}

impl Job {
    /// Runs it, if no thread has begun it; `worker`: on a translating thread (for the counts).
    fn run(self, worker: bool) {
        match self {
            Job::Stream(list, slot) => {
                stream_run(list, &slot, false);
                // The list was closed while its stretches were still to run ([`queue`] gave no job for its last
                // notes): taken on here, behind them, on the same thread. (If another thread runs the stretches
                // now, that thread does this when it is done; a thread that settles the list may have taken it.)
                if slot.phase.load(Ordering::Acquire) == QUEUED
                    && slot.phase.compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok()
                {
                    add(if worker { C_BY_WORKER } else { C_BY_WAITER }, 1);
                    add_early(E_FINAL_BY_RUNNER, 1);
                    run(list, &slot);
                }
            }
            Job::List(list, slot) => {
                if slot.phase.compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    add(if worker { C_BY_WORKER } else { C_BY_WAITER }, 1);
                    run(list, &slot);
                }
            }
            Job::Piece(list, piece) => {
                if piece.phase.compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    if worker {
                        add(C_PIECE_BY_WORKER, 1);
                    }
                    run_piece(list, &piece);
                }
            }
        }
    }
}

struct Pool {
    ready: Mutex<VecDeque<Job>>,
    work: Condvar,
    /// `LARP_DEFER_STICKY=1` (a test switch): a line per translating thread in place of the one
    /// they share; empty without the switch.
    own: Vec<(Mutex<VecDeque<Job>>, Condvar)>,
}
static POOL: OnceLock<Pool> = OnceLock::new();

/// The calling title thread's number among the threads that gave work, for `LARP_DEFER_STICKY=1`:
/// all its lists go to the translating thread of that number (modulo their count).
fn mine() -> usize {
    thread_local! {
        static MINE: Cell<usize> = const { Cell::new(usize::MAX) };
    }
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let mut i = MINE.get();
    if i == usize::MAX {
        i = NEXT.fetch_add(1, Ordering::Relaxed) as usize;
        MINE.set(i);
    }
    i
}

/// Hands `job` to the translating threads: to the line they share, or with `LARP_DEFER_STICKY=1`
/// to the one thread that takes everything the calling thread gives. (Why the switch: with the
/// shared line any of our threads records any of the title's lists into its host list, a list
/// of one title thread by another of ours each frame; with it, the host lists of one title
/// thread are always recorded by the same thread of ours, as they are without deferral. It
/// tests whether that is what sets the driver's background threads working.)
fn give(pool: &Pool, job: Job) {
    if pool.own.is_empty() {
        let mut ready = locked(&pool.ready, L_READY);
        ready.push_back(job);
        drop(ready);
        pool.work.notify_one();
    } else if let Some((line, work)) = pool.own.get(mine() % pool.own.len()) {
        locked(line, L_READY).push_back(job);
        work.notify_one();
    }
}

/// A job off the line, for a title thread that helps while it waits: the shared line's first,
/// or with `LARP_DEFER_STICKY=1` the first of the calling thread's own translating thread.
fn take(pool: &Pool) -> Option<Job> {
    if pool.own.is_empty() {
        locked(&pool.ready, L_READY).pop_front()
    } else {
        pool.own.get(mine() % pool.own.len()).and_then(|(line, _)| locked(line, L_READY).pop_front())
    }
}
/// Signalled whenever a list's notes have run.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());

const C_QUEUED: usize = 0;
const C_BY_WORKER: usize = 1;
const C_BY_WAITER: usize = 2;
const C_CAUGHT_UP: usize = 3;
const C_WAITS: usize = 4;
const C_WAIT_NS: usize = 5;
const C_NOTES: usize = 6;
const C_RUN_NS: usize = 7;
const C_CAUGHT_NOTES: usize = 8;
const C_MOST_RUN_NS: usize = 9;
const C_EXEC_WAIT_NS: usize = 10;
const C_PIECES: usize = 11;
const C_PIECE_BY_WORKER: usize = 12;
const C_PIECE_NS: usize = 13;
const C_PIECE_WAIT_NS: usize = 14;
const C_CUT_NS: usize = 15;
const C_TABLE_WRITES: usize = 16;
const C_TABLE_FOUND: usize = 17;
const C_TABLE_CUTS: usize = 18;
const C_TABLE_WAIT_NS: usize = 19;
const C_TABLE_HELPED: usize = 22;
/// `LARP_EXEC_HELP=1`: later lists of a submission its waiting thread translated, the time it spent
/// on them, and waits that ended with no sleep (the help outlasted the list awaited).
const C_HELP_LISTS: usize = 23;
const C_HELP_NS: usize = 24;
const C_HELP_NO_WAIT: usize = 25;
/// `LARP_EXEC_ORDER=1`: lists moved to the front of the line at their execute.
const C_FRONTED: usize = 26;
static COUNTS: [AtomicU64; 27] = [const { AtomicU64::new(0) }; 27];


/// A list's calls begin to be written down: it is listed, once ([`LISTS`]).
pub(crate) fn listed(list: usize, slot: &Arc<Slot>) {
    if !slot.listed.swap(true, Ordering::AcqRel) {
        locked(&LISTS, L_LISTS).push((list, slot.clone()));
    }
}

/// The title releases the list.
pub(crate) fn unlisted(list: usize, slot: &Slot) {
    if slot.listed.swap(false, Ordering::AcqRel) {
        locked(&LISTS, L_LISTS).retain(|l| l.0 != list);
    }
}

/// Whether a write into a persistent table waits for the draws written down with it bound
/// (`LARP_DEFER_TABLES`: `wait`, the default; `off` only counts the writes that would wait).
fn tables_wait() -> bool {
    static WAIT: OnceLock<bool> = OnceLock::new();
    *WAIT.get_or_init(|| std::env::var("LARP_DEFER_TABLES").map_or(true, |v| v.trim() != "off"))
}

/// The title is about to write view descriptors into persistent table `i` (the device's
/// descriptor copy, the only writer of these tables; `crate::descriptor`).
///
/// A bind reads a persistent table when it translates a draw, and the console reads it when
/// the title records the draw: the title writes such a table again for a later pass while
/// lists that drew with its earlier content are closed or still recorded elsewhere. With the
/// draws only written down, their translation would read the later content (seen as hair
/// and cloth lit wrongly). So the write waits here until every stretch of notes that holds a
/// draw written down with the table bound has run: the lists still being written down that
/// drew with it are cut at this point (the stretch so far becomes a piece, which the
/// translating threads take; what the list's thread writes down from here on reads the new
/// content, as it would have), and this thread takes work off the translating threads' line
/// while it waits. Nothing a translating thread does waits for this thread.
pub(crate) fn before_table_write(i: u32) {
    if (i as usize) >= TABLES || replaying() {
        return;
    }
    add(C_TABLE_WRITES, 1);
    if TABLE_PENDING[i as usize].load(Ordering::Acquire) == 0 {
        return;
    }
    add(C_TABLE_FOUND, 1);
    let Some(pool) = POOL.get() else {
        return;
    };
    if !tables_wait() {
        return;
    }
    let since = std::time::Instant::now();
    loop {
        let lists: Vec<(usize, Arc<Slot>)> = locked(&LISTS, L_LISTS).clone();
        for (list, slot) in &lists {
            if slot.phase.load(Ordering::Acquire) != NOTING {
                continue;
            }
            let mut n = locked(&slot.notes, L_NOTES);
            // (Not a list at its close: its notes are complete and go to the line whole.)
            if slot.phase.load(Ordering::Acquire) == NOTING
                && n.pending.contains(&i)
                && !matches!(n.notes.last(), Some(Note::Close))
            {
                // `LARP_XLATE_EARLY`: the notes so far go on as a stretch of the list's own (translated in order
                // into its host list), not as a piece: a piece's host list would stand ahead of the stretches
                // already translated into the list's own.
                if early_live() {
                    hand_over(*list, slot, &mut n, true);
                } else {
                    cut(*list, slot, &mut n);
                }
                add(C_TABLE_CUTS, 1);
            }
        }
        if TABLE_PENDING[i as usize].load(Ordering::Acquire) == 0 {
            break;
        }
        let job = take(pool);
        match job {
            Some(job) => {
                add(C_TABLE_HELPED, 1);
                job.run(false);
            }
            None => {
                let done = locked(&DONE.0, L_DONE);
                if TABLE_PENDING[i as usize].load(Ordering::Acquire) != 0 {
                    drop(DONE.1.wait_timeout(done, std::time::Duration::from_micros(500)).unwrap_or_else(|e| e.into_inner()));
                }
            }
        }
    }
    add(C_TABLE_WAIT_NS, since.elapsed().as_nanos() as u64);
}
/// The locks of this module, for the count of the times one was not free ([`locked`]).
pub(crate) const L_NOTES: usize = 0;
const L_LISTS: usize = 1;
const L_READY: usize = 2;
const L_DONE: usize = 3;
const L_PIECES: usize = 4;
/// `LARP_XLATE_EARLY`: a list's stretches handed over ([`Slot`]'s `stream`).
const L_STREAM: usize = 5;
const LOCK_NAMES: [&str; 6] = [
    "a list's notes",
    "the table of lists",
    "the translating threads' line",
    "the done signal",
    "a list's pieces",
    "a list's stretches handed over",
];
/// Per lock: times a thread of the title's found it held and the nanoseconds it stood for it,
/// then the same for the translating threads.
static LOCK_HELD: [[AtomicU64; 4]; 6] = [const { [const { AtomicU64::new(0) }; 4] }; 6];

thread_local! {
    /// This is a translating thread.
    static XLATE: Cell<bool> = const { Cell::new(false) };
    /// `LARP_PLACE=demand`: this translating thread's number + 1 (0: not one).
    static XLATE_NO: Cell<u32> = const { Cell::new(0) };
}

/// `LARP_PLACE=demand`: the translating threads' handles, by number, to raise the one a wait needs.
static XLATE_HANDLES: Mutex<Vec<isize>> = Mutex::new(Vec::new());

/// `LARP_PLACE=demand`: an execute waits for `slot`'s list, which a translating thread runs: that thread alone
/// runs as chain work until the wait ends (`up` false); its handle, to put it back.
fn demand_raise(slot: &Slot) -> Option<isize> {
    if !crate::front::demand_on() || crate::front::xlate_fast() {
        return None;
    }
    let n = slot.runner.load(Ordering::Acquire);
    let h = *XLATE_HANDLES.lock().unwrap_or_else(|e| e.into_inner()).get(n.checked_sub(1)? as usize)?;
    if h == 0 {
        return None;
    }
    crate::front::waited_thread(h, true, true);
    crate::front::DEMAND_RAISED[0].fetch_add(1, Ordering::Relaxed);
    Some(h)
}

/// `lock`, taken; counted and timed when it was not free at once (a kernel trace had
/// the recording threads waking one another 34 times a frame: this says whether
/// a lock of this module is where). The free case costs what a plain lock does.
#[inline]
pub(crate) fn locked<T>(lock: &Mutex<T>, which: usize) -> std::sync::MutexGuard<'_, T> {
    match lock.try_lock() {
        Ok(guard) => guard,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => stood(lock, which),
    }
}

#[cold]
fn stood<T>(lock: &Mutex<T>, which: usize) -> std::sync::MutexGuard<'_, T> {
    let since = std::time::Instant::now();
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let k = if XLATE.get() { 2 } else { 0 };
    LOCK_HELD[which][k].fetch_add(1, Ordering::Relaxed);
    LOCK_HELD[which][k + 1].fetch_add(since.elapsed().as_nanos() as u64, Ordering::Relaxed);
    guard
}

/// Why lists were caught up (the call that is not written down), counted.
static WHY: Mutex<Vec<(&'static str, u64)>> = Mutex::new(Vec::new());

/// Through the thread's own tally, added to the shared counters every 64 calls or when the frame has changed since
/// the thread's last (so a report lags by a frame at most): the counters are statistics, and a record written by
/// the title (`slot_written`, thousands a frame on every thread of its) paid a shared line each.
fn add(i: usize, n: u64) {
    thread_local! {
        static PENDING: std::cell::RefCell<([u64; 27], u32, usize)> = const { std::cell::RefCell::new(([0; 27], 0, 0)) };
    }
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        p.0[i] += n;
        p.1 += 1;
        let frame = crate::frame::current() as usize;
        if p.1 >= 64 || p.2 != frame {
            for (c, v) in COUNTS.iter().zip(p.0.iter_mut()) {
                if *v != 0 {
                    c.fetch_add(std::mem::take(v), Ordering::Relaxed);
                }
            }
            p.1 = 0;
            p.2 = frame;
        }
    });
}

/// Starts the translating threads: `LARP_DEFER_WORKERS` of them (6), each
/// placed by `LARP_DEFER_CORES`: `free` (nowhere in particular, the
/// default), `fast` (where the title's threads run: the layer's frame
/// threads' placement), or `mask:<hex>` (those logical processors).
fn start() {
    // The count is the switch's, else what the host's processors give (`crate::host::defer_workers`: half of them,
    // 2 to 8, see `larp-hle`'s `placement.rs` `defer_plan`), else the 6 it was. One line says which.
    let asked = std::env::var("LARP_DEFER_WORKERS").ok().and_then(|v| v.trim().parse::<usize>().ok());
    let planned = crate::host::defer_workers();
    let n = asked.or(planned.as_ref().map(|p| p.0)).unwrap_or(6).clamp(1, 16);
    tracing::info!(
        "deferred lists: {n} translating threads: {}; from the host: {}",
        if asked.is_some() { "as LARP_DEFER_WORKERS says" } else if planned.is_some() { "from the host's processors" } else { "the default" },
        planned.map_or_else(|| "nothing told (the default would be 6)".to_owned(), |p| format!("{} ({})", p.0, p.1)),
    );
    let sticky = std::env::var("LARP_DEFER_STICKY").is_ok_and(|v| v.trim() == "1");
    let pool = POOL.get_or_init(|| Pool {
        ready: Mutex::new(VecDeque::new()),
        work: Condvar::new(),
        own: (0..if sticky { n } else { 0 }).map(|_| (Mutex::new(VecDeque::new()), Condvar::new())).collect(),
    });
    if sticky {
        tracing::info!(
            "deferred lists: each title thread's lists go to one translating thread, always the same (LARP_DEFER_STICKY=1, a test switch)"
        );
    }
    let cores = std::env::var("LARP_DEFER_CORES").unwrap_or_else(|_| "free".into());
    let cores = cores.trim().to_owned();
    tracing::info!("deferred lists: on (LARP_DEFER=1), {n} translating threads, placed {cores} (LARP_DEFER_WORKERS, LARP_DEFER_CORES)");
    for i in 0..n {
        let cores = cores.clone();
        let made = std::thread::Builder::new().name(format!("larp-xlate-{i}")).spawn(move || {
            place(&cores);
            crate::front::translator();
            XLATE.set(true);
            XLATE_NO.set(i as u32 + 1);
            {
                #[link(name = "kernel32")]
                unsafe extern "system" {
                    fn OpenThread(access: u32, inherit: i32, id: u32) -> isize;
                    fn GetCurrentThreadId() -> u32;
                }
                // THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION. SAFETY: plain calls.
                let h = unsafe { OpenThread(0x0060, 0, GetCurrentThreadId()) };
                let mut hs = XLATE_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
                if hs.len() <= i {
                    hs.resize(i + 1, 0);
                }
                hs[i] = h;
            }
            // `LARP_OVERLAY_OURS=1`: a translating thread is of the render side (`overlay::ours::sides`).
            crate::overlay::ours::told();
            loop {
                let (line, work) = pool.own.get(i).map_or((&pool.ready, &pool.work), |(line, work)| (line, work));
                let job = {
                    let mut ready = locked(line, L_READY);
                    loop {
                        if let Some(next) = next_job(&mut ready) {
                            break next;
                        }
                        ready = work.wait(ready).unwrap_or_else(|e| e.into_inner());
                    }
                };
                crate::front::here(crate::front::TRANSLATING);
                crate::front::xlate_level_now();
                job.run(true);
            }
        });
        if let Err(e) = made {
            tracing::warn!(error = %e, "deferred lists: a translating thread could not be started");
        }
    }
}

// (Handles as `isize`; `crate::bufahead` declares this one with a pointer.)
#[allow(clashing_extern_declarations)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> isize;
    fn SetThreadAffinityMask(thread: isize, mask: usize) -> usize;
}

fn place(cores: &str) {
    if cores == "fast" {
        crate::host::frame_thread();
    } else if let Some(mask) = cores.strip_prefix("mask:").and_then(|m| usize::from_str_radix(m.trim_start_matches("0x"), 16).ok()) {
        // SAFETY: this thread's pseudo handle and a mask of processors.
        if unsafe { SetThreadAffinityMask(GetCurrentThread(), mask) } == 0 {
            tracing::warn!("deferred lists: a translating thread could not be bound to mask {mask:#x}");
        }
    }
}

/// The list's notes are complete (its close): to the translating threads.
pub(crate) fn queue(list: usize, slot: &Arc<Slot>) {
    if exec_age_us() > 0 {
        slot.t_close.store(now_us(), Ordering::Relaxed);
    }
    slot.phase.store(QUEUED, Ordering::Release);
    add(C_QUEUED, 1);
    // `LARP_DEFER_EAGER=1` (to tell faults of the notes from faults of their lateness): the
    // list's own thread runs the notes at the close.
    static EAGER: OnceLock<bool> = OnceLock::new();
    if *EAGER.get_or_init(|| std::env::var("LARP_DEFER_EAGER").is_ok_and(|v| v.trim() == "1")) {
        if slot.phase.compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            add(C_BY_WAITER, 1);
            run(list, slot);
        }
        return;
    }
    // `list/thin.rs`: a recording's last chunk goes behind its others on the thread that runs them,
    // `LARP_XLATE_EARLY`: stretches of the list are still to run or running: the thread that runs them takes these
    // last notes on when it has run them all (`Job::Stream`), so no translating thread stands waiting for them. (The
    // phase is `QUEUED` before the lock is taken: that thread, which clears `scheduled` under the lock and looks at
    // the phase after, sees it.)
    if early_live() {
        let stream = locked(&slot.stream, L_STREAM);
        if stream.scheduled {
            drop(stream);
            add_early(E_CLOSE_STREAMING, 1);
            return;
        }
    }
    if let Some(pool) = POOL.get() {
        give(pool, Job::List(list, slot.clone()));
    }
}

/// What the title has set, gathered from a stretch of notes that begins at a reset or at such
/// a gathering: the last value of each thing. `crate::draw::State`'s setters keep exactly the
/// last value of each (a pipeline set clears the quad mask and nothing else; a table bound
/// again with no fill note keeps what described it while its address is the same), so a
/// state given these in any order is the state the stretch left.
#[derive(Default)]
struct Set {
    pipeline: usize,
    heaps: Option<(u32, u32)>,
    roots: [Vec<Arg>; 2],
    index: Option<Option<IndexView>>,
    vertex: Vec<VertexView>,
    topology: Option<u32>,
    targets: Option<u32>,
    viewports: Option<(u32, u32)>,
    scissors: Option<(u32, u32)>,
    blend: Option<Option<[f32; 4]>>,
    stencil: Option<u32>,
    depth_bounds: Option<(f32, f32)>,
    quad: Option<u64>,
    uploads: Vec<(u64, u64)>,
}

/// A root argument as the title set it last.
#[derive(Default, Clone)]
enum Arg {
    #[default]
    None,
    Table(u64, Option<u64>),
    View(u64, u64),
    Constants(Vec<u32>),
}

/// The most vertex buffer slots gathered (a state has fewer).
const VERTEX_SLOTS: usize = 64;

impl Set {
    fn arg(&mut self, compute: bool, slot: u32) -> Option<&mut Arg> {
        let roots = &mut self.roots[usize::from(compute)];
        let slot = slot as usize;
        if slot >= 256 {
            return None;
        }
        if roots.len() <= slot {
            roots.resize(slot + 1, Arg::None);
        }
        Some(&mut roots[slot])
    }

    fn gather(old: &Notes) -> Set {
        let mut set = Set::default();
        for note in &old.notes {
            match *note {
                Note::Reset(p) => set.pipeline = p,
                Note::Pipeline(p) => {
                    set.pipeline = p;
                    set.quad = None;
                }
                Note::Topology(t) => set.topology = Some(t),
                Note::Viewports { at, count } => set.viewports = Some((at, count)),
                Note::Scissors { at, count } => set.scissors = Some((at, count)),
                Note::BlendFactor(f) => set.blend = Some(f),
                Note::StencilRef(r) => set.stencil = Some(r),
                Note::DepthBounds(a, b) => set.depth_bounds = Some((a, b)),
                Note::QuadMask(m) => set.quad = Some(m),
                Note::Heaps { at, count } => set.heaps = Some((at, count)),
                // `crate::port`: a table's words are not carried over a cut: its list is walked.
                Note::Port { .. } => {}
                Note::Table { compute, slot, handle, noted } => {
                    if let Some(arg) = set.arg(compute, slot) {
                        let noted = match (noted, &*arg) {
                            (Some(layout), _) => Some(layout),
                            (None, Arg::Table(had, layout)) if *had == handle => *layout,
                            _ => None,
                        };
                        *arg = Arg::Table(handle, noted);
                    }
                }
                Note::View { compute, slot, address, size } => {
                    if let Some(arg) = set.arg(compute, slot) {
                        *arg = Arg::View(address, size);
                    }
                }
                Note::Constants { compute, slot, offset, at, count } => {
                    if let Some(arg) = set.arg(compute, slot) {
                        if !matches!(arg, Arg::Constants(_)) {
                            *arg = Arg::Constants(Vec::new());
                        }
                        if let Arg::Constants(c) = arg {
                            let end = offset as usize + count as usize;
                            if c.len() < end {
                                c.resize(end, 0);
                            }
                            c[offset as usize..end].copy_from_slice(&old.words[at as usize..(at + count) as usize]);
                        }
                    }
                }
                Note::IndexBuffer(v) => set.index = Some(v),
                Note::VertexBuffers { start, count, at, clear } => {
                    let end = (start as usize + count as usize).min(VERTEX_SLOTS);
                    if set.vertex.len() < end {
                        set.vertex.resize(end, VertexView::default());
                    }
                    for i in start as usize..end {
                        set.vertex[i] =
                            if clear { VertexView::default() } else { old.vertex[at as usize + (i - start as usize)] };
                    }
                }
                Note::Targets(at) => set.targets = Some(at),
                Note::UploadBlock { at, size } => set.uploads.push((at, size)),
                Note::Close
                | Note::Draw(_)
                | Note::DrawIndexed(_)
                | Note::Dispatch { .. }
                | Note::DispatchMesh(_)
                | Note::ExecuteIndirect { .. }
                | Note::BarrierGroups { .. }
                | Note::Clear(_)
                | Note::CopyBufferRegion { .. }
                | Note::CopyResource { .. }
                | Note::Write { .. } => {}
            }
        }
        set
    }

    /// Writes the set down as the beginning of `new` (empty), from `old`'s vectors.
    fn write(self, old: &Notes, new: &mut Notes) {
        let pipeline = new.pin(self.pipeline as crate::object::This);
        new.notes.push(Note::Reset(pipeline));
        for (at, size) in self.uploads {
            new.notes.push(Note::UploadBlock { at, size });
        }
        if let Some((at, count)) = self.heaps {
            let to = new.wide.len() as u32;
            new.wide.extend_from_slice(&old.wide[at as usize..(at + count) as usize]);
            new.notes.push(Note::Heaps { at: to, count });
        }
        for (compute, roots) in self.roots.into_iter().enumerate() {
            let compute = compute == 1;
            for (slot, arg) in roots.into_iter().enumerate() {
                let slot = slot as u32;
                match arg {
                    Arg::None => {}
                    Arg::Table(handle, noted) => {
                        new.table_bound(compute, slot, handle, noted);
                        new.notes.push(Note::Table { compute, slot, handle, noted });
                    }
                    Arg::View(address, size) => new.notes.push(Note::View { compute, slot, address, size }),
                    Arg::Constants(words) => {
                        let at = new.words.len() as u32;
                        new.words.extend_from_slice(&words);
                        new.notes.push(Note::Constants { compute, slot, offset: 0, at, count: words.len() as u32 });
                    }
                }
            }
        }
        if let Some(v) = self.index {
            new.notes.push(Note::IndexBuffer(v));
        }
        if !self.vertex.is_empty() {
            let at = new.vertex.len() as u32;
            new.vertex.extend_from_slice(&self.vertex);
            new.notes.push(Note::VertexBuffers { start: 0, count: self.vertex.len() as u32, at, clear: false });
        }
        if let Some(t) = self.topology {
            new.notes.push(Note::Topology(t));
        }
        if let Some(at) = self.targets {
            new.targets.push(old.targets[at as usize].clone());
            new.notes.push(Note::Targets(new.targets.len() as u32 - 1));
        }
        if let Some((at, count)) = self.viewports {
            let to = new.viewports.len() as u32;
            new.viewports.extend_from_slice(&old.viewports[at as usize..(at + count) as usize]);
            new.notes.push(Note::Viewports { at: to, count });
        }
        if let Some((at, count)) = self.scissors {
            let to = new.rects.len() as u32;
            new.rects.extend_from_slice(&old.rects[at as usize..(at + count) as usize]);
            new.notes.push(Note::Scissors { at: to, count });
        }
        if let Some(f) = self.blend {
            new.notes.push(Note::BlendFactor(f));
        }
        if let Some(r) = self.stencil {
            new.notes.push(Note::StencilRef(r));
        }
        if let Some((a, b)) = self.depth_bounds {
            new.notes.push(Note::DepthBounds(a, b));
        }
        if let Some(m) = self.quad {
            new.notes.push(Note::QuadMask(m));
        }
    }
}

/// The title's thread, with the list's notes locked, after a draw: the notes so far go to the
/// translating threads as a piece ([`Piece`]), and the list's notes begin again with what the
/// title has set ([`Set`]).
pub(crate) fn cut(list: usize, slot: &Slot, notes: &mut Notes) {
    let Some(pool) = POOL.get() else {
        return;
    };
    let since = std::time::Instant::now();
    let mut new = Notes::default();
    Set::gather(notes).write(notes, &mut new);
    let old = std::mem::replace(notes, new);
    let piece = Arc::new(Piece { phase: AtomicU8::new(QUEUED), notes: Mutex::new(old), made: Mutex::new(None) });
    locked(&slot.pieces, L_PIECES).push(piece.clone());
    slot.pieces_out.fetch_add(1, Ordering::Release);
    add(C_PIECES, 1);
    add(C_CUT_NS, since.elapsed().as_nanos() as u64);
    give(pool, Job::Piece(list, piece));
}

/// Runs the notes of a piece of `list`, whose phase the caller set to [`RUNNING`], into a host
/// list and a state of its own, and closes the host list.
fn run_piece(list: usize, piece: &Piece) {
    let mut notes = std::mem::take(&mut *piece.notes.lock().unwrap_or_else(|e| e.into_inner()));
    let since = std::time::Instant::now();
    if let Some(host) = crate::list::spare_list() {
        let state = crate::list::RecorderCell::new(crate::list::spare_state());
        let before = (REPLAYING.replace(list), PIECE.replace((&raw const host, &raw const state)));
        crate::list::replay(list as crate::object::This, &notes);
        host.close();
        REPLAYING.set(before.0);
        PIECE.set(before.1);
        *piece.made.lock().unwrap_or_else(|e| e.into_inner()) = Some((host, state.into_inner()));
    } else {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("deferred lists: no host list for a piece of a list; its calls are lost (said once)"));
    }
    let ns = since.elapsed().as_nanos() as u64;
    add(C_NOTES, notes.notes.len() as u64);
    add(C_PIECE_NS, ns);
    COUNTS[C_MOST_RUN_NS].fetch_max(ns, Ordering::Relaxed);
    for pin in notes.pins.drain(..) {
        crate::pipeline::unpin(pin as crate::object::This);
    }
    notes.ran();
    drop(notes);
    piece.phase.store(DIRECT, Ordering::Release);
    drop(locked(&DONE.0, L_DONE));
    DONE.1.notify_all();
}

/// The list's thread: the host lists and states of the pieces cut off the list, in order, each
/// translated (by this thread if no thread had begun it, else waited for).
pub(crate) fn take_pieces(list: usize, slot: &Slot) -> Vec<(crate::host::HostList, crate::draw::State)> {
    let pieces = std::mem::take(&mut *locked(&slot.pieces, L_PIECES));
    let since = std::time::Instant::now();
    // Those no thread has begun, from the last back (the translating threads take the first).
    for piece in pieces.iter().rev() {
        if piece.phase.compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            run_piece(list, piece);
        }
    }
    let mut made = Vec::with_capacity(pieces.len());
    for piece in &pieces {
        let mut done = locked(&DONE.0, L_DONE);
        while piece.phase.load(Ordering::Acquire) != DIRECT {
            done = DONE.1.wait_timeout(done, std::time::Duration::from_millis(2)).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(done);
        made.extend(piece.made.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
    // Not before: while this thread runs a piece itself (above), the list's calls find the
    // piece's host list only while the count says pieces are out (`crate::list::host_list`).
    // Without that order: with the count at 0 and the list caught up, a piece's notes
    // went into the list's own open host list (which then "did not reset"), and the piece's
    // host list was closed unopened ("did not close").
    slot.pieces_out.store(0, Ordering::Release);
    add(C_PIECE_WAIT_NS, since.elapsed().as_nanos() as u64);
    made
}

// ------------------------------------------------------------------------------------------------
// `crates/larp-gpu/src/list/thin.rs`: `CHUNK`, `Front::hand_over`, `Recording::run`, `LARP_XLATE_EARLY`,
// off by default: translation begun while the title still records a list.
//
// Without it a list's notes go to the translating threads at its close ([`queue`]), and the title's execute,
// often soon after the close of a long list, stands while the whole list is translated. With it, once a list has
// [`early`]'s count of notes written down (looked at after each draw, [`early_drew`]), the notes so far are handed
// over as a stretch ([`hand_over`]) and the title writes down on into fresh notes. Unlike a piece ([`cut`],
// `LARP_DEFER_PIECE`), a stretch is translated into the list's own host list and draw state, in order, one stretch
// at a time ([`stream_run`]): nothing of the state is gathered again, no host list is added, and a table's words
// taken at its fill (`Note::Port`) still serve the draws of later stretches. Whoever needs the list translated
// runs or waits for the stretches first ([`run`]'s [`drain`]); at the close, the thread running the stretches takes
// the last notes on ([`queue`], `Job::Stream`).
//
// What is read earlier than without it: what a draw's translation reads at the time (view records of tables bound
// with no fill note, which a write after the draw and before the close would have changed). Persistent tables are
// kept as before ([`before_table_write`] hands the stretch over and waits for it). The tail forecast
// (`LARP_PAR_WAITS=1 LARP_PAR_TAIL=1`) counts such reads for lists of 1,500 notes or more.
//
// `LARP_XLATE_EARLY`: unset, `0` or `off` (the default): off, one load at each draw written down. `1`: on, a
// stretch every [`EARLY_CHUNK`] notes; a number (64 to 65,536): on, a stretch every that many notes. `count`:
// nothing changes; counted is what would be handed over. With it on, `LARP_DEFER_PIECE` cuts no piece.

const EARLY_OFF: u8 = 0;
const EARLY_COUNT: u8 = 1;
const EARLY_LIVE: u8 = 2;
/// Notes after which a stretch is handed over, by default (one note is one call).
const EARLY_CHUNK: usize = 384;

/// The switch, read once: the mode and the notes of a stretch.
fn early() -> (u8, usize) {
    static EARLY: OnceLock<(u8, usize)> = OnceLock::new();
    *EARLY.get_or_init(|| {
        let asked = std::env::var("LARP_XLATE_EARLY").unwrap_or_default().trim().to_ascii_lowercase();
        let e = match asked.as_str() {
            "" | "0" | "off" => (EARLY_OFF, 0),
            "count" => (EARLY_COUNT, EARLY_CHUNK),
            "1" | "on" => (EARLY_LIVE, EARLY_CHUNK),
            n => match n.parse::<usize>() {
                Ok(n) if n > 0 => (EARLY_LIVE, n.clamp(64, 1 << 16)),
                _ => {
                    tracing::warn!("LARP_XLATE_EARLY={asked}: not understood (0, 1, count or a count of notes); off");
                    (EARLY_OFF, 0)
                }
            },
        };
        if e.0 != EARLY_OFF {
            tracing::info!(
                mode = if e.0 == EARLY_COUNT { "count" } else { "on" },
                notes = e.1,
                "bandaid translation begun while recording (LARP_XLATE_EARLY): {}",
                if e.0 == EARLY_COUNT {
                    "the stretches that would be handed over are counted, nothing changes"
                } else {
                    "a list's notes go to the translating threads in stretches while the title still records it"
                }
            );
            if e.0 == EARLY_LIVE && piece() != 0 {
                tracing::info!("LARP_DEFER_PIECE={}: no pieces are cut with LARP_XLATE_EARLY on", piece());
            }
        }
        e
    })
}

/// Whether stretches are handed over (`LARP_XLATE_EARLY` on, not `count`).
#[inline]
fn early_live() -> bool {
    early().0 == EARLY_LIVE
}

// Counts of [`early`], since the last report.
const E_CHUNKS: usize = 0;
const E_NOTES: usize = 1;
const E_TABLE: usize = 2;
const E_RUN_NS: usize = 3;
const E_BY_RUNNER: usize = 4;
const E_BY_WAITER: usize = 5;
const E_DRAINS: usize = 6;
const E_DRAIN_NS: usize = 7;
const E_FINAL_BY_RUNNER: usize = 8;
const E_CLOSE_STREAMING: usize = 9;
const E_WOULD: usize = 10;
const E_WOULD_NOTES: usize = 11;
static EARLY_N: [AtomicU64; 12] = [const { AtomicU64::new(0) }; 12];

#[inline]
fn add_early(i: usize, n: u64) {
    EARLY_N[i].fetch_add(n, Ordering::Relaxed);
}

/// `crate::list`'s `drew`, on the list's thread with its notes locked, after a draw, dispatch or indirect execution
/// written down: with `LARP_XLATE_EARLY` on, the notes so far are handed over once they are a stretch long, and
/// `true` (no piece is cut then); `count`: counted only; off: `false` after one load.
#[inline]
pub(crate) fn early_drew(list: usize, slot: &Arc<Slot>, notes: &mut Notes) -> bool {
    let (mode, chunk) = early();
    match mode {
        EARLY_OFF => false,
        EARLY_COUNT => {
            let len = notes.notes.len();
            if len.saturating_sub(notes.early_mark) >= chunk {
                add_early(E_WOULD, 1);
                add_early(E_WOULD_NOTES, (len - notes.early_mark) as u64);
                notes.early_mark = len;
            }
            false
        }
        _ => {
            if notes.notes.len() >= chunk {
                hand_over(list, slot, notes, false);
            }
            true
        }
    }
}

/// With the list's notes locked and its phase [`NOTING`] (the list's thread at a draw, or a thread about to write a
/// persistent table, `table`): the notes so far go to the list's stretches, and the title writes down on into fresh
/// notes that carry what the title-side writing needs (the view heap for the table words, the persistent tables
/// bound, for [`Notes::worked`]) and hold the pipeline the title has set until they have run.
fn hand_over(list: usize, slot: &Arc<Slot>, notes: &mut Notes, table: bool) {
    let Some(pool) = POOL.get() else {
        return;
    };
    if notes.notes.is_empty() {
        return;
    }
    let count = notes.notes.len() as u64;
    let schedule = {
        let mut stream = locked(&slot.stream, L_STREAM);
        let mut fresh = stream.spare.take().unwrap_or_default();
        fresh.heap0 = notes.heap0;
        fresh.bound.clone_from(&notes.bound);
        // The next draw counts the tables bound now for these notes (`TABLE_PENDING`), as after a reset.
        fresh.bound_new = !fresh.bound.is_empty();
        if let Some(p) = notes.notes.iter().rev().find_map(|n| match *n {
            Note::Reset(p) | Note::Pipeline(p) => Some(p),
            _ => None,
        }) {
            stream.pipeline = p;
        }
        // The state keeps using the pipeline set in this stretch: the fresh notes hold it, as each stretch does its
        // own, so the title's release of it waits for their run.
        fresh.pin(stream.pipeline as crate::object::This);
        let chunk = std::mem::replace(notes, fresh);
        stream.chunks.push_back(chunk);
        slot.streaming.fetch_add(1, Ordering::AcqRel);
        !std::mem::replace(&mut stream.scheduled, true)
    };
    add_early(E_CHUNKS, 1);
    add_early(E_NOTES, count);
    if table {
        add_early(E_TABLE, 1);
    }
    if schedule {
        give(pool, Job::Stream(list, slot.clone()));
    }
}

/// Runs `list`'s stretches handed over, in order, unless a thread runs them now (`false` then: that thread runs
/// those still to come). `waiter`: on a thread that needs the list (counted).
fn stream_run(list: usize, slot: &Slot, waiter: bool) -> bool {
    {
        let mut stream = locked(&slot.stream, L_STREAM);
        if stream.busy {
            return false;
        }
        if stream.chunks.is_empty() {
            stream.scheduled = false;
            return true;
        }
        stream.busy = true;
    }
    loop {
        let chunk = {
            let mut stream = locked(&slot.stream, L_STREAM);
            match stream.chunks.pop_front() {
                Some(chunk) => chunk,
                None => {
                    // (In the same hold as the look: a stretch handed over after it gives a job of its own.)
                    stream.busy = false;
                    stream.scheduled = false;
                    break;
                }
            }
        };
        run_chunk(list, slot, chunk, waiter);
    }
    true
}

/// Runs one stretch of `list` into its own host list and state (the caller holds the stream's `busy`).
fn run_chunk(list: usize, slot: &Slot, mut chunk: Notes, waiter: bool) {
    let runner = slot.runner.swap(XLATE_NO.get(), Ordering::AcqRel);
    let before = REPLAYING.replace(list);
    let since = std::time::Instant::now();
    crate::list::replay(list as crate::object::This, &chunk);
    REPLAYING.set(before);
    let ns = since.elapsed().as_nanos() as u64;
    let notes = chunk.notes.len() as u64;
    add(C_NOTES, notes);
    add(C_RUN_NS, ns);
    add_early(E_RUN_NS, ns);
    add_early(if waiter { E_BY_WAITER } else { E_BY_RUNNER }, 1);
    for pin in chunk.pins.drain(..) {
        crate::pipeline::unpin(pin as crate::object::This);
    }
    // The tables it counted (`Notes::ran`) are let go; its place in the order of lists ends unless the state took it.
    chunk.clear();
    {
        let mut stream = locked(&slot.stream, L_STREAM);
        if stream.spare.is_none() {
            stream.spare = Some(chunk);
        }
    }
    slot.runner.store(runner, Ordering::Release);
    slot.streaming.fetch_sub(1, Ordering::AcqRel);
    drop(locked(&DONE.0, L_DONE));
    DONE.1.notify_all();
}

/// [`run`], with the list's notes locked: returns once every stretch handed over has run, running those no thread
/// has begun here and waiting for the one under way.
fn drain(list: usize, slot: &Slot) {
    if slot.streaming.load(Ordering::Acquire) == 0 {
        return;
    }
    let since = std::time::Instant::now();
    loop {
        stream_run(list, slot, true);
        if slot.streaming.load(Ordering::Acquire) == 0 {
            break;
        }
        let done = locked(&DONE.0, L_DONE);
        if slot.streaming.load(Ordering::Acquire) != 0 {
            drop(DONE.1.wait_timeout(done, std::time::Duration::from_micros(500)).unwrap_or_else(|e| e.into_inner()));
        }
    }
    add_early(E_DRAINS, 1);
    add_early(E_DRAIN_NS, since.elapsed().as_nanos() as u64);
}

/// [`early`]'s line, with the report.
fn early_report(frames: f64) {
    let (mode, chunk) = early();
    if mode == EARLY_OFF {
        return;
    }
    let v: Vec<f64> = EARLY_N.iter().map(|a| a.swap(0, Ordering::Relaxed) as f64).collect();
    if mode == EARLY_COUNT {
        tracing::info!(
            "bandaid translation begun while recording (LARP_XLATE_EARLY=count, {chunk} notes a stretch), a frame: {:.1} \
             stretches would be handed over before their list's close, {:.0} notes in them",
            v[E_WOULD] / frames,
            v[E_WOULD_NOTES] / frames,
        );
        return;
    }
    tracing::info!(
        "bandaid translation begun while recording (LARP_XLATE_EARLY, {chunk} notes a stretch), a frame: {:.1} stretches \
         handed over ({:.1} at a persistent table's write), {:.0} notes in them, translated {:.2} ms summed ({:.1} by the \
         stretches' own thread, {:.1} by a thread that needed the list); lists closed with stretches still to run {:.1} \
         ({:.1} of them taken on by that thread at their end); waits for stretches before a list's last notes {:.1}, \
         {:.2} ms (running or waiting)",
        v[E_CHUNKS] / frames,
        v[E_TABLE] / frames,
        v[E_NOTES] / frames,
        v[E_RUN_NS] / 1e6 / frames,
        v[E_BY_RUNNER] / frames,
        v[E_BY_WAITER] / frames,
        v[E_CLOSE_STREAMING] / frames,
        v[E_FINAL_BY_RUNNER] / frames,
        v[E_DRAINS] / frames,
        v[E_DRAIN_NS] / 1e6 / frames,
    );
}

/// Runs the notes of `list`, whose phase the caller set to [`RUNNING`]. `LARP_LIST_SKIP_EMPTY`, `host.rs`
/// `has_gpu_work`: a title list whose whole recording, from its reset to its close, is state alone (no draw,
/// dispatch, indirect execution, barrier, clear, copy, upload or value write, and no targets set) is given no
/// host list: its host list is given back at the reset's note ([`crate::host::HostList::release`]) and the
/// submission passes it over as it does a list submitted again with no reset. `1` on; `count` only counts
/// such recordings and whether the host list they were replayed into held work
/// ([`crate::host::HostList::untouched`]); off by default.
pub(crate) fn skip_empty() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let mode = match std::env::var("LARP_LIST_SKIP_EMPTY").as_deref().map(str::trim) {
            Ok("1") => 1,
            Ok("count") => 2,
            _ => 0,
        };
        if mode != 0 {
            tracing::info!(mode, "deferred lists: a recording of state alone gets no host list (LARP_LIST_SKIP_EMPTY; 1 on, 2 counted only)");
        }
        mode
    })
}

/// [`skip_empty`]: whether `notes` are whole recordings (the first note a reset, the last a close) of state
/// alone: the pipeline of the last reset, and whether targets were set.
fn state_alone(notes: &Notes) -> Option<(usize, bool)> {
    use Note as N;
    let (Some(&N::Reset(_)), Some(&N::Close)) = (notes.notes.first(), notes.notes.last()) else { return None };
    let mut pipeline = 0;
    let mut targets = false;
    for note in &notes.notes {
        match *note {
            N::Reset(p) => pipeline = p,
            N::Targets(_) => targets = true,
            N::Close
            | N::Pipeline(_)
            | N::Topology(_)
            | N::Viewports { .. }
            | N::Scissors { .. }
            | N::BlendFactor(_)
            | N::StencilRef(_)
            | N::DepthBounds(..)
            | N::QuadMask(_)
            | N::Heaps { .. }
            | N::Table { .. }
            | N::Port { .. }
            | N::Constants { .. }
            | N::View { .. }
            | N::IndexBuffer(_)
            | N::VertexBuffers { .. } => {}
            // Anything else is work, or may be.
            _ => return None,
        }
    }
    Some((pipeline, targets))
}

/// [`skip_empty`]'s counts: recordings run; of state alone with no targets, and those whose host list held no
/// work after the replay; of state alone with targets, and those likewise; recordings given no host list.
static SKIP_N: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

fn skip_report() {
    static SAID: AtomicU64 = AtomicU64::new(0);
    let frame = crate::frame::current();
    let said = SAID.load(Ordering::Relaxed);
    if frame >= said + 1024 && SAID.compare_exchange(said, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        let v: [u64; 6] = std::array::from_fn(|i| SKIP_N[i].swap(0, Ordering::Relaxed));
        let f = (frame - said) as f64;
        if said != 0 {
            tracing::info!(
                "lists of state alone (LARP_LIST_SKIP_EMPTY), a frame over {} frames: {:.1} recordings run; state alone with no targets {:.1} (their host list without work after the replay {:.1}), with targets {:.1} (without work {:.1}); given no host list {:.1}",
                frame - said, v[0] as f64 / f, v[1] as f64 / f, v[2] as f64 / f, v[3] as f64 / f, v[4] as f64 / f, v[5] as f64 / f
            );
        }
    }
}

fn run(list: usize, slot: &Slot) {
    slot.runner.store(XLATE_NO.get(), Ordering::Release);
    let mut notes = {
        let mut kept = locked(&slot.notes, L_NOTES);
        // `list/thin.rs`, `LARP_XLATE_EARLY`: the stretches handed over before these notes run first, in order,
        // into the same host list and state. Under the notes' lock, so that no stretch is handed over meanwhile (a
        // write into a persistent table hands over under this lock, `before_table_write`; the list's own thread no
        // longer writes down, the phase being `RUNNING`).
        if early_live() {
            drain(list, slot);
        }
        std::mem::take(&mut *kept)
    };
    let skip = skip_empty();
    let alone = if skip != 0 { state_alone(&notes) } else { None };
    let before = REPLAYING.replace(list);
    let since = std::time::Instant::now();
    {
        if skip == 1
            && let Some((pipeline, false)) = alone
            && crate::list::replay_nothing(list as crate::object::This, pipeline as crate::object::This)
        {
            SKIP_N[5].fetch_add(1, Ordering::Relaxed);
        } else {
            crate::list::replay(list as crate::object::This, &notes);
            if skip == 2
                && let Some((_, targets)) = alone
            {
                let at = if targets { 3 } else { 1 };
                SKIP_N[at].fetch_add(1, Ordering::Relaxed);
                if crate::list::host_list(list as crate::object::This).is_some_and(|h| h.untouched()) {
                    SKIP_N[at + 1].fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        if skip != 0 {
            SKIP_N[0].fetch_add(1, Ordering::Relaxed);
            skip_report();
        }
    }
    let ns = since.elapsed().as_nanos() as u64;
    REPLAYING.set(before);
    add(C_NOTES, notes.notes.len() as u64);
    add(C_RUN_NS, ns);
    COUNTS[C_MOST_RUN_NS].fetch_max(ns, Ordering::Relaxed);
    for pin in notes.pins.drain(..) {
        crate::pipeline::unpin(pin as crate::object::This);
    }
    notes.clear();
    notes.bound.clear();
    {
        // (Its vectors' memory goes back to the list for its next notes.)
        let mut kept = locked(&slot.notes, L_NOTES);
        if kept.notes.is_empty() && kept.pins.is_empty() {
            *kept = notes;
        }
    }
    slot.runner.store(0, Ordering::Release);
    slot.phase.store(DIRECT, Ordering::Release);
    drop(locked(&DONE.0, L_DONE));
    DONE.1.notify_all();
}

/// Returns when `list` is translated as far as it was written down: runs
/// its notes on this thread if no thread has begun them, or waits for the
/// thread that has. `why`: the caller, for the counts; `execute`: the
/// title's submission waits.
pub(crate) fn settle(list: usize, slot: &Slot, why: &'static str, execute: bool) {
    // A thread that runs notes of the list (a piece's, while the title writes down more) has
    // nothing to wait for.
    if REPLAYING.get() == list {
        return;
    }
    loop {
        match slot.phase.load(Ordering::Acquire) {
            DIRECT => return,
            RUNNING => {
                if REPLAYING.get() == list {
                    return;
                }
                let since = std::time::Instant::now();
                // `LARP_XLATE_PRIO`: the translating threads at normal priority while an execute waits.
                if execute {
                    crate::front::boost(true);
                }
                let raised = if execute { demand_raise(slot) } else { None };
                let mut done = locked(&DONE.0, L_DONE);
                while slot.phase.load(Ordering::Acquire) == RUNNING {
                    done = DONE.1.wait_timeout(done, std::time::Duration::from_millis(2)).unwrap_or_else(|e| e.into_inner()).0;
                }
                drop(done);
                if let Some(h) = raised {
                    crate::front::waited_thread(h, false, true);
                }
                if execute {
                    crate::front::boost(false);
                }
                let ns = since.elapsed().as_nanos() as u64;
                add(C_WAITS, 1);
                add(C_WAIT_NS, ns);
                if execute {
                    add(C_EXEC_WAIT_NS, ns);
                }
            }
            phase => {
                if slot.phase.compare_exchange(phase, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                    let since = std::time::Instant::now();
                    if phase == NOTING {
                        add(C_CAUGHT_UP, 1);
                        add(C_CAUGHT_NOTES, locked(&slot.notes, L_NOTES).notes.len() as u64);
                        let mut whys = WHY.lock().unwrap_or_else(|e| e.into_inner());
                        match whys.iter_mut().find(|w| w.0 == why) {
                            Some(w) => w.1 += 1,
                            None => whys.push((why, 1)),
                        }
                    } else {
                        add(C_BY_WAITER, 1);
                    }
                    run(list, slot);
                    if execute {
                        let ns = since.elapsed().as_nanos() as u64;
                        add(C_EXEC_WAIT_NS, ns);
                    }
                    return;
                }
            }
        }
    }
}

/// `LARP_EXEC_ORDER=1`, off by default: at the title's execute, its lists still waiting for a translating thread
/// go to the front of the line, in the execute's order: the lists the frame waits for now are translated before
/// lists closed earlier that a later execute submits.
pub(crate) fn exec_order_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = on() && std::env::var("LARP_EXEC_ORDER").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("deferred lists: an execute's lists not begun go to the front of the translators' line (LARP_EXEC_ORDER=1)");
        }
        on
    })
}

/// [`exec_order_on`]: the queued jobs of `lists` (in this order) to the front of the shared line; counted.
pub(crate) fn to_front(lists: &[usize]) {
    let Some(pool) = POOL.get() else { return };
    if !pool.own.is_empty() {
        return;
    }
    let mut ready = locked(&pool.ready, L_READY);
    if ready.is_empty() {
        return;
    }
    let mut mine: Vec<Job> = Vec::new();
    let mut rest: VecDeque<Job> = VecDeque::with_capacity(ready.len());
    for job in ready.drain(..) {
        match &job {
            Job::List(l, _) if lists.contains(l) => mine.push(job),
            _ => rest.push_back(job),
        }
    }
    if mine.is_empty() {
        *ready = rest;
        return;
    }
    add(C_FRONTED, mine.len() as u64);
    // (In the execute's order.)
    mine.sort_by_key(|j| match j {
        Job::List(l, _) => lists.iter().position(|x| x == l).unwrap_or(usize::MAX),
        Job::Piece(..) | Job::Stream(..) => usize::MAX,
    });
    for job in mine.into_iter().rev() {
        rest.push_front(job);
    }
    *ready = rest;
}

/// `LARP_EXEC_HELP=1`, off by default: whether the title's thread that submits, while it waits for a list of
/// its submission that a translating thread runs, translates the submission's later lists that no thread has
/// begun (they are needed before the submission returns anyway).
pub(crate) fn help_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = on() && std::env::var("LARP_EXEC_HELP").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!(
                "deferred lists: an execute that waits for a list under translation translates its later lists no thread \
                 has begun meanwhile (LARP_EXEC_HELP=1)"
            );
        }
        on
    })
}

/// `settle(list, slot, "execute", true)` for the `i`-th of a submission's `lists`, with help
/// ([`help_on`]): while a translating thread runs the list, this thread runs the later lists of the
/// submission that are queued and not begun, one at a time, and looks again after each.
pub(crate) fn settle_helped(lists: &[(usize, &Slot)], i: usize) {
    let (list, slot) = lists[i];
    if REPLAYING.get() == list {
        return;
    }
    loop {
        match slot.phase.load(Ordering::Acquire) {
            DIRECT => return,
            RUNNING => {
                let since = std::time::Instant::now();
                crate::front::boost(true);
                let raised = demand_raise(slot);
                let mut waited = false;
                while slot.phase.load(Ordering::Acquire) == RUNNING {
                    // A later list of the submission that nothing has begun: run here.
                    let later = lists[i + 1..].iter().find(|(_, s)| {
                        s.phase.load(Ordering::Acquire) == QUEUED
                            && s.phase.compare_exchange(QUEUED, RUNNING, Ordering::AcqRel, Ordering::Acquire).is_ok()
                    });
                    if let Some(&(other, other_slot)) = later {
                        add(C_HELP_LISTS, 1);
                        let at = std::time::Instant::now();
                        run(other, other_slot);
                        add(C_HELP_NS, at.elapsed().as_nanos() as u64);
                        continue;
                    }
                    waited = true;
                    let done = locked(&DONE.0, L_DONE);
                    if slot.phase.load(Ordering::Acquire) == RUNNING {
                        drop(DONE.1.wait_timeout(done, std::time::Duration::from_micros(500)).unwrap_or_else(|e| e.into_inner()));
                    }
                }
                if let Some(h) = raised {
                    crate::front::waited_thread(h, false, true);
                }
                crate::front::boost(false);
                let ns = since.elapsed().as_nanos() as u64;
                add(C_WAITS, 1);
                add(C_WAIT_NS, ns);
                add(C_EXEC_WAIT_NS, ns);
                if !waited {
                    add(C_HELP_NO_WAIT, 1);
                }
            }
            _ => return settle(list, slot, "execute", true),
        }
    }
}

/// With the frame line: the counts since the last, over `frames` frames.
pub(crate) fn report(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    {
        let said: Vec<String> = LOCK_HELD
            .iter()
            .zip(LOCK_NAMES)
            .map(|(l, name)| {
                let v: Vec<f64> = l.iter().map(|a| a.swap(0, Ordering::Relaxed) as f64).collect();
                format!("{name} {:.1} ({:.3} ms) / {:.1} ({:.3} ms)", v[0] / frames, v[1] / 1e6 / frames, v[2] / frames, v[3] / 1e6 / frames)
            })
            .collect();
        tracing::info!(
            "deferred lists: locks found held, a frame, by the title's threads (ms stood) / by the translating threads: {}",
            said.join("; ")
        );
    }
    let c: Vec<f64> = COUNTS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64).collect();
    let mut whys = std::mem::take(&mut *WHY.lock().unwrap_or_else(|e| e.into_inner()));
    whys.sort_by(|a, b| b.1.cmp(&a.1));
    let whys: Vec<String> = whys.iter().take(8).map(|(w, n)| format!("{w} {:.1}", *n as f64 / frames)).collect();
    tracing::info!(
        "deferred lists: a frame: {:.1} lists written down to their close ({:.1} translated by our threads, {:.1} by the \
         thread that needed them), {:.0} notes, translation {:.2} ms summed (longest list {:.2} ms); {:.1} lists caught \
         up on the title's thread at a call not written down ({:.0} notes; by call: {}); waits for a translation under \
         way {:.1}, {:.2} ms; the title's executes stood for translations {:.2} ms; pieces cut off lists (LARP_DEFER_PIECE={}) \
         {:.1} ({:.1} translated by our threads), their translation {:.2} ms summed, the cuts {:.3} ms, the lists' threads \
         stood or translated for their pieces {:.2} ms; writes into persistent tables {:.1}, of them {:.1} found draws written \
         down with the table bound and not yet translated (LARP_DEFER_TABLES={}): {:.1} lists cut for them, {:.1} pieces or \
         lists translated by the writing thread, {:.2} ms stood",
        c[C_QUEUED] / frames,
        c[C_BY_WORKER] / frames,
        c[C_BY_WAITER] / frames,
        c[C_NOTES] / frames,
        c[C_RUN_NS] / 1e6 / frames,
        c[C_MOST_RUN_NS] / 1e6,
        c[C_CAUGHT_UP] / frames,
        c[C_CAUGHT_NOTES] / frames,
        if whys.is_empty() { "none".to_owned() } else { whys.join(", ") },
        c[C_WAITS] / frames,
        c[C_WAIT_NS] / 1e6 / frames,
        c[C_EXEC_WAIT_NS] / 1e6 / frames,
        piece(),
        c[C_PIECES] / frames,
        c[C_PIECE_BY_WORKER] / frames,
        c[C_PIECE_NS] / 1e6 / frames,
        c[C_CUT_NS] / 1e6 / frames,
        c[C_PIECE_WAIT_NS] / 1e6 / frames,
        c[C_TABLE_WRITES] / frames,
        c[C_TABLE_FOUND] / frames,
        if tables_wait() { "wait" } else { "off" },
        c[C_TABLE_CUTS] / frames,
        c[C_TABLE_HELPED] / frames,
        c[C_TABLE_WAIT_NS] / 1e6 / frames,
    );
    if exec_order_on() {
        tracing::info!("bandaid execute order (LARP_EXEC_ORDER=1), a frame: {:.1} lists moved to the front of the line at their execute", c[C_FRONTED] / frames);
    }
    early_report(frames);
    if help_on() {
        tracing::info!(
            "bandaid execute help (LARP_EXEC_HELP=1), a frame: {:.1} later lists of a submission translated by its thread              while it waited for an earlier one, {:.2} ms; {:.1} waits that ended with no sleep",
            c[C_HELP_LISTS] / frames,
            c[C_HELP_NS] / 1e6 / frames,
            c[C_HELP_NO_WAIT] / frames,
        );
    }
}
