//! A process-wide record of the title memory known to be writable
//! (`LARP_INSN_RECORD=1`; off: one relaxed load a call and nothing kept).
//!
//! Why: on a host without `clzero` the loader's exception handler does the title's zeroing
//! loops (`larp_loader`'s `console_insn`) and must know that the memory may be written. It
//! asked Windows once per region and thread and remembered the answer for 4,096 uses; but a
//! `VirtualQuery` answers by walking every page from the one asked about to the end of the
//! pages alike, and in the title's pools that is a gigabyte: 4 to 31 ms a call, 0.4 calls and
//! 4.3 ms a frame over the nine recording threads in a heavy scene, each thread
//! walking the same gigabyte again for every address below the ones it had asked about. Those
//! calls are the frames of 40 ms and more.
//!
//! What is kept instead: the reservations whose every change of state larp sees, and inside
//! them the spans of pages committed read-write. A span comes from the call that made it so:
//! the title's `XMemVirtualAlloc` and `VirtualAlloc` commits and its `VirtualProtect` to
//! read-write (`larp_hle`'s `xmem` and `vmem`), the commits of the write-combined heap
//! (`larp_gpu`'s `wcdemand`); or, where none of those said it, from one `VirtualQuery` on the
//! handler's path, which then serves every thread ([`learned`]). A span is cut by the call
//! that ends it: a protection other than read-write, a decommit, a release, whoever makes it
//! (the title through its imports; larp's guards in `larp_gpu`'s `watch`, `wcdemand`'s
//! decommits, `xmem`'s frees). Physical-page views live in placeholder reservations, which are
//! never recorded: there, and in memory nobody told us of (the host heap, stacks, images), the
//! handler asks as it did before.
//!
//! So an answer from here is right as long as the calls above are the only ones that change
//! the recorded reservations: a title that changed its memory's state through a system call
//! larp does not see (none is known; `NtProtectVirtualMemory` by hand would be one) would get
//! a write where the processor would have faulted, and the write then faults inside the
//! handler and is dispatched to the handlers again, as a stale remembered region did before.
//!
//! It lives in this crate because it is the one the loader, the HLE modules and the GPU layer
//! all use.
//!
//! Locks: none that a reader takes. The handler may not block or allocate, so the tables are
//! fixed arrays of atomics read under a sequence number ([`SEQ`], odd while a writer is in):
//! a reader that finds it odd or changed reads again, and after a few tries says it cannot
//! say. Writers are serialized by [`WRITER`], a flag they spin on; nothing under it calls out
//! of this module or touches memory but the statics here, so a writer cannot fault or be
//! re-entered while it holds the flag, and the one writer on the handler's path ([`learned`])
//! only tries the flag. That is narrower than a lock around the readers and still correct
//! because a reader acts only on a pair of bounds it read between two equal, even sequence
//! numbers, which no writer was inside.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed, Ordering::SeqCst};

const PAGE: u64 = 0x1000;
/// The smallest reservation recorded: below it a query's walk is short (a gigabyte walked in
/// 4 to 31 ms is at most 0.12 ms for this much).
const SMALLEST: u64 = 4 << 20;
/// The most reservations and spans recorded; what finds no room is not recorded (the handler
/// asks, as before), the smallest span giving way to a larger one.
const RESERVATIONS: usize = 64;
const SPANS: usize = 256;
/// The times a reader reads again before it says it cannot say.
const TRIES: usize = 64;

/// Whether the record is kept (`LARP_INSN_RECORD=1`).
#[inline]
pub fn on() -> bool {
    static ON: AtomicU8 = AtomicU8::new(0);
    match ON.load(Relaxed) {
        1 => false,
        2 => true,
        _ => first(&ON),
    }
}

#[cold]
fn first(on: &AtomicU8) -> bool {
    // (Asked first at the start, outside any exception handler: `larp_hle`'s `placement`.)
    let is = std::env::var("LARP_INSN_RECORD").is_ok_and(|v| v.trim() == "1");
    on.store(if is { 2 } else { 1 }, Relaxed);
    is
}

type Table<const N: usize> = [[AtomicU64; 2]; N];

