//! Command queues. Submitted lists run on the host GPU and are waited for,
//! so fence signals complete at once.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, QUEUE, S_OK, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const QUEUE_IIDS: [Iid; 4] = [
    guid(
        0x0ec870a6,
        0x5d7e,
        0x4c22,
        [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDesc {
    kind: u32,
    priority: i32,
    flags: u32,
    nodes: u32,
}

/// The title reads the list type right after the header.
#[repr(C)]
struct Queue {
    object: Object,
    kind: u32,
    desc: QueueDesc,
    /// What the queue was given after a wait for a fence that had not been
    /// reached, in order; it runs when the fence gets there.
    held: std::sync::Mutex<Vec<Held>>,
}
const _: () = assert!(std::mem::offset_of!(Queue, kind) == 0x10);

/// One thing a waiting queue holds back.
enum Held {
    /// The queue waits for the fence to reach the value.
    Wait(crate::fence::FenceRef, u64),
    /// A list of the next submission waits for a memory value.
    Value(crate::list::ValueWait),
    /// A submission: the lists' host sides, taken from the title's lists
    /// (which it may reset meanwhile), and the order they run in; and per
    /// host queue (`crate::queues`) the fence value from which the card has
    /// run what came before the bottom-of-pipe write that met a wait before
    /// it ([`value_met`]; 0: none).
    Run(Vec<crate::list::Detached>, Vec<usize>, [u64; 2]),
    /// A signal of the queue's, due after what it holds before it.
    Signal(crate::fence::FenceRef, u64),
}

/// The queues that hold something (their addresses). A queue is taken off
/// it and freed with this lock and [`RELEASING`] held ([`release`]): who
/// reads a queue through it holds one of the two.
static WAITING: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// One pass of [`release_held`] at a time. A queue's own submissions keep
/// their order without it: a pass holds the queue's `held` lock from
/// taking a submission off its front until the submission is sent, so a
/// second pass cannot send the one behind it first. What it orders is the
/// pass's last word, [`STANDS_AT_VALUE`]: each pass says whether a queue
/// is left standing at an unmet memory value, and with two passes at once
/// an older pass's "no" could land after a newer pass's "yes", and the
/// watcher ([`watch_values`]) would sleep while a queue stands at the gate.
/// It is held for the whole pass, waits for the card included, and is not
/// narrowed: every wait for the card inside a pass is also under the host's
/// submission lock (a submission sent or waited for, a settle for a value
/// wait), which any caller that could send work needs as well, so a
/// narrower lock would free no one to send. It also keeps a queue from
/// being freed while a pass reads it from its copy of [`WAITING`]
/// ([`release`]).
static RELEASING: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Set when a speculative `release_held(false, _)` sees `RELEASING` busy and
/// returns without blocking; the current holder re-checks after its pass.
static RECHECK: AtomicBool = AtomicBool::new(false);

/// Who waits to take [`RELEASING`] ([`RELEASE_WAITED`]'s places).
#[derive(Clone, Copy)]
pub(crate) enum Releaser {
    /// The title's queue calls: a submission, a wait, the release of a
    /// queue.
    Queue = 0,
    /// The title's present.
    Present = 1,
    /// A fence set at once by a signal (`crate::fence`): the title's
    /// signal on the fence, or a queue's that nothing holds back.
    Fence = 2,
    /// The thread that looks at the queues after a landing
    /// (`crate::host`).
    Helper = 3,
    /// The thread that watches the memory value a queue stands at
    /// ([`watch_values`]).
    Watcher = 4,
}

/// Since the last frame-rate line: microseconds spent waiting to take
/// [`RELEASING`], by [`Releaser`].
static RELEASE_WAITED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// [`RELEASING`], taken for `by`, its wait counted.
fn releasing(by: Releaser) -> std::sync::MutexGuard<'static, ()> {
    let waiting = std::time::Instant::now();
    let one = lock(&RELEASING);
    RELEASE_WAITED[by as usize].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
    one
}

/// For the frame-rate line: [`RELEASE_WAITED`] since the last one, and
/// zeroed.
pub(crate) fn release_waited() -> [u64; 5] {
    RELEASE_WAITED.each_ref().map(|w| w.swap(0, Ordering::Relaxed))
}

/// Whether a queue stands at a wait for a memory value that is not met
/// ([`release_held`] says so each time it has looked), and the word for the
/// thread that watches such memory ([`watch_values`]).
static STANDS_AT_VALUE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// How often the memory of a value wait a queue stands at is read.
const VALUE_WATCH: std::time::Duration = std::time::Duration::from_micros(100);

/// The thread that reads the memory value a queue stands at, while one
/// does, and has the queues looked at once it is met.
///
/// A queue's wait for a memory value is the card's on the console: the
/// card goes on when the value is there, whoever stored it. The title
/// stores one such value with its CPU, with no call of ours behind the
/// store: its CPU gate word, by a job that nothing on its CPU waits for.
/// Everything else that
/// looks at the queues is a call of the title's or a landing of ours
/// ([`release_held`]'s callers), and the title need not make one: its
/// render thread, in a synchronous texture read-back, submits and then
/// spins on its fence's memory, the signal of which the queue holds behind
/// the gate's wait. With the store after the last look, no frame followed
/// (five runs, the first frame of the world at a cap of
/// 60).
fn watch_values() {
    crate::host::frame_thread();
    let fast = crate::perf_flags::fast_value_watch();
    loop {
        wait_to_stand();
        if fast {
            VALUE_WATCH_WAKES.fetch_add(1, Ordering::Relaxed);
            let watched = watch_stand(
                value_met_now,
                || STANDING.load(Ordering::Acquire),
                value_met_hit,
                SPIN_BUDGET,
                VALUE_WATCH,
            );
            SPIN_HITS.fetch_add(watched.spin_hits, Ordering::Relaxed);
            SLEEP_HITS.fetch_add(watched.sleep_hits, Ordering::Relaxed);
            WAIT_US.fetch_add(watched.wait_us, Ordering::Relaxed);
            continue;
        }
        std::thread::sleep(VALUE_WATCH);
        if value_met_now() {
            value_met_hit();
        }
    }
}

fn wait_to_stand() {
    let mut stands = lock(&STANDS_AT_VALUE.0);
    while !*stands {
        let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
        stands = STANDS_AT_VALUE.1.wait(stands).unwrap_or_else(|e| e.into_inner());
    }
}

fn value_met_now() -> bool {
    // Without a wait for a lock a looker holds: it looks itself.
    WAITING.try_lock().is_ok_and(|waiting| {
        waiting.iter().any(|&q| {
            // SAFETY: a live queue: one is freed and taken off the list with the list locked ([`release`]).
            let held = unsafe { &(*(q as *const Queue)).held };
            held.try_lock().is_ok_and(|held| matches!(held.first(), Some(Held::Value(wait)) if wait.met()))
        })
    })
}

fn value_met_hit() {
    static SEEN: AtomicU64 = AtomicU64::new(0);
    let seen = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
    if seen <= 4 || seen.is_power_of_two() {
        tracing::debug!(
            times = seen,
            "queues: a memory value a queue stood at was stored with no call behind it; the queues are looked at"
        );
    }
    release_held(false, Releaser::Watcher);
}

static STANDING: AtomicBool = AtomicBool::new(false);
static VALUE_WATCH_WAKES: AtomicU64 = AtomicU64::new(0);
static SPIN_HITS: AtomicU64 = AtomicU64::new(0);
static SLEEP_HITS: AtomicU64 = AtomicU64::new(0);
static WAIT_US: AtomicU64 = AtomicU64::new(0);

const SPIN_BUDGET: std::time::Duration = std::time::Duration::from_micros(250);
const SPINS_PER_LOOK: u32 = 32;

pub(crate) fn value_watch_counts() -> [u64; 4] {
    [&VALUE_WATCH_WAKES, &SPIN_HITS, &SLEEP_HITS, &WAIT_US].map(|count| count.swap(0, Ordering::Relaxed))
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Watched {
    spin_hits: u64,
    sleep_hits: u64,
    wait_us: u64,
}

fn watch_stand(
    mut met: impl FnMut() -> bool,
    standing: impl Fn() -> bool,
    mut hit: impl FnMut(),
    spin: std::time::Duration,
    nap: std::time::Duration,
) -> Watched {
    let mut watched = Watched::default();
    let began = std::time::Instant::now();
    let mut waiting_since = began;
    let mut slept = false;
    let mut just_hit = false;
    while standing() {
        if met() {
            if just_hit {
                std::thread::sleep(nap);
                slept = true;
                just_hit = false;
                continue;
            }
            if slept {
                watched.sleep_hits += 1;
            } else {
                watched.spin_hits += 1;
            }
            watched.wait_us += u64::try_from(waiting_since.elapsed().as_micros()).unwrap_or(u64::MAX);
            hit();
            just_hit = true;
            continue;
        }
        if just_hit {
            waiting_since = std::time::Instant::now();
            just_hit = false;
        }
        if began.elapsed() < spin {
            for _ in 0..SPINS_PER_LOOK {
                std::hint::spin_loop();
            }
        } else {
            std::thread::sleep(nap);
            slept = true;
        }
    }
    watched
}

/// Says whether a queue stands at an unmet wait for a memory value
/// ([`STANDS_AT_VALUE`]), and starts the thread that watches for it.
fn stands_at_value(stands: bool) {
    let mut now = lock(&STANDS_AT_VALUE.0);
    if *now == stands {
        return;
    }
    *now = stands;
    STANDING.store(stands, Ordering::Release);
    drop(now);
    if stands {
        static WATCHER: std::sync::Once = std::sync::Once::new();
        WATCHER.call_once(|| {
            if let Err(e) = std::thread::Builder::new().name("larp-value-wait".into()).spawn(watch_values) {
                tracing::warn!(error = %e, "queues: no thread to watch the memory values they wait for");
            }
        });
        STANDS_AT_VALUE.1.notify_one();
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

// Queues wait for fences, and a list is cut into host lists at its waits
// for memory values (`crate::list::cut`): a queue runs a submission part by
// part ([`submit_cut`]), standing at each wait until the value is in
// memory, with everything recorded before the wait run and its
// bottom-of-pipe writes done, as on the console.
//
// Holding a submission whole made the title's queues wait for each other:
// a graphics submission was held for a value a compute list writes, and
// that compute list for a value an earlier list of the same graphics
// submission writes. Nothing moved until the present forced it, and the
// title reached its present only after waiting about 2.5 s, every frame
// (four runs: 2.4-2.9 s from the last submission to the present call,
// 13-32 ms before waits were honoured; the frame's main graphics
// submissions, 88 lists, ran forced, the compute lists before them).
// Held list by list a wait still held its whole list: the title's lists
// are chains of jobs, each behind a wait for a value another queue's list
// writes in the middle of its own chain (one frame: a compute
// list of 433 commands with 13 waits; graphics lists of the form "341
// dispatches, wait, draws"), so two lists each waited for a write behind
// the other's wait and only the present moved them, in the wrong order.
//
// A present runs what queues still hold: a wait is not kept across frames.

// ---------------------------------------------------------------- bandaid: LARP_EXEC_BATCH
//
// `LARP_EXEC_BATCH=<n>` (off by default; `1` means 4): from the frame's n-th ExecuteCommandLists on, a graphics
// or compute execute whose lists need no cut (no wait inside, `crate::list::cut_list`), asked for no heap pass
// list (`crate::heapahead::wants`), on a queue that holds nothing, takes its lists from the title's lists as a
// submission sent ahead does (`crate::list::detach`) and returns: the lists wait in a batch with those of the
// executes after it on the same queue, and one host submission sends them all, in their order. In a traced frame
// executes 5 to 8 were each called the moment the one before returned, with their lists translated, about 1.1 ms
// inside larp each, mostly the stages every submission runs once: they held the title's present.
// The batch is sent (`batch_flush`, counted by cause) before: an execute that is not batched or is on another
// queue, any queue's Signal or Wait, the title's present; when it holds `BATCH_MOST` lists; and by the thread
// `larp-batch` 0.5 ms after the batch's last execute (an event wait with a time limit, no spin), so a title thread
// that polls memory a batched list writes is never left waiting for more than that.

/// The batch: the queue, the lists taken (with their order), the lists' count, when the last joined.
struct Batch {
    queue: usize,
    /// Signals of the batch's queue made after its lists (each fence held, `crate::fence::FenceRef`): done
    /// once they are sent, in order.
    signals: Vec<(crate::fence::FenceRef, u64)>,
    taken: Vec<crate::list::Detached>,
    order: Vec<usize>,
    lists: usize,
    executes: u64,
    last: Option<std::time::Instant>,
}

// SAFETY: D3D12 objects are free-threaded; the detached lists are touched by the thread that sends them, alone.
unsafe impl Send for Batch {}

static BATCH: std::sync::Mutex<Batch> =
    std::sync::Mutex::new(Batch { queue: 0, signals: Vec::new(), taken: Vec::new(), order: Vec::new(), lists: 0, executes: 0, last: None });
static BATCH_PENDING: AtomicBool = AtomicBool::new(false);
static BATCH_WAKE: std::sync::Condvar = std::sync::Condvar::new();
/// Flushes by cause: an execute not batched or on another queue, a Signal, a Wait, the present, the size, the time;
/// then executes batched and batches sent, lists sent in batches.
const F_EXECUTE: usize = 0;
const F_SIGNAL: usize = 1;
const F_WAIT: usize = 2;
const F_PRESENT: usize = 3;
const F_SIZE: usize = 4;
const F_TIME: usize = 5;
const B_EXECUTES: usize = 6;
const B_SENT: usize = 7;
const B_LISTS: usize = 8;
const B_SIGNALS: usize = 9;
static BATCH_STATS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
const BATCH_MOST: usize = 128;
const BATCH_AFTER: std::time::Duration = std::time::Duration::from_micros(500);

/// `LARP_EXEC_BATCH`'s first execute of a frame batched (0: off).
fn batch_from() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        let n = match std::env::var("LARP_EXEC_BATCH").ok().map(|v| v.trim().to_owned()).as_deref() {
            None | Some("" | "0") => 0,
            Some("1") => 4,
            Some(n) => n.parse::<u64>().unwrap_or(0).clamp(2, 64),
        };
        if n != 0 {
            if !crate::host::late() {
                tracing::warn!("LARP_EXEC_BATCH needs submissions sent ahead; off");
                return 0;
            }
            match std::thread::Builder::new().name("larp-batch".into()).spawn(batch_thread) {
                Ok(_) => tracing::info!("LARP_EXEC_BATCH: from the frame's execute {n} on, executes are sent in batches"),
                Err(e) => {
                    tracing::warn!(error = %e, "LARP_EXEC_BATCH: no thread; off");
                    return 0;
                }
            }
        }
        n
    })
}

fn batch_on() -> bool {
    batch_from() != 0
}

/// A batch waits to be sent (`LARP_PRESEND` makes no submission then).
// (`LARP_PRESEND` is not in this build: kept, unread.)
#[allow(dead_code)]
pub(crate) fn batch_pending() -> bool {
    BATCH_PENDING.load(Ordering::Acquire)
}

/// The execute of `lists` on `this` joins the batch if it may (true); else the batch is sent first (false: the
/// caller goes on as without batches).
fn batch_take(this: This, lists: &[This]) -> bool {
    // (`EXEC_SINCE_PRESENT` counts the executes returned since the present: this is the next one.)
    let number = crate::host::EXEC_SINCE_PRESENT.load(Ordering::Acquire) + 1;
    let may = number >= batch_from()
        && lock(&queue(this).held).is_empty()
        && !lists.iter().any(|&l| crate::list::cut_list(l))
        && !crate::heapahead::wants(lists);
    let mut batch = BATCH.lock().unwrap_or_else(|e| e.into_inner());
    if !may || (BATCH_PENDING.load(Ordering::Acquire) && batch.queue != this as usize) {
        send_batch(&mut batch, F_EXECUTE);
        return false;
    }
    let (taken, order) = crate::list::detach(lists);
    let base = batch.taken.len();
    batch.order.extend(order.into_iter().map(|i| i + base));
    batch.taken.extend(taken);
    batch.queue = this as usize;
    batch.lists += lists.len();
    batch.executes += 1;
    batch.last = Some(std::time::Instant::now());
    BATCH_STATS[B_EXECUTES].fetch_add(1, Ordering::Relaxed);
    crate::dlssfg::submitted(lists);
    BATCH_PENDING.store(true, Ordering::Release);
    if batch.lists >= BATCH_MOST {
        send_batch(&mut batch, F_SIZE);
    } else {
        BATCH_WAKE.notify_one();
    }
    true
}

/// Sends what the batch holds (under its lock: one batch at a time, in order).
fn send_batch(batch: &mut Batch, why: usize) {
    if !BATCH_PENDING.load(Ordering::Acquire) {
        return;
    }
    BATCH_PENDING.store(false, Ordering::Release);
    BATCH_STATS[why].fetch_add(1, Ordering::Relaxed);
    BATCH_STATS[B_SENT].fetch_add(1, Ordering::Relaxed);
    BATCH_STATS[B_LISTS].fetch_add(batch.lists as u64, Ordering::Relaxed);
    // The next batch gets the room this one grew to (traced: the submitting thread grew these vectors
    // list by list, a host list moved at each growth).
    let room = if crate::list::prealloc() { (batch.taken.capacity(), batch.order.capacity()) } else { (0, 0) };
    let taken = std::mem::replace(&mut batch.taken, Vec::with_capacity(room.0));
    let order = std::mem::replace(&mut batch.order, Vec::with_capacity(room.1));
    batch.lists = 0;
    batch.executes = 0;
    batch.last = None;
    let signals = std::mem::take(&mut batch.signals);
    let this = batch.queue as This;
    if let Some(host) = crate::host::host() {
        host.execute_late(taken, order, crate::queues::for_kind(queue(this).kind), [0; 2]);
    }
    for (fence, value) in signals {
        line_signal(this, fence, value);
    }
    release_held(false, Releaser::Queue);
}

/// A Signal of `fence` to `value` on `this`: into the batch if one waits on that queue (true); else the batch, if
/// any, is sent first and the caller signals (false).
fn batch_signal(this: This, fence: This, value: u64) -> bool {
    if !BATCH_PENDING.load(Ordering::Acquire) || crate::behind::on() {
        return false;
    }
    let mut batch = BATCH.lock().unwrap_or_else(|e| e.into_inner());
    if !BATCH_PENDING.load(Ordering::Acquire) {
        return false;
    }
    if batch.queue == this as usize && !this.is_null() {
        batch.signals.push((crate::fence::FenceRef::retain(fence), value));
        BATCH_STATS[B_SIGNALS].fetch_add(1, Ordering::Relaxed);
        return true;
    }
    send_batch(&mut batch, F_SIGNAL);
    false
}

/// Sends the batch, if one waits, for `why` (one of the `F_` causes).
pub(crate) fn batch_flush(why: usize) {
    if !BATCH_PENDING.load(Ordering::Acquire) {
        return;
    }
    let mut batch = BATCH.lock().unwrap_or_else(|e| e.into_inner());
    send_batch(&mut batch, why);
}

/// `larp-batch`: sends a batch whose last execute is `BATCH_AFTER` old.
fn batch_thread() {
    let mut batch = BATCH.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match batch.last {
            None => {
                batch = BATCH_WAKE.wait(batch).unwrap_or_else(|e| e.into_inner());
            }
            Some(last) => {
                let age = last.elapsed();
                if age >= BATCH_AFTER {
                    send_batch(&mut batch, F_TIME);
                } else {
                    batch = BATCH_WAKE.wait_timeout(batch, BATCH_AFTER - age).unwrap_or_else(|e| e.into_inner()).0;
                }
            }
        }
    }
}

