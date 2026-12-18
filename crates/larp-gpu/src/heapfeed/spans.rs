//! `LARP_FEED_REGIONS=1` (off by default; needs `LARP_INPLACE=1`): the fed graphics heap's cache write-backs
//! and transient releases are not queued one copy each. An announcement marks the 4 KiB granules of the heap it
//! lies in as written (a bit set: no lock of the feed's, no look-up of the title's views, no copy queued). At
//! each submission's send the marked granules are taken, joined into runs and queued as copies read in place
//! ([`super::Feed::queue_in_place`]), cut around the ranges the card alone writes.
//!
//! Why: a frame has thousands of copies in few sends, each announcement
//! through the feed's lock and `inplace::sources`; most of them begin within 4,096 bytes behind the
//! copy before. With the bytes between copied too a frame needs a few hundred copies.
//!
//! Why reading the bytes between is right: on the console the card reads the title's memory itself when a list
//! runs, so what a list reads is final in title memory by its submission. A byte between two announced ranges
//! is unchanged since it last went up, or is being written for a later list, whose own announcement marks its
//! granule again. The copies read title memory at their execution, as every in-place copy does.
//!
//! The one thing never to do: write title bytes over bytes the card wrote. The card's own ranges
//! ([`super::cards_own`]) are cut out of every run exactly. Outside them the card writes where a title list
//! names heap memory as the destination of a copy or through an unordered view; those places are told here
//! ([`card_writes`], [`card_writes_buffer`]) and their granules stay on the announcements' exact way for the
//! rest of the run ([`mark`] answers false there).
//!
//! The regions' way stands in for the in-place way only: with the heap mapped for direct writes
//! (`MAPPED_BASE`) announcements are written straight into it as before and nothing is marked.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

use super::Feed;

/// A granule: 4 KiB of the heap.
const SHIFT: u32 = 12;

/// How many flips a told card write keeps its granules on the exact way: the flip it was told in and the two
/// after. What the card writes in the heap outside its own ranges lies in the frame heaps' buffers (run reg4:
/// frame heap 1's two, about eleven unordered views a frame), which the title begins anew every second or third
/// flip; what the card wrote there is dead once the buffer is begun again.
const KEEP: u32 = 3;

/// A view over more than this is not one the card's writes can be located by (the title makes a few over the
/// whole heap); said, not kept apart.
const LOCATES: usize = 16 << 20;

/// The flips so far ([`flipped`]).
static FLIP: AtomicU32 = AtomicU32::new(0);

pub(super) fn flipped() {
    FLIP.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn regions_on() -> bool {
    on()
}

/// Whether the regions' way is on.
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var("LARP_FEED_REGIONS").is_ok_and(|v| v.trim() == "1");
        if asked && !crate::inplace::on() {
            tracing::warn!("LARP_FEED_REGIONS: needs LARP_INPLACE=1, it is off");
            return false;
        }
        if asked {
            tracing::info!(
                "the fed graphics heap by regions (LARP_FEED_REGIONS=1): cache write-backs and transient releases mark 4 KiB \
                 granules; each submission copies the marked runs in place, but the granules the card writes"
            );
        }
        asked
    })
}

struct Bits {
    start: usize,
    end: usize,
    /// Granules announced since the last send.
    dirty: Box<[AtomicU64]>,
    /// Per granule: the flip, plus one, at which a card write was last told there (0: never). Announcements there
    /// go the exact way for [`KEEP`] flips.
    exact: Box<[AtomicU32]>,
}

static BITS: OnceLock<Bits> = OnceLock::new();

/// The heap's sources in place, found once ([`crate::inplace::sources`] over the whole heap): `None` where
/// some part of it cannot be read in place, and the regions' way is then not taken.
static SOURCES: OnceLock<Option<Vec<crate::inplace::Source>>> = OnceLock::new();

