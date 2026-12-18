//! The title's queue calls done by a thread of ours, in the title's order
//! (`LARP_BEHIND=1`, off by default; needs submissions sent ahead,
//! `crate::host::late`).
//!
//! Why: with the lists' translation off the recording threads
//! (`crate::defer`) the title's frame from its second
//! ExecuteCommandLists on is its submit thread inside our execute, most
//! of it preparing and sending the submission, which the title
//! does nothing with. It only has to be done before the lists run, in order.
//! Larp's queues keep their own holding of waits
//! (`crate::queue`'s `Held`), which the line's thread feeds exactly as the
//! title's thread did.
//!
//! What goes into the line, each as the title calls it, first in first out
//! whatever queue it is called on: a submission (the lists' host sides taken
//! from the title's lists at the call, `crate::list::detach`, as every
//! flight's are), a queue's Signal, a queue's Wait, a present (the host
//! copies of its planes held). The line's thread does to each what the
//! title's thread did at the call (`crate::queue`'s `line_*`). So a queue's
//! own order, the order between queues, the waits a queue stands at and the
//! forcing of what queues hold at a present are as without the switch; only
//! the thread and the moment differ.
//!
//! What the title may do between its call and the line's work, and why that
//! is all right (the rules, checked against larp):
//!
//! - Reset or release the lists and their allocators: the host lists, the
//!   upload memory and the draw states were taken out of them at the call.
//! - Write upload memory, descriptors and constants for later lists: what
//!   submitted lists read is the card's to read until a fence behind them
//!   is reached, on the console as here, and no fence behind them is
//!   reached before they have run: the queue's Signal is in the line behind
//!   them, and the fence is set when their flight lands, as before.
//! - Signal, wait, present: in the line behind them.
//! - Signal a fence itself, or store a value a queue stands at with the
//!   CPU: at once, as before (`crate::fence::signal`, the value watcher).
//! - Block on a fence with no event, or release a queue: the line is
//!   drained first ([`drain`]).
//! - Release a texture, a buffer, a view: what is retired waits for the
//!   submissions in the line too ([`queued`], `crate::host::retire`).
//!
//! What tells the title that work is done stays behind the real submission:
//! fence values and bottom-of-pipe writes are told when the card has run
//! the flight, later than the title's call by more than before, never
//! earlier.
//!
//! The line is bounded: a present returns when at most
//! `LARP_BEHIND_FRAMES` (1) presents are in the line or being done, so the
//! title runs at most that many frames ahead of what is sent; a submission
//! returns when at most `LARP_BEHIND_DEPTH` (64) are in it.
//!
//! Not handled: frame generation (`crate::dlssfg::submitted` is told at the
//! title's call, the present that takes it is the line's, a frame later at
//! the most); a fence the title releases while its Signal is in the line
//! (as with a Signal a queue holds).
//!
//! Locks: [`LINE`] guards the entries and the counts of what is in the line
//! or being done. It is never held while an entry is done, and no other
//! lock is taken under it, so the title's threads wait on it only for a
//! push or a look. One thread takes entries out, so nothing is done twice
//! or out of order.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::object::This;
use crate::resource::HostTexture;

/// One call of the title's in the line.
pub(crate) enum Job {
    /// ExecuteCommandLists on a queue: the lists before the first that waits
    /// for a memory value (their host sides and the order they run in), and
    /// the rest part by part.
    Submit {
        queue: usize,
        head: Option<(Vec<crate::list::Detached>, Vec<usize>)>,
        parts: crate::list::Parts,
        called: Instant,
    },
    /// A queue's Signal of a fence (held from the title's call: `crate::fence::FenceRef`).
    Signal { queue: usize, fence: crate::fence::FenceRef, value: u64, called: Instant },
    /// A queue's Wait for a fence (held likewise).
    Wait { queue: usize, fence: crate::fence::FenceRef, value: u64 },
    /// A present: the first plane's host copy and those laid over it.
    Present { texture: Option<Arc<HostTexture>>, over: Vec<Arc<HostTexture>>, called: Instant },
}