/// `LARP_EXEC_BATCH`: an execute under way; its drop counts it among those returned since the present
/// (`crate::host::EXEC_SINCE_PRESENT`).
struct ExecBusy;
impl Drop for ExecBusy {
    fn drop(&mut self) {
        crate::host::exec_ends();
    }
}

/// `crate::behind`: on the title's thread: the submission's lists are taken from the
/// title's lists now (it may reset them when this returns), cut as [`submit_cut`] cuts
/// them, and go into the line.
fn submit_behind(this: This, lists: &[This]) {
    let first = lists.iter().position(|&l| crate::list::cut_list(l)).unwrap_or(lists.len());
    let head = (first > 0).then(|| crate::list::detach(&lists[..first]));
    let parts = if first < lists.len() { crate::list::detach_parts(&lists[first..]) } else { Vec::new() };
    crate::dlssfg::submitted(lists);
    crate::behind::submit(this as usize, head, parts);
}

/// `crate::behind`: on the line's thread: what [`submit_cut`] does with a submission,
/// its lists taken already. The head runs at once if the queue holds nothing (else it
/// goes behind what the queue holds, as [`submit_cut`] then gives everything to the
/// queue), the parts go behind what the queue holds.
pub(crate) fn line_submit(this: This, head: Option<(Vec<crate::list::Detached>, Vec<usize>)>, parts: crate::list::Parts) {
    let Some(host) = crate::host::host() else {
        return;
    };
    let mut head = head;
    let mut given = false;
    {
        let mut held = lock(&queue(this).held);
        if !held.is_empty()
            && let Some((taken, order)) = head.take()
        {
            held.push(Held::Run(taken, order, [0; 2]));
            given = true;
        }
    }
    if let Some((taken, order)) = head {
        host.execute_late(taken, order, crate::queues::for_kind(queue(this).kind), [0; 2]);
    }
    if !parts.is_empty() {
        let mut held = lock(&queue(this).held);
        for (waits, taken, order) in parts {
            held.extend(waits.into_iter().map(Held::Value));
            held.push(Held::Run(taken, order, [0; 2]));
        }
        given = true;
    }
    if given {
        let mut waiting = lock(&WAITING);
        if !waiting.contains(&(this as usize)) {
            waiting.push(this as usize);
        }
    }
    release_held(false, Releaser::Queue);
}