fn bits() -> Option<&'static Bits> {
    if let Some(b) = BITS.get() {
        return Some(b);
    }
    let (start, end) = (super::RANGE[0].load(Ordering::Acquire) as usize, super::RANGE[1].load(Ordering::Acquire) as usize);
    if end == 0 {
        return None;
    }
    let granules = ((end - start) >> SHIFT) + 1;
    let dirty = || (0..granules.div_ceil(64)).map(|_| AtomicU64::new(0)).collect::<Vec<_>>().into_boxed_slice();
    let exact = || (0..granules).map(|_| AtomicU32::new(0)).collect::<Vec<_>>().into_boxed_slice();
    Some(BITS.get_or_init(|| Bits { start, end, dirty: dirty(), exact: exact() }))
}

/// Set at the end ([`release_at_exit`]): the sources' buffers are let go and none is read from here on (the
/// regions' way is then not taken).
static GONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// At the end, with every submission finished (`crate::inplace::release_at_exit`), the buffers placed in title
/// memory that [`SOURCES`] holds are let go. A static is never dropped, so they kept the heap on the title's
/// section alive past the process: the host's driver then held the section (a large part of the system's commit lost
/// at every exit; the layer's own, which only probes, lost none).
pub(crate) fn release_at_exit() -> usize {
    if GONE.swap(true, Ordering::AcqRel) {
        return 0;
    }
    // (Copies in place queued and never sent: their clones of the buffers go too; they hold no staging.)
    super::FEED.lock().unwrap_or_else(|e| e.into_inner()).queued.retain(|q| !q.inplace);
    let Some(Some(all)) = SOURCES.get() else { return 0 };
    for s in all {
        // SAFETY: the static's own reference to each buffer, given up once (`GONE` swapped above, and nothing reads
        // the sources once it is set); the static itself is never dropped, so it is not given up twice.
        drop(unsafe { std::ptr::read(&s.buffer) });
    }
    all.len()
}

fn sources(b: &Bits) -> Option<&'static [crate::inplace::Source]> {
    if GONE.load(Ordering::Acquire) {
        return None;
    }
    SOURCES
        .get_or_init(|| {
            let mut out = Vec::new();
            let all = crate::inplace::sources(b.start, b.end - b.start, &mut out);
            if !all {
                tracing::warn!("LARP_FEED_REGIONS: the heap is not readable in place as a whole; announcements go the exact way");
                return None;
            }
            tracing::info!("the fed graphics heap by regions: {} buffers placed in title memory cover the heap", out.len());
            Some(out)
        })
        .as_deref()
}

/// The words and masks of granules `g0..=g1`.
fn masks(g0: usize, g1: usize) -> impl Iterator<Item = (usize, u64)> {
    (g0 / 64..=g1 / 64).map(move |w| {
        let lo = if w == g0 / 64 { g0 % 64 } else { 0 };
        let hi = if w == g1 / 64 { g1 % 64 } else { 63 };
        (w, (u64::MAX >> (63 - hi)) & (u64::MAX << lo))
    })
}

/// An announcement of title memory `[address, address + len)` (a cache write-back or a transient release):
/// true if its granules are marked and nothing more is to be done; false if it is to go the exact way (the heap
/// not made yet or not readable in place, or a granule of it is one the card writes).
pub(super) fn mark(address: usize, len: usize) -> bool {
    let Some(b) = bits() else { return false };
    let (from, to) = (address.max(b.start), address.saturating_add(len).min(b.end));
    if from >= to {
        // Outside the heap: nothing goes up, as on the exact way.
        return true;
    }
    if sources(b).is_none() {
        return false;
    }
    let (g0, g1) = ((from - b.start) >> SHIFT, (to - 1 - b.start) >> SHIFT);
    let now = FLIP.load(Ordering::Relaxed);
    if b.exact[g0..=g1].iter().any(|g| {
        let told = g.load(Ordering::Relaxed);
        told != 0 && now.wrapping_sub(told - 1) < KEEP
    }) {
        return false;
    }
    for (w, m) in masks(g0, g1) {
        // (A word already marked is not written again: seventy threads announce.)
        if b.dirty[w].load(Ordering::Relaxed) & m != m {
            b.dirty[w].fetch_or(m, Ordering::AcqRel);
        }
    }
    true
}