/// Even: no writer is in the tables.
static SEQ: AtomicU64 = AtomicU64::new(0);
static WRITER: AtomicBool = AtomicBool::new(false);
/// Reservations and spans: start and end (start 0: the slot is empty).
static RESERVED: Table<RESERVATIONS> = [const { [const { AtomicU64::new(0) }; 2] }; RESERVATIONS];
static SPAN: Table<SPANS> = [const { [const { AtomicU64::new(0) }; 2] }; SPANS];
/// Slots from these on are empty.
static RESERVED_USED: AtomicUsize = AtomicUsize::new(0);
static SPANS_USED: AtomicUsize = AtomicUsize::new(0);
/// The lowest start and the highest end any recorded reservation had: an address outside is
/// in none.
static BOUNDS: [AtomicU64; 2] = [AtomicU64::new(u64::MAX), AtomicU64::new(0)];
/// Counts the cuts ([`changed`], [`released`], [`reserved`]): what Windows said before one may
/// be untrue after it ([`asked`], [`learned`]).
static CUTS: AtomicU64 = AtomicU64::new(0);

/// Since the last report.
static COUNTS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
const C_THREAD: usize = 0;
const C_TABLE: usize = 1;
const C_NOT_SAID: usize = 2;
const C_OUTSIDE: usize = 3;
const C_BUSY: usize = 4;
const C_LEARNED: usize = 5;
const C_NOT_LEARNED: usize = 6;
const C_MADE: usize = 7;
const C_CUT: usize = 8;
const C_RESERVED: usize = 9;
const C_RELEASED: usize = 10;
const C_NO_ROOM: usize = 11;
const C_GAVE_WAY: usize = 12;
const C_UNTOLD: usize = 13;

thread_local! {
    /// The span the thread was last answered with, and the sequence number it was read at.
    static LAST: Cell<(u64, u64, u64)> = const { Cell::new((0, 0, u64::MAX)) };
}

/// What the record says of an address ([`end_of`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Writable, up to this address (the end of the span that holds it).
    Writable(u64),
    /// In a recorded reservation, in no span: not known to be writable. Windows is to be asked,
    /// and what it says told with [`learned`].
    NotSaid,
    /// In no recorded reservation: as before the record.
    Outside,
}

fn held(slot: &[AtomicU64; 2]) -> (u64, u64) {
    (slot[0].load(SeqCst), slot[1].load(SeqCst))
}

/// What the record says of `at`. Takes no lock and allocates nothing.
#[inline]
pub fn end_of(at: u64) -> Answer {
    if !on() {
        return Answer::Outside;
    }
    let now = SEQ.load(SeqCst);
    if let Ok((start, end, seq)) = LAST.try_with(Cell::get)
        && seq == now
        && start <= at
        && at < end
    {
        COUNTS[C_THREAD].fetch_add(1, Relaxed);
        return Answer::Writable(end);
    }
    looked(at)
}

fn looked(at: u64) -> Answer {
    if at < BOUNDS[0].load(Relaxed) || at >= BOUNDS[1].load(Relaxed) {
        COUNTS[C_OUTSIDE].fetch_add(1, Relaxed);
        return Answer::Outside;
    }
    for _ in 0..TRIES {
        let seq = SEQ.load(SeqCst);
        if seq & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        let holds = |slot: &&[AtomicU64; 2]| {
            let (start, end) = held(slot);
            start != 0 && start <= at && at < end
        };
        let span = SPAN.iter().take(SPANS_USED.load(SeqCst).min(SPANS)).find(holds).map(held);
        let reserved = span.is_some() || RESERVED.iter().take(RESERVED_USED.load(SeqCst).min(RESERVATIONS)).any(|s| holds(&s));
        if SEQ.load(SeqCst) != seq {
            continue;
        }
        return match span {
            Some((start, end)) => {
                let _ = LAST.try_with(|l| l.set((start, end, seq)));
                COUNTS[C_TABLE].fetch_add(1, Relaxed);
                Answer::Writable(end)
            }
            None if reserved => {
                COUNTS[C_NOT_SAID].fetch_add(1, Relaxed);
                Answer::NotSaid
            }
            None => {
                COUNTS[C_OUTSIDE].fetch_add(1, Relaxed);
                Answer::Outside
            }
        };
    }
    // Writers kept coming: the handler asks Windows this once.
    COUNTS[C_BUSY].fetch_add(1, Relaxed);
    Answer::NotSaid
}

/// A writer's hold of the tables.
struct Write;

impl Write {
    fn take() -> Write {
        while WRITER.swap(true, SeqCst) {
            std::hint::spin_loop();
        }
        SEQ.fetch_add(1, SeqCst);
        Write
    }