/// A submission to a queue whose lists are cut at their waits.
/// The lists before the first one that waits run at once if the queue
/// holds nothing; the rest goes behind what the queue holds, part by part
/// (`crate::list::detach_parts`): the waits of a part, then its host
/// lists. [`release_held`] runs the queue's line as far as the values are
/// there, now and whenever a submission has run.
fn submit_cut(this: This, lists: &[This]) {
    let Some(host) = crate::host::host() else {
        return;
    };
    let first = if lock(&queue(this).held).is_empty() {
        lists
            .iter()
            .position(|&l| crate::list::cut_list(l))
            .unwrap_or(lists.len())
    } else {
        0
    };
    #[cfg(feature = "diagnostics")]
    crate::capture::op(this as usize, || {
        let named: Vec<String> = lists
            .iter()
            .map(|&l| match crate::list::host_list(l) {
                Some(h) => format!("{:#x}", std::ptr::from_ref(h) as usize),
                None => format!("title {l:?}"),
            })
            .collect();
        format!(
            "SUBMIT queue kind {:?} held {} lists {named:?} (the first {first} run at once, the rest part by part)",
            Some(queue(this).kind),
            first < lists.len()
        )
    });
    if first > 0 && crate::host::late() {
        // Sent to the card and not waited for: their host sides are taken
        // from the title's lists (which it may reset before they have run)
        // and come back, with their tables' slots, when they are settled.
        host.execute_late_lists(&lists[..first], crate::queues::for_kind(queue(this).kind));
    } else if first > 0 {
        let now: Vec<_> = lists[..first]
            .iter()
            .flat_map(|&l| crate::list::host_lists_of(l))
            .collect();
        host.execute(&now);
        // They have run: their descriptor tables' slots are free again, as
        // on the path without cuts ([`execute`]). This path replaced that
        // one without the call, so the lists that run at once kept their
        // slots until the title's reset and the ring ran out as before
        // (one run: 3,143 of 15,942 tables refused in one frame).
        crate::list::tables_done(&lists[..first]);
    }
    // An upscaler dispatch among them is the one the next present's frame
    // generation goes by, whether its list runs now or is held at a wait:
    // the present runs what the queues still hold before it shows anything.
    crate::dlssfg::submitted(lists);
    if first < lists.len() {
        let parts = crate::list::detach_parts(&lists[first..]);
        static SEEN: AtomicU64 = AtomicU64::new(0);
        if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::debug!(
                kind = queue(this).kind,
                lists = lists.len(),
                run_at_once = first,
                parts = parts.len(),
                waits = parts.iter().map(|p| p.0.len()).sum::<usize>(),
                "queues: a submission is given to its queue part by part (its lists wait for memory values)"
            );
        }
        {
            let mut held = lock(&queue(this).held);
            for (waits, taken, order) in parts {
                held.extend(waits.into_iter().map(Held::Value));
                held.push(Held::Run(taken, order, [0; 2]));
            }
        }
        let mut waiting = lock(&WAITING);
        if !waiting.contains(&(this as usize)) {
            waiting.push(this as usize);
        }
    }
    // What ran may be what another queue waits for, and what was just
    // given to the queue may be free to run already.
    release_held(false, Releaser::Queue);
}

/// Adds `what()` to what the queue holds, if it holds anything (it waits
/// for a fence): whether it was added.
fn hold(this: This, what: impl FnOnce() -> Held) -> bool {
    if this.is_null() {
        return false;
    }
    let mut held = lock(&queue(this).held);
    if held.is_empty() {
        return false;
    }
    held.push(what());
    true
}