// SAFETY: D3D12 objects are free-threaded; a job is touched by the thread
// that puts it in the line and then, once it is taken out, by the line's
// thread alone (the flights it becomes are handed to other threads the same
// way, `crate::host`'s line of flights).
unsafe impl Send for Job {}

impl Job {
    fn kind(&self) -> u8 {
        match self {
            Job::Submit { .. } => 1,
            Job::Signal { .. } => 2,
            Job::Wait { .. } => 3,
            Job::Present { .. } => 4,
        }
    }

    /// What [`queued`] counts for it: a submission may become a flight for
    /// its head and one for each part, a present one for its copy; twice
    /// that, since the layer's own submissions take numbers between them.
    fn weight(&self) -> u64 {
        match self {
            Job::Submit { parts, .. } => 2 * (1 + parts.len() as u64),
            Job::Present { .. } => 4,
            _ => 0,
        }
    }
}

const KINDS: [&str; 5] = ["nothing", "a submission", "a signal", "a wait", "a present"];

struct Line {
    items: VecDeque<Job>,
    /// An entry taken out is being done.
    running: bool,
    /// Presents and submissions in the line or being done.
    presents: usize,
    runs: usize,
}

static LINE: Mutex<Line> = Mutex::new(Line { items: VecDeque::new(), running: false, presents: 0, runs: 0 });
/// Something was put in the line.
static WORK: Condvar = Condvar::new();
/// An entry was done.
static MOVED: Condvar = Condvar::new();

/// The sum of [`Job::weight`] of what is in the line or being done.
static QUEUED: AtomicU64 = AtomicU64::new(0);
/// Entries put in the line and entries done, since the start (the watchdog).
static PUSHED: AtomicU64 = AtomicU64::new(0);
static DONE: AtomicU64 = AtomicU64::new(0);
/// What the line's thread is doing ([`Job::kind`]; 0: nothing).
static NOW: AtomicU8 = AtomicU8::new(0);

/// Since the last report.
static STATS: [AtomicU64; 24] = [const { AtomicU64::new(0) }; 24];
const SUBMITS: usize = 0;
const PRESENTS: usize = 1;
const SIGNALS: usize = 2;
const WAITS: usize = 3;
/// Entries found in the line or being done at a push: their sum and the most.
const DEPTH: usize = 4;
const DEEPEST: usize = 5;
/// Microseconds the title's threads waited for room at a submission, and the longest.
const ROOM: usize = 6;
const ROOM_MOST: usize = 7;
/// Microseconds the title's thread waited at its present for the bound, and the longest.
const AT_PRESENT: usize = 8;
const AT_PRESENT_MOST: usize = 9;
const DRAINS: usize = 10;
const DRAINING: usize = 11;
/// Microseconds the line's thread worked, by kind 1..4.
const BUSY: usize = 12;
/// From the title's call to the line's thread beginning it: submissions, signals, presents (sum, the longest).
const SUBMIT_LAG: usize = 16;
const SIGNAL_LAG: usize = 18;
const PRESENT_LAG: usize = 20;
/// Signals the line's thread has done.
const SIGNALS_DONE: usize = 22;
/// Times the watchdog found the line not moving for a second.
const STALLS: usize = 23;

fn add(i: usize, n: u64) {
    STATS[i].fetch_add(n, Relaxed);
}

fn lag(i: usize, called: Instant) {
    let us = called.elapsed().as_micros() as u64;
    STATS[i].fetch_add(us, Relaxed);
    STATS[i + 1].fetch_max(us, Relaxed);
}

fn line() -> MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(|e| e.into_inner())
}

fn number(name: &str, default: usize) -> usize {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(default)
}