    fn try_take() -> Option<Write> {
        if WRITER.swap(true, SeqCst) {
            return None;
        }
        SEQ.fetch_add(1, SeqCst);
        Some(Write)
    }

    /// The recorded reservation that holds `at`: its slot, start and end.
    fn reservation(&self, at: u64) -> Option<(usize, u64, u64)> {
        RESERVED.iter().enumerate().map(|(i, s)| (i, held(s))).find(|&(_, (start, end))| start != 0 && start <= at && at < end).map(|(i, (s, e))| (i, s, e))
    }

    /// Puts `[start, end)` into a slot of `table`; false if none is empty.
    fn put<const N: usize>(&self, table: &Table<N>, used: &AtomicUsize, start: u64, end: u64) -> bool {
        let Some(i) = table.iter().position(|s| s[0].load(SeqCst) == 0) else {
            return false;
        };
        table[i][1].store(end, SeqCst);
        table[i][0].store(start, SeqCst);
        used.fetch_max(i + 1, SeqCst);
        true
    }

    /// `[start, end)` becomes a span, joined with the spans it meets or touches. With no slot
    /// left it takes the smallest span's if that one is smaller, else it is not recorded.
    fn span(&self, mut start: u64, mut end: u64) {
        for slot in &SPAN {
            let (s, e) = held(slot);
            if s != 0 && s <= end && start <= e {
                (start, end) = (start.min(s), end.max(e));
                slot[0].store(0, SeqCst);
            }
        }
        if self.put(&SPAN, &SPANS_USED, start, end) {
            return;
        }
        let smallest = SPAN.iter().min_by_key(|s| held(s).1 - held(s).0);
        match smallest {
            Some(slot) if held(slot).1 - held(slot).0 < end - start => {
                slot[1].store(end, SeqCst);
                slot[0].store(start, SeqCst);
                COUNTS[C_GAVE_WAY].fetch_add(1, Relaxed);
            }
            _ => {
                COUNTS[C_NO_ROOM].fetch_add(1, Relaxed);
            }
        }
    }

    /// No span holds any of `[start, end)` any more.
    fn cut(&self, start: u64, end: u64) {
        CUTS.fetch_add(1, SeqCst);
        for slot in &SPAN {
            let (s, e) = held(slot);
            if s == 0 || e <= start || end <= s {
                continue;
            }
            // What is left of the span below and above the cut.
            let (below, above) = (s < start, end < e);
            match (below, above) {
                (false, false) => slot[0].store(0, SeqCst),
                (true, false) => slot[1].store(start, SeqCst),
                (false, true) => slot[0].store(end, SeqCst),
                (true, true) => {
                    slot[1].store(start, SeqCst);
                    // (With no slot for the part above, the larger part is the one kept.)
                    if !self.put(&SPAN, &SPANS_USED, end, e) {
                        if e - end > start - s {
                            slot[1].store(e, SeqCst);
                            slot[0].store(end, SeqCst);
                        }
                        COUNTS[C_NO_ROOM].fetch_add(1, Relaxed);
                    }
                }
            }
        }
    }
}

impl Drop for Write {
    fn drop(&mut self) {
        SEQ.fetch_add(1, SeqCst);
        WRITER.store(false, SeqCst);
    }
}

fn pages(at: usize, len: usize) -> (u64, u64) {
    let (at, len) = (at as u64, len as u64);
    (at & !(PAGE - 1), at.saturating_add(len.max(1)).saturating_add(PAGE - 1) & !(PAGE - 1))
}

/// The title reserved `[base, base + len)` through a call larp serves, and every later change
/// of its pages' state is told here: it is recorded (if it is large enough to matter and there
/// is room). Not for placeholder reservations.
pub fn reserved(base: usize, len: usize) {
    if !on() || base == 0 {
        return;
    }
    let (start, end) = pages(base, len);
    if end - start < SMALLEST {
        return;
    }
    let w = Write::take();
    if let Some((_, s, e)) = w.reservation(start)
        && s <= start
        && end <= e
    {
        return;
    }
    // A reservation recorded where this one is was released without a word: it and what was
    // known of it are gone.
    for slot in &RESERVED {
        let (s, e) = held(slot);
        if s != 0 && s < end && start < e {
            slot[0].store(0, SeqCst);
            COUNTS[C_UNTOLD].fetch_add(1, Relaxed);
            w.cut(s, e);
        }
    }
    w.cut(start, end);
    if w.put(&RESERVED, &RESERVED_USED, start, end) {
        BOUNDS[0].fetch_min(start, SeqCst);
        BOUNDS[1].fetch_max(end, SeqCst);
        COUNTS[C_RESERVED].fetch_add(1, Relaxed);
    } else {
        COUNTS[C_NO_ROOM].fetch_add(1, Relaxed);
    }
}