fn drain_held(all: bool) {
    // Whether a queue is left standing at a memory value: the last pass
    // over the queues says (it moves nothing).
    let mut at_value;
    loop {
        at_value = false;
        let queues = lock(&WAITING).clone();
        let mut moved = false;
        for q in queues {
            // SAFETY: a live queue: one is freed and taken off the list
            // only with `RELEASING` held, which this pass holds
            // ([`release`]).
            let held = unsafe { &(*(q as *const Queue)).held };
            let mut held = lock(held);
            loop {
                let met = match held.first() {
                    None => break,
                    Some(Held::Wait(fence, value))
                        if !all && crate::fence::value(fence.as_this()) < *value =>
                    {
                        break;
                    }
                    Some(Held::Value(wait)) => match value_met(wait) {
                        None if !all => {
                            at_value = true;
                            break;
                        }
                        met => met,
                    },
                    Some(_) => None,
                };
                match held.remove(0) {
                    Held::Wait(..) => {}
                    Held::Value(wait) => {
                        // The part behind the wait goes behind the write
                        // that meets it, on whichever host queue.
                        if let Some(after) = met
                            && let Some(Held::Run(_, _, behind)) = held.iter_mut().find(|h| matches!(h, Held::Run(..)))
                        {
                            for (b, a) in behind.iter_mut().zip(after) {
                                *b = (*b).max(a);
                            }
                        }
                        // Passed at a present without being met: what the
                        // queue stood at.
                        if all && met.is_none() {
                            static SEEN: AtomicU64 = AtomicU64::new(0);
                            if SEEN.fetch_add(1, Ordering::Relaxed) < 16 {
                                tracing::warn!(
                                    queue = format_args!("{q:#x}"),
                                    ?wait,
                                    "queues: a wait for a memory value was not met at a present; the queue runs on"
                                );
                            }
                        }
                    }
                    Held::Run(lists, order, after) => {
                        // Diagnostics: the fed heap's check names the
                        // lists a released part (`crate::heapfeed::Released`).
                        #[cfg(feature = "diagnostics")]
                        let _released = crate::heapfeed::Released::part();
                        #[cfg(feature = "diagnostics")]
                        crate::capture::op(q, || {
                            format!(
                                "RUN held submission of {} lists (forced {all})",
                                order.len()
                            )
                        });
                        // Diagnostics: the part behind this one stands at
                        // waits that are met already, so the two could have
                        // been one host submission (one wait for the card,
                        // each range shaders write compared once).
                        #[cfg(feature = "diagnostics")]
                        {
                            let waits = held.iter().take_while(|h| matches!(h, Held::Value(_))).count();
                            if waits > 0
                                && matches!(held.get(waits), Some(Held::Run(..)))
                                && held[..waits].iter().all(|h| matches!(h, Held::Value(w) if w.met()))
                            {
                                crate::copystat::add(crate::copystat::C::PartsTogether, 1);
                            }
                        }
                        if crate::host::late()
                            && let Some(host) = crate::host::host()
                        {
                            // Not waited for: the host keeps the lists
                            // until they are settled.
                            // SAFETY: a live queue, as above.
                            let kind = unsafe { (*(q as *const Queue)).kind };
                            host.execute_late(lists, order, crate::queues::for_kind(kind), after);
                        } else {
                            let _ = after;
                            let ran = {
                                let runs: Vec<&crate::host::HostList> =
                                    order.iter().map(|&i| lists[i].host()).collect();
                                match crate::host::host() {
                                    Some(host) => {
                                        host.execute(&runs);
                                        true
                                    }
                                    None => false,
                                }
                            };
                            // They have run: their host lists are used again.
                            if ran {
                                crate::list::recycle(lists, &order);
                            }
                        }
                        if all {
                            #[cfg(feature = "diagnostics")]
                            crate::copystat::add(crate::copystat::C::Forced, 1);
                            static ONCE: AtomicBool = AtomicBool::new(false);
                            if !ONCE.swap(true, Ordering::Relaxed) {
                                tracing::warn!(
                                    "queues: a queue still held a submission at a present; its fence was not reached"
                                );
                            }
                        }
                    }
                    // Behind what was sent to the card and not waited
                    // for, if anything was.
                    Held::Signal(fence, value) => {
                        if !crate::host::late_signal(fence.as_this(), value) {
                            crate::fence::set(fence.as_this(), value);
                        }
                    }
                }
                moved = true;
            }
            if held.is_empty() {
                lock(&WAITING).retain(|&w| w != q);
            }
        }
        if !moved {
            break;
        }
    }
    stands_at_value(at_value);
}

/// Runs what waiting queues hold as far as their fences have been reached
/// (`all`: all of it), each queue's in the order it was given. Called
/// where a fence may have moved: after a signal and after a submission (a
/// list's bottom-of-pipe write may be into a fence), never from inside
/// one. `by` says who calls, for the count of waits to take
/// [`RELEASING`].
pub(crate) fn release_held(all: bool, by: Releaser) {
    if lock(&WAITING).is_empty() {
        return;
    }
    let opt = crate::perf_flags::opt_release_held();
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Release);
    // Only speculative queue/helper/watcher passes may return on contention;
    // fence signals stay synchronous so a rapid fence rewind cannot hide an
    // intermediate signal value, and present drains synchronously.
    let mut guard = if opt && !all && !matches!(by, Releaser::Fence | Releaser::Present) {
        RECHECK.store(true, Ordering::SeqCst);
        match RELEASING.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        }
    } else {
        releasing(by)
    };
    loop {
        RECHECK.store(false, Ordering::SeqCst);
        drain_held(all);
        drop(guard);
        if !crate::perf_flags::opt_release_held() || !RECHECK.load(Ordering::SeqCst) {
            break;
        }
        guard = match RELEASING.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => break,
        };
    }
}

/// At a present: runs the normal pass (when `late`) and then the forced pass
/// under a single `RELEASING` guard so a ready producer is always submitted
/// before any consumer is forced past an unmet wait.
fn release_held_at_present(late: bool) {
    if lock(&WAITING).is_empty() {
        return;
    }
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Release);
    let guard = releasing(Releaser::Present);
    RECHECK.store(false, Ordering::SeqCst);
    if late {
        drain_held(false);
    }
    drain_held(true);
    drop(guard);
    if crate::perf_flags::opt_release_held() && RECHECK.load(Ordering::SeqCst) {
        release_held(false, Releaser::Present);
    }
}

/// What each waiting queue holds, for the stall report (`crate::stall`):
/// its kind, what it stands at with the value there now, and what is
/// behind that. A title thread that waits for a fence a queue holds a
/// signal of, before the present that would run the queue on, waits for
/// good (the title's synchronous texture read-back does, in three runs).
/// Looks without waiting: a lock found held is said.
pub(crate) fn held_report() -> Vec<String> {
    let Ok(waiting) = WAITING.try_lock() else {
        return vec!["queues: the list of waiting queues is locked".into()];
    };
    let mut lines = Vec::new();
    for &q in waiting.iter() {
        // SAFETY: a live queue: one is freed and taken off the list with the list locked ([`release`]).
        let queue = unsafe { &*(q as *const Queue) };
        let Ok(held) = queue.held.try_lock() else {
            lines.push(format!("queue {q:#x} kind {}: what it holds is locked", queue.kind));
            continue;
        };
        let stands = match held.first() {
            None => "nothing".to_string(),
            Some(Held::Wait(fence, value)) => {
                format!(
                    "a wait for the fence {:#x} to reach {value} (now {})",
                    fence.addr(),
                    crate::fence::value(fence.as_this())
                )
            }
            Some(Held::Value(wait)) => format!("{wait:?} (in memory now: {:?})", wait.now()),
            Some(Held::Run(_, order, _)) => format!("a submission of {} lists", order.len()),
            Some(Held::Signal(fence, value)) => format!("a signal of the fence {:#x} to {value}", fence.addr()),
        };
        let count = |f: fn(&Held) -> bool| held.iter().filter(|h| f(h)).count();
        let signals: Vec<String> = held
            .iter()
            .filter_map(|h| match h {
                Held::Signal(fence, value) => {
                    Some(format!("{:#x} to {value} (now {})", fence.addr(), crate::fence::value(fence.as_this())))
                }
                _ => None,
            })
            .take(4)
            .collect();
        lines.push(format!(
            "queue {q:#x} kind {} stands at {stands}; behind it {} fence waits, {} value waits, {} submissions, {} signals {signals:?}",
            queue.kind,
            count(|h| matches!(h, Held::Wait(..))),
            count(|h| matches!(h, Held::Value(_))),
            count(|h| matches!(h, Held::Run(..))),
            count(|h| matches!(h, Held::Signal(..))),
        ));
    }
    lines
}

/// Whether a queue may pass `wait`: memory holds the value, or, with
/// submissions sent to the card without a wait (`crate::host::late`), it
/// will once those in the air have run. If it may, per host queue the
/// fence value from which the card has run what came before the
/// bottom-of-pipe write that meets it (0: none), which the part behind the
/// wait goes behind.
fn value_met(wait: &crate::list::ValueWait) -> Option<[u64; 2]> {
    if wait.met() {
        return Some([0; 2]);
    }
    if crate::host::late() { crate::host::late_met(wait) } else { None }
}

fn queue<'a>(this: This) -> &'a Queue {
    // SAFETY: called from queue methods only.
    unsafe { &*this.cast::<Queue>() }
}

pub(crate) extern "system" fn create(
    _: This,
    desc: *const QueueDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "queues: command queue made");
    let queue = Box::new(Queue {
        object: if crate::device::newer() {
            Object::new(&NEWER_FUNCTIONS)
        } else {
            Object::new(&FUNCTIONS)
        },
        kind: desc.kind,
        desc,
        held: Default::default(),
    });
    object::hand_out(QUEUE, queue, iid, &QUEUE_IIDS, out)
}