/// How many presents may be in the line or being done when a present
/// returns (`LARP_BEHIND_FRAMES`; 1: the frame before is sent, this one may
/// not be; 0: both are, the title runs nothing ahead).
fn frames_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| number("LARP_BEHIND_FRAMES", 1).min(4))
}

/// How many submissions may be in the line or being done when a submission
/// returns (`LARP_BEHIND_DEPTH`; 64: about two frames of the title's).
fn runs_most() -> usize {
    static MOST: OnceLock<usize> = OnceLock::new();
    *MOST.get_or_init(|| number("LARP_BEHIND_DEPTH", 64).max(1))
}

thread_local! {
    /// This is the line's thread.
    static OURS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread is the line's.
pub(crate) fn on_line() -> bool {
    OURS.get()
}

/// Whether the title's queue calls go through the line (`LARP_BEHIND=1`).
#[inline]
pub(crate) fn on() -> bool {
    // (Once: the first asker starts the line's thread.)
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_BEHIND").is_ok_and(|v| v.trim() == "1") && started())
}

/// Starts the line's thread and its watchdog: whether there is a line.
fn started() -> bool {
    if !crate::host::late() {
        tracing::warn!("LARP_BEHIND=1 needs submissions sent ahead (not with LARP_GPU_TIMING): the title's threads submit as before");
        return false;
    }
    let worker = || {
        crate::host::frame_thread();
        // `LARP_BEHIND_PRIORITY=1` (off by default): the line's thread above normal priority.
        // Everything sent waits for this one thread; raising more than the thread waited for can cost frame time.
        if std::env::var("LARP_BEHIND_PRIORITY").is_ok_and(|v| v.trim() == "1") {
            // (Handles as `isize`; `crate::bufahead` declares these with pointers.)
            #[allow(clashing_extern_declarations)]
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetCurrentThread() -> isize;
                fn SetThreadPriority(thread: isize, priority: i32) -> i32;
            }
            // SAFETY: this thread's own priority (THREAD_PRIORITY_ABOVE_NORMAL).
            if unsafe { SetThreadPriority(GetCurrentThread(), 1) } == 0 {
                tracing::warn!("LARP_BEHIND_PRIORITY=1: the line's thread could not be raised");
            }
        }
        OURS.set(true);
        let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(serve));
        if ended.is_err() {
            // Nothing would ever be sent again, and the title's thread would
            // stand at its next present for good.
            crate::host::fail(format_args!("the thread that does the title's queue calls behind them panicked"));
        }
    };
    if let Err(e) = std::thread::Builder::new().name("larp-behind".into()).spawn(worker) {
        tracing::warn!(error = %e, "LARP_BEHIND=1: no thread for the line: the title's threads submit as before");
        return false;
    }
    if let Err(e) = std::thread::Builder::new().name("larp-behind-watch".into()).spawn(watch) {
        tracing::warn!(error = %e, "LARP_BEHIND=1: no watchdog thread for the line");
    }
    tracing::info!(
        "the title's queue calls are done behind them by a thread of ours (LARP_BEHIND=1): the title may be {} presents and {} submissions ahead (LARP_BEHIND_FRAMES, LARP_BEHIND_DEPTH)",
        frames_most(),
        runs_most()
    );
    true
}