/// The reservation that holds `base` was released whole.
pub fn released(base: usize) {
    if !on() {
        return;
    }
    let at = base as u64;
    if at < BOUNDS[0].load(Relaxed) || at >= BOUNDS[1].load(Relaxed) {
        return;
    }
    let w = Write::take();
    if let Some((i, start, end)) = w.reservation(at) {
        RESERVED[i][0].store(0, SeqCst);
        w.cut(start, end);
        COUNTS[C_RELEASED].fetch_add(1, Relaxed);
    }
}

/// The pages that hold `[at, at + len)` were just committed read-write, or given that
/// protection: a span, if they lie in a recorded reservation (the part of them that does).
pub fn writable(at: usize, len: usize) {
    if !on() {
        return;
    }
    let (start, end) = pages(at, len);
    if end <= BOUNDS[0].load(Relaxed) || start >= BOUNDS[1].load(Relaxed) {
        return;
    }
    let w = Write::take();
    if let Some((_, _, reserved_end)) = w.reservation(start) {
        w.span(start, end.min(reserved_end));
        COUNTS[C_MADE].fetch_add(1, Relaxed);
    }
}

/// The pages that hold `[at, at + len)` may no longer be writable (another protection, a
/// decommit, an unmapping; `len` 0: to the end of the reservation that holds `at`). Call it
/// after the change is made.
pub fn changed(at: usize, len: usize) {
    if !on() {
        return;
    }
    let (start, mut end) = pages(at, len);
    if end <= BOUNDS[0].load(Relaxed) || start >= BOUNDS[1].load(Relaxed) {
        return;
    }
    let w = Write::take();
    if len == 0
        && let Some((_, _, reserved_end)) = w.reservation(start)
    {
        end = reserved_end;
    }
    w.cut(start, end);
    COUNTS[C_CUT].fetch_add(1, Relaxed);
}

/// Before Windows is asked about memory the record did not say ([`Answer::NotSaid`]): the
/// number to pass to [`learned`] with its answer.
#[inline]
pub fn asked() -> u64 {
    CUTS.load(SeqCst)
}

/// Windows said, asked after [`asked`] gave `asked`, that `[start, end)` is committed
/// read-write: a span for every thread, unless a cut came since (the answer may be older than
/// the cut), a writer is in the tables (this is the handler's path: it does not wait) or the
/// memory is in no recorded reservation.
pub fn learned(start: u64, end: u64, asked: u64) {
    if !on() || start >= end {
        return;
    }
    let done = Write::try_take().is_some_and(|w| {
        if CUTS.load(SeqCst) != asked {
            return false;
        }
        let Some((_, _, reserved_end)) = w.reservation(start) else {
            return false;
        };
        w.span(start, end.min(reserved_end));
        true
    });
    COUNTS[if done { C_LEARNED } else { C_NOT_LEARNED }].fetch_add(1, Relaxed);
}