/// The console's queue description: an engine or pipe and a queue on it
/// in place of PC's priority and node mask.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDescX {
    kind: u32,
    flags: u32,
    engine_or_pipe: u32,
    queue: u32,
}

/// Device method `CreateCommandQueueX`. The host picks engines itself, so
/// the queue is created as on PC.
pub(crate) extern "system" fn create_x(
    this: This,
    desc: *const QueueDescX,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&x) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(desc = ?x, "queues: console command queue made");
    let desc = QueueDesc {
        kind: x.kind,
        priority: 0,
        flags: x.flags,
        nodes: 1,
    };
    create(this, &desc, iid, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUEUE,
        iid,
        object::is(iid, &QUEUE_IIDS).then_some(this),
        out,
    )
}
/// The title's release of a queue reference. The last one frees the queue,
/// which may still be in [`WAITING`]; whoever reads a queue through that
/// list holds [`RELEASING`] (a pass of [`release_held`], from its copy of
/// the list to its end) or the list's own lock (the memory value watcher,
/// the stall report). So the last release takes both, in a pass's order,
/// takes the queue off the list and frees it before either is let go: no
/// one finds it there freed. A release that leaves a reference takes
/// neither.
extern "system" fn release(this: This) -> u32 {
    // `crate::behind`: what the line holds names queues by their addresses.
    crate::behind::drain();
    let mut held_releasing = false;
    let count = object::release_boxed_held::<Queue, _>(this, || {
        let one = releasing(Releaser::Queue);
        held_releasing = true;
        let mut waiting = lock(&WAITING);
        waiting.retain(|&q| q != this as usize);
        (one, waiting)
    });
    // Hand off any speculative rescan that saw `RELEASING` busy while this
    // queue was being destroyed.
    if held_releasing && RECHECK.load(Ordering::SeqCst) {
        release_held(false, Releaser::Queue);
    }
    count
}

/// Runs the lists' host lists and waits for them (decision 0007). A queue
/// that waits for a fence keeps them until the fence is reached.
extern "system" fn execute(this: This, count: u32, lists: *const This) {
    if lists.is_null() {
        return;
    }
    let _timed = crate::framewaits::call(crate::framewaits::Call::Execute);
    // `LARP_OVERLAY_OURS=1`: its panel's render line ends at the frame's last submission's return.
    let _sent = if crate::overlay::ours::on() { Some(crate::overlay::ours::Submitting) } else { None };
    if let Some(host) = crate::host::host() {
        // SAFETY: the title passes `count` lists.
        let lists = unsafe { std::slice::from_raw_parts(lists, count as usize) };
        // `LARP_OVERLAY_OURS=1`: this thread is of the render side (`overlay::ours::sides`).
        crate::overlay::ours::told();
        // `LARP_EXEC_BATCH`: counted among the executes returned since the present at its drop.
        let _busy = ExecBusy;
        larp_tracy::title_thread_name("title: submits");
        let _zones = crate::submitzones::enter(crate::submitzones::Place::Queue);
        // `LARP_CORES=smt`: the submitting thread is frame-critical.
        crate::front::smt_self_critical();
        crate::front::here(crate::front::EXECUTING);
        crate::front::critical_once();
        // `crate::defer`: the lists' calls are translated before anything looks at them.
        // (bandaid `LARP_EXEC_HELP=1`: the waits helped.)
        crate::list::settle_execute_all(lists);
        #[cfg(feature = "diagnostics")]
        crate::passes::submitted(
            this as usize,
            if this.is_null() { u32::MAX } else { queue(this).kind },
            lists.iter().flat_map(|&l| crate::list::host_parts(l)),
        );
        if !this.is_null() {
            // `LARP_EXEC_BATCH`: from the frame's later executes on, the lists wait in a batch that one
            // host submission sends; anything else first sends the batch.
            if batch_on() && !crate::behind::on() {
                if batch_take(this, lists) {
                    return;
                }
            }
            // `crate::behind`: prepared and sent by the line's thread, behind this call; the frame's
            // pass over the heap's buffer views, made ahead in a list of its own, first.
            if crate::behind::on() {
                let ahead = crate::heapahead::before(lists).map(|list| (vec![list], vec![0]));
                if ahead.is_some() {
                    crate::behind::submit(this as usize, ahead, Vec::new());
                }
                submit_behind(this, lists);
                return;
            }
            if let Some(ahead) = crate::heapahead::before(lists) {
                let mut held = lock(&queue(this).held);
                if held.is_empty() && crate::host::late() {
                    drop(held);
                    host.execute_late(
                        vec![ahead],
                        vec![0],
                        crate::queues::for_kind(queue(this).kind),
                        [0; 2],
                    );
                } else {
                    held.push(Held::Run(vec![ahead], vec![0], [0; 2]));
                    drop(held);
                    let mut waiting = lock(&WAITING);
                    if !waiting.contains(&(this as usize)) {
                        waiting.push(this as usize);
                    }
                }
            }
            submit_cut(this, lists);
            return;
        }
        let kept = hold(this, || {
            let (taken, order) = crate::list::detach(lists);
            Held::Run(taken, order, [0; 2])
        });
        // Diagnostics: the order submissions are made in, next to the
        // commands of the frame's `ops` file (which are in recording order).
        #[cfg(feature = "diagnostics")]
        crate::capture::op(this as usize, || {
            let kind = (!this.is_null()).then(|| queue(this).kind);
            // The lists as the frame's other lines name them (their host sides).
            let named: Vec<String> = lists
                .iter()
                .map(|&l| match crate::list::host_list(l) {
                    Some(h) => format!("{:#x}", std::ptr::from_ref(h) as usize),
                    None => format!("title {l:?}"),
                })
                .collect();
            format!("SUBMIT queue kind {kind:?} held {kept} lists {named:?}")
        });
        if kept {
            return;
        }
        let host_lists: Vec<_> = lists
            .iter()
            .flat_map(|&l| crate::list::host_lists_of(l))
            .collect();
        host.execute(&host_lists);
        crate::list::tables_done(lists);
        // What the lists wrote at the bottom of the pipe may be a fence
        // another queue waits for.
        release_held(false, Releaser::Queue);
        return;
    }
    let _ = this;
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::warn!(count, "queues: command lists submitted with no host device to run them");
    }
}