/// The card writes title memory `[at, at + len)` of the heap through a title list (a copy's destination, an
/// unordered view): its granules go the exact way from now on. `site`: who tells it (0 a title copy's
/// destination, 1 an unordered buffer view, 2 a root view's raw unordered view), for the line said of a view too
/// wide to be kept apart.
pub(crate) fn card_writes(at: usize, len: usize, site: usize) {
    if len == 0 || !on() {
        return;
    }
    let Some(b) = bits() else { return };
    let (from, to) = (at.max(b.start), at.saturating_add(len).min(b.end));
    if from >= to {
        return;
    }
    // Wholly inside a range the card alone writes: nothing to keep apart (no copy ever goes there).
    // (A snapshot of the card's own ranges, `cards_own_here`, read with no lock of the feed's.)
    let own = super::cards_own_here().iter().any(|&(a, z)| a <= from && to <= z);
    static SAID: AtomicU32 = AtomicU32::new(0);
    if to - from > LOCATES && SAID.fetch_add(1, Ordering::Relaxed) < 24 {
        tracing::info!(
            "the fed graphics heap by regions: site {site} tells a card write of {} KiB at heap offset {:#x} (inside the card's own: {own})",
            (to - from) >> 10,
            from - b.start
        );
    }
    if own {
        return;
    }
    let (g0, g1) = ((from - b.start) >> SHIFT, (to - 1 - b.start) >> SHIFT);
    if to - from > LOCATES {
        return;
    }
    let stamp = FLIP.load(Ordering::Relaxed) + 1;
    for g in &b.exact[g0..=g1] {
        if g.load(Ordering::Relaxed) != stamp {
            g.store(stamp, Ordering::Relaxed);
        }
    }
}

/// [`card_writes`] by the card buffer: bytes `[offset, offset + len)` of `buffer`, if it is the fed heap's.
pub(crate) fn card_writes_buffer(buffer: &ID3D12Resource, offset: u64, len: u64, site: usize) {
    if !on() {
        return;
    }
    let Some(fed) = super::FED.get() else { return };
    if fed.buffer.as_raw() != buffer.as_raw() {
        return;
    }
    let start = super::RANGE[0].load(Ordering::Acquire) as usize;
    card_writes(start.saturating_add(offset as usize), len as usize, site);
}

/// At a submission's send, under the feed's lock: the marked granules, taken and queued as copies in place,
/// run by run, without the ranges the card alone writes.
pub(super) fn gather(feed: &mut Feed) {
    let (Some(b), Some(Some(sources))) = (BITS.get(), SOURCES.get()) else { return };
    let Some(start) = feed.heap.as_ref().map(|h| h.start) else { return };
    // The run open: granules `[g0, g1)`.
    let mut open: Option<(usize, usize)> = None;
    let close = |feed: &mut Feed, (g0, g1): (usize, usize)| {
        let (a, z) = (b.start + (g0 << SHIFT), (b.start + (g1 << SHIFT)).min(b.end));
        // (`outside` is a diagnostics build's: the same ranges by `for_each_outside`.)
        let mut parts = Vec::new();
        super::for_each_outside(a, z, &feed.cards_own, |a, z| {
            parts.push((a, z));
            true
        });
        for (a, z) in parts {
            feed.queue_in_place(start, a, z, sources);
        }
    };
    for (w, word) in b.dirty.iter().enumerate() {
        let v = if word.load(Ordering::Relaxed) == 0 { 0 } else { word.swap(0, Ordering::AcqRel) };
        if v == 0 {
            if let Some(run) = open.take() {
                close(feed, run);
            }
            continue;
        }
        for bit in 0..64 {
            let g = w * 64 + bit;
            if v >> bit & 1 == 1 {
                match &mut open {
                    Some((_, g1)) if *g1 == g => *g1 = g + 1,
                    _ => {
                        if let Some(run) = open.take() {
                            close(feed, run);
                        }
                        open = Some((g, g + 1));
                    }
                }
            } else if let Some(run) = open.take() {
                close(feed, run);
            }
        }
    }
    if let Some(run) = open.take() {
        close(feed, run);
    }
}