/// Since the last report, over `frames` frames, as a line's text (`None`: no record is kept).
pub fn report(frames: f64) -> Option<String> {
    if !on() || frames <= 0.0 {
        return None;
    }
    let c: Vec<f64> = COUNTS.iter().map(|a| a.swap(0, Relaxed) as f64).collect();
    let (mut reservations, mut spans, mut bytes, mut largest) = (0u32, 0u32, 0u64, 0u64);
    {
        let _w = Write::take();
        reservations += RESERVED.iter().filter(|s| held(s).0 != 0).count() as u32;
        for slot in &SPAN {
            let (s, e) = held(slot);
            if s != 0 {
                spans += 1;
                bytes += e - s;
                largest = largest.max(e - s);
            }
        }
    }
    Some(format!(
        "answers a frame: {:.1} from the thread's last span, {:.1} from the table, {:.2} the record could not say (in a recorded \
         reservation, in no span: Windows asked, as before), {:.2} table busy, {:.1} outside every recorded reservation (as before \
         the record); of what Windows said {:.2} a frame recorded for every thread, {:.2} not (a cut since, or a writer in); \
         changes a frame: {:.2} spans made by a commit or a protection, {:.2} cuts; since the last line {:.0} reservations \
         recorded, {:.0} released, {:.0} found gone untold, {:.0} without room, {:.0} spans given way; now {reservations} \
         reservations and {spans} spans of {} MiB (the largest {} MiB)",
        c[C_THREAD] / frames,
        c[C_TABLE] / frames,
        c[C_NOT_SAID] / frames,
        c[C_BUSY] / frames,
        c[C_OUTSIDE] / frames,
        c[C_LEARNED] / frames,
        c[C_NOT_LEARNED] / frames,
        c[C_MADE] / frames,
        c[C_CUT] / frames,
        c[C_RESERVED],
        c[C_RELEASED],
        c[C_UNTOLD],
        c[C_NO_ROOM],
        c[C_GAVE_WAY],
        bytes >> 20,
        largest >> 20,
    ))
}

#[cfg(test)]
mod tests {
    // (The switch is read from the environment once a process: the tests share one record,
    // each in a range of its own.)
    use super::*;

    fn turn_on() {
        // SAFETY: tests of this module only read this variable through `on`.
        unsafe { std::env::set_var("LARP_INSN_RECORD", "1") };
        assert!(on());
    }

    // One test: the three parts share the tables, and the last fills them.
    #[test]
    fn record() {
        turn_on();
        spans_join_and_are_cut();
        outside_and_small_are_not_recorded();
        a_full_table_keeps_the_large_spans();
    }

    fn spans_join_and_are_cut() {
        let base = 0x10_0000_0000usize;
        reserved(base, 64 << 20);
        assert_eq!(end_of(base as u64), Answer::NotSaid);
        writable(base, 0x3000);
        writable(base + 0x3000, 0x2000);
        assert_eq!(end_of(base as u64 + 0x10), Answer::Writable(base as u64 + 0x5000));
        // A protection in the middle: the parts below and above stay.
        changed(base + 0x2000, 0x1000);
        assert_eq!(end_of(base as u64 + 0x1fff), Answer::Writable(base as u64 + 0x2000));
        assert_eq!(end_of(base as u64 + 0x2000), Answer::NotSaid);
        assert_eq!(end_of(base as u64 + 0x3000), Answer::Writable(base as u64 + 0x5000));
        // What Windows said before a cut is not recorded after it.
        let before = asked();
        changed(base + 0x4000, 0x1000);
        learned(base as u64 + 0x2000, base as u64 + 0x5000, before);
        assert_eq!(end_of(base as u64 + 0x4000), Answer::NotSaid);
        learned(base as u64 + 0x2000, base as u64 + 0x3000, asked());
        assert_eq!(end_of(base as u64), Answer::Writable(base as u64 + 0x4000));
        released(base);
        assert_eq!(end_of(base as u64), Answer::Outside);
    }

    fn outside_and_small_are_not_recorded() {
        let base = 0x20_0000_0000usize;
        reserved(base, 1 << 20);
        writable(base, 0x1000);
        assert_eq!(end_of(base as u64), Answer::Outside);
        learned(base as u64, base as u64 + 0x1000, asked());
        assert_eq!(end_of(base as u64), Answer::Outside);
        // A span does not pass its reservation's end.
        let big = 0x30_0000_0000usize;
        reserved(big, 8 << 20);
        writable(big + (8 << 20) - 0x1000, 0x3000);
        assert_eq!(end_of(big as u64 + (8 << 20) - 1), Answer::Writable(big as u64 + (8 << 20)));
        // A decommit of the whole (length 0) cuts to the reservation's end.
        changed(big, 0);
        assert_eq!(end_of(big as u64 + (8 << 20) - 1), Answer::NotSaid);
    }

    fn a_full_table_keeps_the_large_spans() {
        let base = 0x40_0000_0000usize;
        reserved(base, 1 << 30);
        writable(base, 16 << 20);
        for i in 0..2 * SPANS {
            writable(base + (32 << 20) + i * 0x2000, 0x1000);
        }
        assert_eq!(end_of(base as u64 + 0x1234), Answer::Writable(base as u64 + (16 << 20)));
        released(base);
    }
}