/// A present's plane as the title fills it (`frame_submit_thread_main`,
/// 72 bytes each): frame token, the plane's resources, then the part of
/// each that is shown and where on the screen (the title gives the whole
/// of one resource over the whole screen, `crate::planes`) and its colour
/// space.
#[repr(C)]
pub(crate) struct Plane {
    token: u64,
    count: u32,
    resources: *const This,
    _source: *const u8,
    _placement: *const u8,
    colour_space: u32,
    _rest: [u32; 7],
}
const _: () = assert!(std::mem::size_of::<Plane>() == 72);
/// The colour space a plane in HDR10 has: PQ over BT.2020
/// (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
const HDR10_COLOUR_SPACE: u32 = 12;
/// Submission tagged with the frame it belongs to `(count, lists, frame
/// token, flags)`; frames are paced elsewhere, so it runs as a plain one.
extern "system" fn execute_x(this: This, count: u32, lists: *const This, _token: u64, _flags: u32) {
    execute(this, count, lists);
}
/// Signal with sync settings for the top and bottom of the pipe; our
/// submissions are complete when they return, so it signals at once.
extern "system" fn signal2_x(
    this: This,
    fence: This,
    value: u64,
    _bottom: *const u8,
    _top: *const u8,
) -> HRESULT {
    signal(this, fence, value)
}
/// Markers and events only matter to profilers.
extern "system" fn marker(_: This) {}
extern "system" fn signal(this: This, fence: This, value: u64) -> HRESULT {
    if fence.is_null() {
        return E_INVALIDARG;
    }
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Signal);
    let _timed = crate::framewaits::call(crate::framewaits::Call::Signal);
    crate::framewaits::signalled(fence as usize, value);
    // `LARP_EXEC_BATCH`: a Signal on the batch's queue goes into the batch, behind its lists; on another queue it
    // sends the batch first.
    if batch_signal(this, fence, value) {
        return S_OK;
    }
    // `crate::behind`: behind what the line holds.
    if crate::behind::on() && !crate::behind::on_line() {
        crate::behind::signal(this as usize, crate::fence::FenceRef::retain(fence), value);
        return S_OK;
    }
    signal_done(this, fence, value, || crate::fence::FenceRef::retain(fence))
}
/// A queue's Signal, done: `held` gives the fence's hold a queue that holds the signal keeps.
fn signal_done(this: This, fence: This, value: u64, held: impl FnOnce() -> crate::fence::FenceRef) -> HRESULT {
    // A queue that waits signals after what it holds.
    if hold(this, || Held::Signal(held(), value)) {
        return S_OK;
    }
    // Behind the submissions sent to the card and not waited for: the
    // fence is set when they are settled.
    if crate::host::late_signal(fence, value) {
        return S_OK;
    }
    let _ = this;
    crate::fence::signal(fence, value)
}
/// A queue's Signal, done by the line's thread (`crate::behind`) or for a batch sent
/// (`LARP_EXEC_BATCH`), the fence held since the title's call.
pub(crate) fn line_signal(this: This, fence: crate::fence::FenceRef, value: u64) {
    let at = fence.as_this();
    let _ = signal_done(this, at, value, move || fence);
}
/// From here on the queue runs nothing it is given until `fence` reaches
/// `value`: how the console orders work between queues (the title's
/// compute queue waits for the depth the graphics queue draws). Our
/// submissions run when they are made, so a wait for a value already
/// reached is nothing; otherwise what the queue is given next is held
/// ([`Held`]) until a signal or a list's bottom-of-pipe write gets the
/// fence there.
extern "system" fn wait(this: This, fence: This, value: u64) -> HRESULT {
    if fence.is_null() {
        return E_INVALIDARG;
    }
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Wait);
    let _timed = crate::framewaits::call(crate::framewaits::Call::Wait);
    batch_flush(F_WAIT);
    // `crate::behind`: behind what the line holds.
    if !this.is_null() && crate::behind::on() && !crate::behind::on_line() {
        crate::behind::wait(this as usize, crate::fence::FenceRef::retain(fence), value);
        return S_OK;
    }
    wait_done(this, fence, value, || crate::fence::FenceRef::retain(fence));
    S_OK
}
/// A queue's Wait, done by the line's thread (`crate::behind`), the fence held since the title's
/// call.
pub(crate) fn line_wait(this: This, fence: crate::fence::FenceRef, value: u64) {
    let at = fence.as_this();
    wait_done(this, at, value, move || fence);
}
/// A queue's Wait, done: `held` gives the fence's hold a queue that stands at it keeps.
fn wait_done(this: This, fence: This, value: u64, held_ref: impl FnOnce() -> crate::fence::FenceRef) {
    if !this.is_null() {
        let now = crate::fence::value(fence);
        // Whether the title uses this at all (the first calls).
        {
            static CALLS: AtomicU64 = AtomicU64::new(0);
            if CALLS.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::debug!(kind = queue(this).kind, now, value, "queues: a queue is told to wait for a fence");
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::capture::op(this as usize, || format!("WAIT queue kind {} for fence {fence:?} value {value} (now {now})", queue(this).kind));
        let behind = {
            let mut held = lock(&queue(this).held);
            let behind = !held.is_empty() || now < value;
            if behind {
                held.push(Held::Wait(held_ref(), value));
            }
            behind
        };
        if behind {
            static SEEN: AtomicU64 = AtomicU64::new(0);
            if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::debug!(
                    kind = queue(this).kind,
                    now,
                    value,
                    "queues: a queue waits for a fence not reached yet"
                );
            }
        }
        if behind {
            {
                let mut waiting = lock(&WAITING);
                if !waiting.contains(&(this as usize)) {
                    waiting.push(this as usize);
                }
            }
            // The fence may have got there meanwhile.
            release_held(false, Releaser::Queue);
        }
    }
    let _ = (this, value);
}
/// Ticks per second of GPU timestamps (see [`Written::GpuTimestamp`]).
extern "system" fn timestamp_frequency(_: This, out: *mut u64) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(TIMESTAMP_FREQUENCY) };
    S_OK
}
const TIMESTAMP_FREQUENCY: u64 = 100_000_000;

/// What a list's bottom-of-pipe write stores when the list has run.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Written {
    Value(u64),
    /// The GPU clock: [`TIMESTAMP_FREQUENCY`] ticks per second since the
    /// process started (our GPU work is done on the CPU's timeline).
    GpuTimestamp,
    /// The CPU's performance counter.
    SystemTimestamp,
    /// The qword at this address of a mapped host buffer the list keeps,
    /// as the list's work left it (a host structure's compacted size).
    Mapped(usize),
    /// The answer of a title query at this address (`crate::query`), as
    /// the lists that counted it left it.
    Answer(usize),
    /// Into the layer's own memory, not the title's (`crate::query`'s
    /// answers): this value.
    Own(u64),
    /// Into the layer's own memory: the qword there plus the one at this
    /// address of a mapped host buffer the list keeps (a host query's
    /// count).
    Add(usize),
}