/// The line's thread: each entry in the order it was put in.
fn serve() {
    loop {
        let job = {
            let mut line = line();
            loop {
                if let Some(job) = line.items.pop_front() {
                    line.running = true;
                    break job;
                }
                line = WORK.wait(line).unwrap_or_else(|e| e.into_inner());
            }
        };
        let (kind, weight) = (job.kind(), job.weight());
        NOW.store(kind, Relaxed);
        let began = Instant::now();
        match job {
            Job::Submit { queue, head, parts, called } => {
                lag(SUBMIT_LAG, called);
                crate::queue::line_submit(queue as This, head, parts);
            }
            Job::Signal { queue, fence, value, called } => {
                lag(SIGNAL_LAG, called);
                crate::queue::line_signal(queue as This, fence, value);
                add(SIGNALS_DONE, 1);
            }
            Job::Wait { queue, fence, value } => crate::queue::line_wait(queue as This, fence, value),
            Job::Present { texture, over, called } => {
                lag(PRESENT_LAG, called);
                crate::queue::line_present(texture, over);
            }
        }
        add(BUSY + kind as usize - 1, began.elapsed().as_micros() as u64);
        NOW.store(0, Relaxed);
        {
            let mut line = line();
            line.running = false;
            line.presents -= usize::from(kind == 4);
            line.runs -= usize::from(kind == 1);
        }
        QUEUED.fetch_sub(weight, Relaxed);
        DONE.fetch_add(1, Relaxed);
        MOVED.notify_all();
    }
}

/// The watchdog: says so if the line holds something and nothing of it was
/// done for a second (then every five seconds while it stands).
fn watch() {
    let (mut done, mut since, mut said) = (0u64, Instant::now(), Duration::ZERO);
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let now = DONE.load(Relaxed);
        if now != done || PUSHED.load(Relaxed) == now {
            (done, since, said) = (now, Instant::now(), Duration::ZERO);
            continue;
        }
        let stood = since.elapsed();
        if stood >= Duration::from_secs(1) && stood >= said {
            said = stood + Duration::from_secs(5);
            add(STALLS, 1);
            let (entries, presents, runs, first) = match LINE.try_lock() {
                Ok(line) => (line.items.len(), line.presents, line.runs, line.items.front().map_or(0, Job::kind)),
                Err(_) => (usize::MAX, 0, 0, 0),
            };
            tracing::warn!(
                "the line behind the title's queue calls (LARP_BEHIND) has not moved for {:.1} s: its thread is at {}, {entries} entries wait (first {}), {presents} presents and {runs} submissions in it or being done, {} flights' worth queued",
                stood.as_secs_f64(),
                KINDS[NOW.load(Relaxed) as usize % KINDS.len()],
                KINDS[first as usize % KINDS.len()],
                QUEUED.load(Relaxed),
            );
        }
    }
}

/// What submissions the line holds count for `crate::host::retire`: an
/// object let go now waits for that many more submissions to finish than
/// are running.
pub(crate) fn queued() -> u64 {
    QUEUED.load(Relaxed)
}

fn push(job: Job) {
    let kind = job.kind();
    QUEUED.fetch_add(job.weight(), Relaxed);
    PUSHED.fetch_add(1, Relaxed);
    let depth = {
        let mut line = line();
        let depth = line.items.len() + usize::from(line.running);
        line.presents += usize::from(kind == 4);
        line.runs += usize::from(kind == 1);
        line.items.push_back(job);
        depth as u64
    };
    WORK.notify_one();
    add(DEPTH, depth);
    STATS[DEEPEST].fetch_max(depth + 1, Relaxed);
}

/// Waits on [`MOVED`] while `more` says so of the line; a second without a
/// move is the watchdog's to say.
fn wait_while(more: impl Fn(&Line) -> bool) -> Duration {
    let began = Instant::now();
    let mut line = line();
    while more(&line) {
        line = MOVED.wait_timeout(line, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
    }
    began.elapsed()
}

/// The title's ExecuteCommandLists on `queue`, its lists taken already.
pub(crate) fn submit(queue: usize, head: Option<(Vec<crate::list::Detached>, Vec<usize>)>, parts: crate::list::Parts) {
    add(SUBMITS, 1);
    push(Job::Submit { queue, head, parts, called: Instant::now() });
    let most = runs_most();
    let full = line().runs > most;
    if full {
        let us = wait_while(|line| line.runs > most).as_micros() as u64;
        add(ROOM, us);
        STATS[ROOM_MOST].fetch_max(us, Relaxed);
    }
}

/// The title's Signal on `queue`.
pub(crate) fn signal(queue: usize, fence: crate::fence::FenceRef, value: u64) {
    add(SIGNALS, 1);
    push(Job::Signal { queue, fence, value, called: Instant::now() });
}

/// The title's Wait on `queue`.
pub(crate) fn wait(queue: usize, fence: crate::fence::FenceRef, value: u64) {
    add(WAITS, 1);
    push(Job::Wait { queue, fence, value });
}

/// The title's present: into the line, and the title's thread stands until
/// at most [`frames_most`] presents are in the line or being done.
pub(crate) fn present(texture: Option<Arc<HostTexture>>, over: Vec<Arc<HostTexture>>) {
    add(PRESENTS, 1);
    push(Job::Present { texture, over, called: Instant::now() });
    let most = frames_most();
    let us = wait_while(|line| line.presents > most).as_micros() as u64;
    add(AT_PRESENT, us);
    STATS[AT_PRESENT_MOST].fetch_max(us, Relaxed);
}

/// Before something on a thread of the title's that has to see everything
/// submitted so far given to the host: the line is empty and its thread at
/// nothing. Not on the line's own thread, which is inside an entry.
pub(crate) fn drain() {
    if on_line() || !on() {
        return;
    }
    {
        let line = line();
        if line.items.is_empty() && !line.running {
            return;
        }
    }
    let us = wait_while(|line| !line.items.is_empty() || line.running).as_micros() as u64;
    add(DRAINS, 1);
    add(DRAINING, us);
}

/// With the frame line: over `frames` presents shown since the last.
pub(crate) fn report(frames: f64) {
    if !on() || frames <= 0.0 {
        return;
    }
    let v: Vec<f64> = STATS.iter().map(|a| a.swap(0, Relaxed) as f64).collect();
    let pushes = (v[SUBMITS] + v[PRESENTS] + v[SIGNALS] + v[WAITS]).max(1.0);
    let ms = |i: usize| v[i] / 1000.0;
    let per = |i: usize, n: f64| if n > 0.0 { v[i] / 1000.0 / n } else { 0.0 };
    tracing::info!(
        "larp-behind (LARP_BEHIND=1), a frame shown: {:.1} submissions, {:.2} presents, {:.1} signals called and {:.1} done, {:.1} waits put in the line; \
         entries ahead of a new one {:.1} on average, {:.0} at most; the title's threads stood: at the present for the bound {:.2} ms \
         (longest {:.1}), for room {:.2} ms (longest {:.1}), in {:.2} drains {:.2} ms; the line's thread worked {:.2} ms on submissions, \
         {:.2} on signals, {:.2} on waits, {:.2} on presents; from the title's call to the line's thread beginning it: a submission \
         {:.2} ms on average (longest {:.1}), a signal {:.2} (longest {:.1}), a present {:.2} (longest {:.1}); the line stood a second \
         or more {:.0} times",
        v[SUBMITS] / frames,
        v[PRESENTS] / frames,
        v[SIGNALS] / frames,
        v[SIGNALS_DONE] / frames,
        v[WAITS] / frames,
        v[DEPTH] / pushes,
        v[DEEPEST],
        ms(AT_PRESENT) / frames,
        ms(AT_PRESENT_MOST),
        ms(ROOM) / frames,
        ms(ROOM_MOST),
        v[DRAINS] / frames,
        ms(DRAINING) / frames,
        ms(BUSY) / frames,
        ms(BUSY + 1) / frames,
        ms(BUSY + 2) / frames,
        ms(BUSY + 3) / frames,
        per(SUBMIT_LAG, v[SUBMITS]),
        ms(SUBMIT_LAG + 1),
        per(SIGNAL_LAG, v[SIGNALS]),
        ms(SIGNAL_LAG + 1),
        per(PRESENT_LAG, v[PRESENTS]),
        ms(PRESENT_LAG + 1),
        v[STALLS],
    );
}