impl Written {
    /// Stores the low `bytes` (4 or 8) of the value at `at`.
    pub(crate) fn write(self, at: *mut u8, bytes: usize) {
        // The layer's own words: an aligned qword held while the list that
        // writes it is.
        let own = || {
            // SAFETY: as above.
            unsafe { &*at.cast::<std::sync::atomic::AtomicU64>() }
        };
        match self {
            Written::Own(v) => {
                own().store(v, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            Written::Add(from) => {
                // SAFETY: a qword of a mapping the list keeps.
                let n = unsafe { std::ptr::read_volatile(from as *const u64) };
                own().fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            _ => {}
        }
        let value = match self {
            Written::Value(v) => v,
            Written::GpuTimestamp => {
                static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
                (elapsed.as_nanos() / (1_000_000_000 / u128::from(TIMESTAMP_FREQUENCY))) as u64
            }
            Written::SystemTimestamp => system_timestamp(),
            // SAFETY: a mapped buffer the list keeps until its reset.
            Written::Mapped(from) => unsafe { std::ptr::read_volatile(from as *const u64) },
            Written::Answer(from) => crate::query::landed(from),
            Written::Own(_) | Written::Add(_) => return,
        };
        // SAFETY: the title names writable GPU memory (unified with ours).
        unsafe {
            if bytes == 4 {
                at.cast::<u32>().write_unaligned(value as u32);
            } else {
                at.cast::<u64>().write_unaligned(value);
            }
        }
        // Into a live piece's system copy: the piece does not see it
        // (counted).
        #[cfg(feature = "diagnostics")]
        crate::pieces::ours(at as usize, bytes, crate::pieces::Ours::BottomOfPipe);
        // Into the heap fed in the card's memory: likewise.
        crate::heapfeed::layer_wrote(at as usize, bytes);
    }
}

fn system_timestamp() -> u64 {
    let mut count = 0;
    // SAFETY: a valid out pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count) };
    count as u64
}

/// Frames presented so far.
static FRAMES: AtomicU64 = AtomicU64::new(0);

/// What runs after each present, on the presenting thread, once the host's
/// Present has returned (`larp-hle` gameinput: the time from a change of
/// pad state to the presents after it).
static ON_PRESENT: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Sets what runs after each present.
pub fn on_present(hook: fn()) {
    let _ = ON_PRESENT.set(hook);
}

/// Frames presented so far ([`FRAMES`]).
pub(crate) fn presented() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

/// The plane the others are laid over: the first in the HDR10 colour space
/// that has a resource, else the first plane.
///
/// Under its HDR output mode with an interface plane of its own (which a
/// custom output size brings, through the legacy 4K interface flag), the
/// title gives the interface first (sRGB, 8 bits) and its scene second
/// (HDR10, 10 bits), and the console's display lays the interface over the
/// scene. Taken as the base, the interface would set the swap chain's
/// format (8 bits, so HDR10 never on) and the opaque scene would cover it.
/// Otherwise (SDR, where the scene comes first, or a first plane in the
/// HDR10 colour space) the first plane stays the base.
fn base_plane(planes: &[Plane]) -> usize {
    planes
        .iter()
        .position(|plane| {
            plane.colour_space == HDR10_COLOUR_SPACE
                && plane.count > 0
                && !plane.resources.is_null()
        })
        .unwrap_or(0)
}

/// Shows the planes' first resources in our window, the others laid over
/// the base plane ([`base_plane`], `crate::planes`).
///
/// shortcut: every plane whole over the whole window, whatever part and
/// placement its parameters give; the sources expected in the common
/// state.
extern "system" fn present(
    _: This,
    planes: u32,
    plane_parameters: *const Plane,
    _parameters: *const u8,
) -> HRESULT {
    larp_tracy::title_thread_name("title: presents");
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Present);
    let _timed = crate::framewaits::call(crate::framewaits::Call::Present);
    // `LARP_OVERLAY_OURS=1`: its panel's render line of the frame.
    if crate::overlay::ours::on() {
        crate::overlay::ours::render_presented();
    }
    batch_flush(F_PRESENT);
    #[cfg(feature = "diagnostics")]
    crate::copystat::present_begins();
    #[cfg(feature = "diagnostics")]
    crate::passrec::present_begins();
    // `crate::behind`: the present goes into the line behind the frame's submissions, with the
    // host copies of its planes held (the title may release the resources when this returns),
    // and this thread stands for the line's bound. The pass over the heap's buffer views for
    // the frame that begins is asked for at the title's call.
    if crate::behind::on() {
        let all: &[Plane] = if planes > 0 && !plane_parameters.is_null() {
            // SAFETY: the title passes `planes` plane descriptions.
            unsafe { std::slice::from_raw_parts(plane_parameters, planes as usize) }
        } else {
            &[]
        };
        let base = base_plane(all);
        let mut texture = None;
        let mut over = Vec::new();
        if let Some(plane) = all.get(base)
            && plane.count > 0
            && !plane.resources.is_null()
        {
            // SAFETY: the plane lists `count` resources.
            texture = crate::resource::host_side(unsafe { *plane.resources }).map(|made| made.0);
            if texture.is_some() {
                over = all
                    .iter()
                    .enumerate()
                    .filter(|&(i, plane)| i != base && plane.count > 0 && !plane.resources.is_null())
                    // SAFETY: each plane lists `count` resources.
                    .filter_map(|(_, plane)| crate::resource::host_copy(unsafe { *plane.resources }))
                    .collect();
            }
        }
        crate::heapahead::kick();
        crate::behind::present(texture, over);
        return S_OK;
    }
    // The present is sent ahead too: what waits for a value a flight will
    // write runs behind that flight, and nothing is settled here; what a
    // queue holds runs in its own order before anything is forced. Both the
    // normal pass and the forced pass execute under one `RELEASING` guard.
    //
    // shortcut: what a queue still holds at a present runs now, whatever
    // its fence or memory value: a wait is not kept across frames.
    //
    // On the console the queue that stands at a wait stays there, and the
    // present, posted behind it on the same queue, waits with it. The one
    // wait the title leaves to time is its CPU gate:
    // the frame's
    // graphics lists wait on the GPU for the gate word, which a write-back
    // job stores, and nothing on the title's CPU waits for that job before
    // the present of the same frame is posted. So only time orders the
    // gate's store before the present; on the console the present simply
    // runs once the queue has passed the gate. Serving that faithfully
    // means a present held in the queue behind the wait and made by another
    // thread once the queue reaches it. The layer instead runs, at the
    // present, everything a queue still holds, the wait passed unmet. A
    // run's log shows when it happens: "a wait for a memory value was not
    // met at a present" (each wait passed so, the first 16) and "a queue
    // still held a submission at a present" (once).
    release_held_at_present(crate::host::late());
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    // (`LARP_GPU_UNTILE_SW4KB=1`.)
    if frame.is_power_of_two() && crate::untile_sw4kb::enabled() {
        crate::untile_sw4kb::log_counts();
    }
    if cfg!(feature = "diagnostics") && frame.is_power_of_two() {
        let (draws, dispatches) = crate::list::take_counts();
        let (drawn, dispatched) = {
            static DRAWN: AtomicU64 = AtomicU64::new(0);
            static DISPATCHED: AtomicU64 = AtomicU64::new(0);
            let since = |last: &AtomicU64, now: u64| now - last.swap(now, Ordering::Relaxed);
            (
                since(&DRAWN, crate::draw::drawn()),
                since(&DISPATCHED, crate::draw::dispatched()),
            )
        };
        tracing::debug!(
            frame,
            draws,
            drawn,
            dispatches,
            dispatched,
            "present: draws and dispatches since the last line, and those run on the host"
        );
        if frame >= 256 {
            let (hits, misses) = crate::shader_cache::counts();
            tracing::debug!(hits, misses, "shaders: from the cache and translated so far");
        }
    }
    crate::capture::frame_drew(frame, crate::draw::drawn());
    #[cfg(feature = "diagnostics")]
    if crate::capture::listed(frame) {
        crate::capture::dump_targets(frame);
    }
    let all: &[Plane] = if planes > 0 && !plane_parameters.is_null() {
        // SAFETY: the title passes `planes` plane descriptions.
        unsafe { std::slice::from_raw_parts(plane_parameters, planes as usize) }
    } else {
        &[]
    };
    let base = base_plane(all);
    if base != 0 {
        static ONCE: AtomicBool = AtomicBool::new(false);
        if !ONCE.swap(true, Ordering::Relaxed) {
            tracing::info!(
                base,
                planes,
                "present: the plane in the HDR10 colour space is the base, the others are laid over it (said once)"
            );
        }
    }
    if let Some(plane) = all.get(base)
        && plane.count > 0
        && !plane.resources.is_null()
        // SAFETY: the plane lists `count` resources.
        && let resource = unsafe { *plane.resources }
        && let Some((texture, _)) = crate::resource::host_side(resource)
        && let Some(host) = crate::host::host()
    {
        #[cfg(feature = "diagnostics")]
        if crate::capture::listed(frame) {
            tracing::debug!(frame, resource = ?resource, layouts = ?texture.layouts(), "present: a captured frame's picture");
        }
        // The planes other than the base, in their order, each by its first
        // resource.
        let over: Vec<_> = all
            .iter()
            .enumerate()
            .filter(|&(i, plane)| i != base && plane.count > 0 && !plane.resources.is_null())
            // SAFETY: each plane lists `count` resources.
            .filter_map(|(_, plane)| crate::resource::host_copy(unsafe { *plane.resources }))
            .collect();
        let reflex = crate::reflex::present_begin();
        let shown = host.present(&texture, &over, frame);
        crate::reflex::present_end(reflex);
        #[cfg(feature = "diagnostics")]
        blinks(frame, resource, shown);
        #[cfg(not(feature = "diagnostics"))]
        let _ = shown;
    }
    // Kick next frame's ahead-of-frame view-heap pass AFTER `host.present()` so
    // `larp-heap-ahead` never competes with Present / DLSS FG evaluation or
    // `Shown::Generated(0)` submission, while still running ahead of the next
    // frame's first `ExecuteCommandLists`.
    crate::heapahead::kick();
    // Diagnostics: the pass recorder's frame, triggers and saves.
    #[cfg(feature = "diagnostics")]
    crate::passrec::presented(frame);
    if let Some(hook) = ON_PRESENT.get() {
        hook();
    }
    // The profiler's frame: from present to present.
    larp_tracy::frame_mark();
    S_OK
}
/// `crate::behind`: on the line's thread: what [`present`] does from its look at the
/// queues on, with the planes' host copies found at the title's call.
pub(crate) fn line_present(
    texture: Option<std::sync::Arc<crate::resource::HostTexture>>,
    over: Vec<std::sync::Arc<crate::resource::HostTexture>>,
) {
    release_held_at_present(crate::host::late());
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    crate::capture::frame_drew(frame, crate::draw::drawn());
    if let Some(texture) = texture
        && let Some(host) = crate::host::host()
    {
        let reflex = crate::reflex::present_begin();
        let _ = host.present(&texture, &over, frame);
        crate::reflex::present_end(reflex);
    }
    if let Some(hook) = ON_PRESENT.get() {
        hook();
    }
    larp_tracy::frame_mark();
}
/// Diagnostics: logs a presented frame that is black after one that was
/// not, with what was presented and how many draws ran since.
#[cfg(feature = "diagnostics")]
fn blinks(frame: u64, resource: This, shown: Option<bool>) {
    static LAST: std::sync::Mutex<(bool, u64, u64)> = std::sync::Mutex::new((false, 0, 0));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let drawn = crate::draw::drawn();
    let black = shown.unwrap_or(false);
    let draws = crate::draw::take_frame();
    if black && !last.0 {
        last.2 += 1;
        tracing::debug!(
            frame,
            resource = ?resource,
            draws = drawn - last.1,
            copied = shown.is_some(),
            black_frames = last.2,
            levels = ?crate::capture::recent_levels(),
            "present: a black frame after a frame that was not"
        );
        for d in draws {
            tracing::trace!("present: black frame {frame}, draw: {d}");
        }
        AFTER.store(frame + 6, Ordering::Relaxed);
    }
    // Six frames on: the levels around it (a fade or a single drop).
    static AFTER: AtomicU64 = AtomicU64::new(0);
    if AFTER.load(Ordering::Relaxed) == frame {
        tracing::debug!(frame, levels = ?crate::capture::recent_levels(), "present: levels six frames after the black frame");
    }
    *last = (black, drawn, last.2);
}

/// Suspend (0xb8 in newer queues): the title calls it on its way to being
/// suspended (window closed, `larp_hle::modules::lifecycle`), at
/// title+0x24900a5. It got `E_NOTIMPL` from the missing slot, logged as a
/// warning on every exit. The submissions sent to the card are settled so
/// the queue is idle, as a suspended one is; arguments are not read.
extern "system" fn suspend(_: This) -> HRESULT {
    crate::host::settle_for_suspend();
    S_OK
}

/// Resume (0xc0 in newer queues): nothing was stopped by [`suspend`], so
/// the queue takes work again at once.
extern "system" fn resume(_: This) -> HRESULT {
    S_OK
}

extern "system" fn desc(this: This, out: *mut QueueDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(queue(this).desc) };
    }
}

/// The queue methods by their slot in older titles' queues (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, queue 26 (12 as on PC,
/// then console ones).
const METHODS: [(usize, *const ()); 16] = [
    (0, query as *const ()),
    (2, release as *const ()),
    (7, object::parent_device as *const ()), // 0x38
    (10, execute as *const ()),              // 0x50
    (11, marker as *const ()),               // 0x58 set marker
    (12, marker as *const ()),               // 0x60 begin event
    (13, marker as *const ()),               // 0x68 end event
    (14, signal as *const ()),               // 0x70
    (15, wait as *const ()),                 // 0x78
    (16, timestamp_frequency as *const ()),  // 0x80
    (21, suspend as *const ()),              // 0xa8 (newer 0xb8)
    (22, resume as *const ()),               // 0xb0 (newer 0xc0)
    (26, desc as *const ()),                 // 0xd0
    // 29 (0xe8) `CopyPageMappingsBatchX`: the title's streaming pager calls
    // it, and it does not run (`crate::pager`); a call is said by the
    // slot's report.
    (30, present as *const ()),              // 0xf0
    (33, execute_x as *const ()),            // 0x108
    (32, signal2_x as *const ()),            // 0x100
];

/// Newer titles' queues have two more methods before Signal, which moved
/// from 0x70 to 0x80: every slot from 0x70 on is two later (taken here as
/// starting exactly at 0x70, the methods before it kept in place).
/// Inferred from the title's calls: Signal 0x80 `(fence,
/// value)`, timestamp frequency 0x90 (title+0x24841a6), suspend and resume
/// 0xb8/0xc0, PresentX 0x100, the frame-token submission 0x118 `(count,
/// lists, token, flags)` (title+0x24821dd).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 14 { slot + 2 } else { slot }
}

/// The table has the newer queues' length, 38 methods (to 0x128): a call of
/// one we do not have is answered and said, not a jump past the table.
const fn queue_table(newer: bool) -> [*const (); 38] {
    let mut f = object::d3d12_object(object::missing_table::<QUEUE, 38>());
    let mut i = 0;
    while i < METHODS.len() {
        let (slot, method) = METHODS[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    f
}

static FUNCTIONS: Table<38> = Table(queue_table(false));
static NEWER_FUNCTIONS: Table<38> = Table(queue_table(true));

#[cfg(test)]
mod tests {
    use super::*;

    const SRGB: u32 = 0; // DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709

    fn plane(colour_space: u32, resource: &This) -> Plane {
        Plane {
            token: 0,
            count: 1,
            resources: resource,
            _source: std::ptr::null(),
            _placement: std::ptr::null(),
            colour_space,
            _rest: [0; 7],
        }
    }

    #[test]
    fn the_first_plane_is_the_base_in_sdr() {
        let resource: This = std::ptr::null();
        // The scene, then the interface: both sRGB.
        assert_eq!(
            base_plane(&[plane(SRGB, &resource), plane(SRGB, &resource)]),
            0
        );
        assert_eq!(base_plane(&[plane(SRGB, &resource)]), 0);
    }

    #[test]
    fn the_hdr10_scene_is_the_base_when_the_interface_comes_first() {
        let resource: This = std::ptr::null();
        let planes = [plane(SRGB, &resource), plane(HDR10_COLOUR_SPACE, &resource)];
        assert_eq!(base_plane(&planes), 1);
    }

    #[test]
    fn an_hdr10_scene_given_first_stays_the_base() {
        let resource: This = std::ptr::null();
        let planes = [plane(HDR10_COLOUR_SPACE, &resource), plane(SRGB, &resource)];
        assert_eq!(base_plane(&planes), 0);
        assert_eq!(base_plane(&[plane(HDR10_COLOUR_SPACE, &resource)]), 0);
    }

    #[test]
    fn an_hdr10_plane_without_a_resource_is_not_the_base() {
        let resource: This = std::ptr::null();
        let mut empty = plane(HDR10_COLOUR_SPACE, &resource);
        empty.count = 0;
        assert_eq!(base_plane(&[plane(SRGB, &resource), empty]), 0);
        let mut unlisted = plane(HDR10_COLOUR_SPACE, &resource);
        unlisted.resources = std::ptr::null();
        assert_eq!(base_plane(&[plane(SRGB, &resource), unlisted]), 0);
    }

    #[test]
    fn no_plane_gives_the_first() {
        assert_eq!(base_plane(&[]), 0);
    }

    /// Suspend and resume answer where the title calls them in newer
    /// queues (0xb8, 0xc0), and are a success.
    #[test]
    fn suspend_and_resume_are_in_the_newer_table() {
        let newer = queue_table(true);
        assert_eq!(newer[0xb8 / 8], suspend as *const ());
        assert_eq!(newer[0xc0 / 8], resume as *const ());
        assert_eq!(resume(std::ptr::null_mut()), S_OK);
    }

    fn watch_until_hit(
        flips_after: std::time::Duration,
        nap: std::time::Duration,
    ) -> (Watched, std::time::Duration, u32) {
        let start = std::time::Instant::now();
        let hits = std::cell::Cell::new(0u32);
        let watched = watch_stand(
            || start.elapsed() >= flips_after,
            || hits.get() == 0,
            || hits.set(hits.get() + 1),
            SPIN_BUDGET,
            nap,
        );
        (watched, start.elapsed(), hits.get())
    }

    #[test]
    fn fast_value_watch_sees_a_value_stored_within_the_spin_budget_without_sleeping() {
        let (watched, took, hits) = watch_until_hit(
            std::time::Duration::from_micros(30),
            std::time::Duration::from_millis(50),
        );
        assert_eq!(hits, 1);
        assert!(took < std::time::Duration::from_millis(5), "took {took:?}");
        assert!(watched.spin_hits >= 1, "{watched:?}");
        assert_eq!(watched.sleep_hits, 0, "{watched:?}");
        assert!((20..5000).contains(&watched.wait_us), "{watched:?}");
    }

    #[test]
    fn fast_value_watch_falls_back_to_sleeping_once_the_spin_budget_is_spent() {
        let (watched, took, hits) = watch_until_hit(std::time::Duration::from_millis(3), VALUE_WATCH);
        assert_eq!(hits, 1);
        assert!(took >= std::time::Duration::from_millis(3), "took {took:?}");
        assert_eq!(watched.spin_hits, 0, "{watched:?}");
        assert_eq!(watched.sleep_hits, 1, "{watched:?}");
        assert!(watched.wait_us >= 2900, "{watched:?}");
    }

    #[test]
    fn fast_value_watch_naps_between_looks_that_stay_met() {
        let nap = std::time::Duration::from_millis(5);
        let start = std::time::Instant::now();
        let hits = std::cell::Cell::new(0u32);
        let watched = watch_stand(
            || true,
            || hits.get() < 3,
            || hits.set(hits.get() + 1),
            SPIN_BUDGET,
            nap,
        );
        let took = start.elapsed();
        assert_eq!(hits.get(), 3);
        assert!(took >= nap * 2, "took {took:?}");
        assert_eq!(watched.spin_hits + watched.sleep_hits, 3, "{watched:?}");
    }

    #[test]
    fn fast_value_watch_spins_at_most_one_budget_a_wake_across_hits() {
        let budget = std::time::Duration::from_millis(50);
        let looks = std::cell::Cell::new(0usize);
        let hits = std::cell::Cell::new(0u32);
        let met = || {
            let look = looks.get();
            looks.set(look + 1);
            if look == 1 {
                let burning = std::time::Instant::now();
                while burning.elapsed() <= budget + std::time::Duration::from_millis(10) {
                    std::hint::spin_loop();
                }
            }
            look % 2 == 0
        };
        let watched = watch_stand(
            met,
            || hits.get() < 3,
            || hits.set(hits.get() + 1),
            budget,
            std::time::Duration::from_millis(1),
        );
        assert_eq!(looks.get(), 5, "met, unmet, met, unmet, met in one wake");
        assert_eq!(
            (watched.spin_hits, watched.sleep_hits),
            (1, 2),
            "an unmet look after a hit spends what is left of the wake's budget, never a new one: {watched:?}"
        );
    }

    #[test]
    fn fast_value_watch_stops_when_no_queue_stands() {
        let looks = std::cell::Cell::new(0u32);
        let watched = watch_stand(
            || {
                looks.set(looks.get() + 1);
                false
            },
            || looks.get() < 10,
            || unreachable!(),
            SPIN_BUDGET,
            VALUE_WATCH,
        );
        assert_eq!(looks.get(), 10);
        assert_eq!(watched, Watched::default());
    }

    #[test]
    fn value_watch_stays_off_unless_asked_for() {
        if std::env::var_os(crate::perf_flags::FAST_VALUE_WATCH).is_none() {
            assert!(!crate::perf_flags::fast_value_watch());
        }
        assert!(crate::perf_flags::with_forced(
            crate::perf_flags::FAST_VALUE_WATCH,
            true,
            crate::perf_flags::fast_value_watch
        ));
    }
}
