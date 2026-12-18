//! Which of the host's processors the title runs on.
//!
//! The console is uniform: eight cores of one kind with two hardware
//! threads each, seven of them the title's, which are the fourteen
//! processors its masks count. The title places its threads by those
//! numbers with `SetThreadGroupAffinity`, its only placement call (the five
//! recording threads share 8 to 12). On the console that only keeps groups
//! of threads apart; it says nothing about which of a host's cores are the
//! better ones, and a host has kinds: cores with a larger shared cache, or
//! cores of a faster class.
//!
//! `LARP_CORES` says what is done:
//! - `fast`, the default: the threads that run the title are bound to the
//!   host's better cores ([`better`]), with the layer's threads that do a
//!   frame's work beside them, and the title's masks are not passed on: the
//!   host's scheduler spreads those threads over those cores. Every other
//!   thread runs on all the processors the process was started with, so
//!   that compiles and writes do not take processors from the title's
//!   threads while the others idle: the layer's pipeline workers, its
//!   writers and watchers, the emulated console units (storage, XMA), and
//!   the host libraries' threads (the host D3D12's, the card driver's, the
//!   host's thread pool). The process itself is not bound: a thread's mask
//!   must lie inside its process's. A new thread starts with its process's
//!   mask, not its creator's (on Windows; Wine's server does the same), so
//!   each thread is bound by itself, before it runs anything of its own:
//!   - the title's main thread first thing (`spawn_main`'s start, [`title_thread`]);
//!   - every thread a title image creates: the title's `CreateThread` is
//!     this module's, which creates it suspended and binds it ([`CreateThread`]);
//!   - the layer's threads that run title code (the task queues' workers,
//!     delayed deliveries and completions, input callbacks, suspend
//!     routines) as each starts ([`title_thread`]);
//!   - the layer's frame threads as each starts (`larp_gpu::on_frame_thread`).
//!
//!   A mask a title image gives a thread with `SetThreadAffinityMask` (the
//!   video library's, for its own threads: one console processor) is not
//!   passed on either ([`SetThreadAffinityMask`]): it would take the thread
//!   off those cores, or put it on one processor of them.
//!
//!   A thread the card driver starts from the host's own side under Proton
//!   is not a Windows thread: it takes its creator's mask (Linux), which is
//!   all of the process's processors unless a bound thread created it. A host
//!   whose cores are all alike to the process binds nothing.
//! - `title`: the process is not bound, and a mask of console processors is
//!   translated: each console processor is one host core, taken in the
//!   host's order, and the thread may run on every hardware thread of the
//!   cores its mask names. (The call as it was put the five recording
//!   threads on two cores and a half on Windows, which numbers a core's two
//!   hardware threads next to each other: the other hardware thread of a
//!   recording thread's core busy for 76 to 84% of its running time, kernel
//!   traces.) A host that cannot give each console processor
//!   a core of its own gets no placement.
//! - `free`: nothing is bound and no mask is passed on.
//!
//! Its own values of `LARP_CORES` select its placement; `fast`, `title`,
//! `spread`, `free` and no value stay as they were here.
//! - `smt`, `spill`: the title's threads bound as `fast`
//!   binds them ([`chosen_hooks`]: its better cores, no
//!   minimum count), and `larp_gpu`'s `front` places threads by kind
//!   (`smt_title_place`) or lifts the binding of the threads it names.
//! - `split`, `split2`: the title's recording threads on one
//!   hardware thread of each best core, its small-job pools apart from them,
//!   everything else as `fast`; from the host's
//!   description, with that `fast` where the host gives no split (the text at
//!   [`split_plan`]).
#![allow(non_snake_case)]
// Title code calls this through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, OnceLock};

use larp_core::thread_policy::{HybridTier, HybridTopology, PlacementOutcome};

use crate::modules::files::host;
use crate::{HleModule, hle_export};

/// `GROUP_AFFINITY`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

/// Processors the console gives a title, numbered from 0.
const CONSOLE_PROCESSORS: usize = 14;

/// Why the host has no core for each console processor.
#[derive(Clone, Copy)]
enum NoCores {
    /// The host would not describe its cores.
    NotTold,
    /// Its processors are in more than one group: a thread's mask names
    /// processors of one group only.
    Groups,
    /// It has this many cores of its fastest kind, fewer than the console
    /// has processors.
    Few(usize),
}

/// The host's cores of its fastest kind in the host's order, as the mask of
/// each core's processors: the first [`CONSOLE_PROCESSORS`] of them, one
/// for each console processor.
fn cores() -> &'static Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    static CORES: OnceLock<Result<[u64; CONSOLE_PROCESSORS], NoCores>> = OnceLock::new();
    CORES.get_or_init(|| {
        let cores = host_cores();
        match &cores {
            Ok(cores) => tracing::info!(
                "thread placement: a console processor is a host core; console processors 0 to {} are the host's \
                 processors {}",
                CONSOLE_PROCESSORS - 1,
                cores.iter().map(|&core| listed(core)).collect::<Vec<_>>().join(", ")
            ),
            Err(why) => tracing::info!(
                "thread placement: the host has no core for each of the console's {CONSOLE_PROCESSORS} processors \
                 ({}); the title's placement of its threads is not passed on",
                match why {
                    NoCores::NotTold => "it would not describe its cores".to_owned(),
                    NoCores::Groups => "its processors are in more than one group".to_owned(),
                    NoCores::Few(cores) => format!("it has {cores} cores of its fastest kind"),
                }
            ),
        }
        cores
    })
}

/// `RelationProcessorCore`.
const CORE: u32 = 0;
/// `RelationCache`.
const CACHE: u32 = 2;

/// The host's description of itself by `relation`
/// (`GetLogicalProcessorInformationEx`): of each entry, its bytes.
fn described(relation: u32) -> Option<Vec<Vec<u8>>> {
    let describe = host!("kernel32.dll", "GetLogicalProcessorInformationEx": extern "system" fn(u32, *mut u8, *mut u32) -> i32);
    let mut len = 0u32;
    describe(relation, std::ptr::null_mut(), &mut len);
    // (In 8-byte words: the entries hold 8-byte masks.)
    let mut words = vec![0u64; (len as usize).div_ceil(8)];
    if len == 0 || describe(relation, words.as_mut_ptr().cast(), &mut len) == 0 {
        return None;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
    let mut entries = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = word(&bytes, at + 4, 4) as usize;
        if size < 8 || at + size > bytes.len() {
            return None;
        }
        if word(&bytes, at, 4) as u32 == relation {
            entries.push(bytes[at..at + size].to_vec());
        }
        at += size;
    }
    Some(entries)
}

/// The `n` bytes of `bytes` at `at` as a number.
fn word(bytes: &[u8], at: usize, n: usize) -> u64 {
    bytes[at..at + n].iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b))
}

/// The host's cores: of each, its efficiency class and its processors.
fn classed_cores() -> Result<Vec<(u8, u64)>, NoCores> {
    /// A `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` of a core with one group:
    /// relationship and size, flags, efficiency class, 20 reserved bytes,
    /// the group count at 30, the group's mask at 32 and its number at 40.
    const ENTRY: usize = 48;
    let mut found = Vec::new();
    for entry in described(CORE).ok_or(NoCores::NotTold)? {
        if entry.len() < ENTRY {
            return Err(NoCores::NotTold);
        }
        if word(&entry, 30, 2) != 1 || word(&entry, 40, 2) != 0 {
            return Err(NoCores::Groups);
        }
        found.push((entry[9], word(&entry, 32, 8)));
    }
    Ok(found)
}

/// The processors under the largest L3 cache(s), restricted to the fastest core class.
///
/// On symmetric multi-CCD CPUs, equally sized L3 domains would otherwise be
/// unioned and disable `fast` placement. Pick the lowest-numbered domain only
/// when it can provide all console processors; otherwise preserve the union.
fn largest_cache_mask(caches: &[(u64, u64)], fast: u64) -> u64 {
    let largest = caches
        .iter()
        .filter(|(_, mask)| *mask & fast != 0)
        .map(|(size, _)| *size)
        .max();
    let Some(largest) = largest else {
        return 0;
    };
    let mut masks: Vec<u64> = caches
        .iter()
        .filter(|(size, mask)| *size == largest && *mask & fast != 0)
        .map(|(_, mask)| *mask & fast)
        .collect();
    masks.sort_unstable();
    masks.dedup();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() > 1
        && let Some(mask) = masks
            .iter()
            .copied()
            .find(|mask| mask.count_ones() >= CONSOLE_PROCESSORS as u32)
    {
        return mask;
    }
    masks.into_iter().fold(0, |all, mask| all | mask)
}

/// The host's better cores, as a mask of their processors: of its cores of
/// the fastest class, those under the largest third-level cache where cache
/// sizes differ, or one sufficiently large domain when equal-sized L3 caches
/// span multiple CCDs; otherwise all of that class. `None` where the host
/// does not describe its cores or has several processor groups.
fn l3_caches() -> Vec<(u64, u64)> {
    /// A cache's entry: level at 8, size at 12, GroupCount at 38, mask at 40,
    /// and group at 48 (matches `larp_core::thread_policy::parse_lpi_l3_cache_records`).
    const ENTRY: usize = 56;
    described(CACHE)
        .unwrap_or_default()
        .iter()
        .filter_map(|entry| {
            if entry.len() < ENTRY || entry[8] != 3 {
                return None;
            }
            let group_count = word(entry, 38, 2) as usize;
            let needed = 40usize.checked_add(16usize.checked_mul(group_count.max(1))?)?;
            if entry.len() < needed || group_count > 1 || word(entry, 48, 2) != 0 {
                return None;
            }
            let mask = word(entry, 40, 8);
            (mask != 0).then_some((word(entry, 12, 4), mask))
        })
        .collect()
}

fn better_from(cores: &[(u8, u64)], caches: &[(u64, u64)]) -> Option<u64> {
    let fastest = cores.iter().map(|core| core.0).max()?;
    let fast = cores.iter().filter(|core| core.0 == fastest).fold(0, |all, core| all | core.1);
    let fast_caches: Vec<(u64, u64)> = caches
        .iter()
        .copied()
        .filter(|cache| cache.1 & fast != 0)
        .collect();
    let under = largest_cache_mask(&fast_caches, fast);
    Some(if under & fast != 0 { under & fast } else { fast })
}

fn better() -> Option<u64> {
    let cores = classed_cores().ok()?;
    let caches = l3_caches();
    better_from(&cores, &caches)
}

/// Active thread placement strategy chosen once in [`Mode::Fast`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlacementPlan {
    /// Hard-affinity `SetThreadAffinityMask` on homogeneous multi-domain CPUs
    /// when the best L3 domain has `>= CONSOLE_PROCESSORS` (14) LPs and is a
    /// strict subset of `allowed` (e.g. 2-CCD Ryzen 9 9950X3D).
    HardAffinity(u64),
    /// Soft 3-tier `SetThreadSelectedCpuSets` on hybrid CPUs (both skinny
    /// Core Ultra / i5 and wide 8P/16T Raptor Lake). Tier A = P-cores,
    /// Tier B = P + Ring E, Tier C = Ring E (or P + Ring E when `< 4` Ring E).
    /// L3-less SoC LP-E cores are NEVER included in any tier.
    HybridSoft {
        tier_a: u64,
        tier_b: u64,
        tier_c: u64,
        ring_e_mask: u64,
        lpe_mask: u64,
        p_count: usize,
        ring_e_count: usize,
        lpe_count: usize,
    },
    /// Homogeneous single-domain CPU (e.g. Ryzen 7 9800X3D) or unsupported topology.
    None,
}

#[cfg(test)]
fn choose_placement_plan(cores: &[(u8, u64)], caches: &[(u64, u64)], allowed: u64) -> PlacementPlan {
    let topology = HybridTopology::from_masks(cores, caches, allowed);
    placement_for_topology(topology.as_ref(), cores, caches, allowed)
}

fn placement_for_topology(
    topology: Option<&HybridTopology>,
    cores: &[(u8, u64)],
    caches: &[(u64, u64)],
    allowed: u64,
) -> PlacementPlan {
    // Classify hybrid hardware before the homogeneous hard-affinity shortcut.
    if let Some(topo) = topology.filter(|topo| topo.is_hybrid) {
        let tier_a = topo.tier_mask(HybridTier::TierA);
        let tier_b = topo.tier_mask(HybridTier::TierB);
        let tier_c = topo.tier_mask(HybridTier::TierC);
        // (Tier A is every P and ring E processor on a hybrid of fewer than 16 P-core processors: the
        // background tier on the ring E cores still parts them.)
        let has_partition = (tier_a != 0 && (tier_a != allowed || topo.lpe_mask != 0))
            || (tier_b != 0 && topo.lpe_mask != 0)
            || (tier_c != 0 && tier_c != tier_a);
        if has_partition {
            return PlacementPlan::HybridSoft {
                tier_a,
                tier_b,
                tier_c,
                ring_e_mask: topo.ring_e_mask,
                lpe_mask: topo.lpe_mask,
                p_count: topo.p_lps.len(),
                ring_e_count: topo.ring_e_lps.len(),
                lpe_count: topo.lpe_lps.len(),
            };
        }
        return PlacementPlan::None;
    }

    // Hybrid hardware with incomplete canonical topology must never fall back
    // to a hard P-only bind.
    if cores.first().is_some_and(|first| cores.iter().any(|core| core.0 != first.0)) {
        return PlacementPlan::None;
    }
    let Some(better_mask) = better_from(cores, caches) else {
        return PlacementPlan::None;
    };
    let wanted = better_mask & allowed;
    if wanted != 0 && wanted != allowed && wanted.count_ones() >= CONSOLE_PROCESSORS as u32 {
        return PlacementPlan::HardAffinity(wanted);
    }
    PlacementPlan::None
}

/// The better cores (`LARP_CORES` values, [`Mode::Hooks`]): of the host's cores of the fastest
/// class, those under the largest third-level cache where the sizes of those caches differ (a processor with the
/// stacked cache on one half of its cores), else all of that class. `None` where the host does not describe its
/// cores or has several processor groups.
fn better_hooks() -> Option<u64> {
    /// A cache's entry: its level at 8, its size at 12, its processors'
    /// mask at 40 and their group at 48.
    const ENTRY: usize = 56;
    let cores = classed_cores().ok()?;
    let fastest = cores.iter().map(|core| core.0).max()?;
    let fast = cores.iter().filter(|core| core.0 == fastest).fold(0, |all, core| all | core.1);
    // (size, the processors under it) of each third-level cache over them.
    let caches: Vec<(u64, u64)> = described(CACHE)
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.len() >= ENTRY && entry[8] == 3 && word(entry, 48, 2) == 0)
        .map(|entry| (word(entry, 12, 4), word(entry, 40, 8)))
        .filter(|cache| cache.1 & fast != 0)
        .collect();
    let largest = caches.iter().map(|cache| cache.0).max();
    let under = caches.iter().filter(|cache| Some(cache.0) == largest).fold(0, |all, cache| all | cache.1);
    Some(if under & fast != 0 { under & fast } else { fast })
}

/// What `LARP_CORES` asks for (the module's text).
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Fast,
    Title,
    Spread,
    Free,
    // `smt` and `spill` (`fast` here; `larp_gpu`'s `front` does the rest).
    Hooks,
    // The split placements ([`split_plan`]).
    Split,
    Split2,
}

/// The mode, read when first asked ([`start`]).
fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("LARP_CORES").as_deref().map(str::trim) {
            Ok("title") => Mode::Title,
            Ok("spread") => Mode::Spread,
            Ok("free") => Mode::Free,
            // `spill` and `smt` are its `fast` here; `larp_gpu`'s `front` lifts the binding of the threads it
            // names (`spill`) or places the threads by kind (`smt`, `smt_title_place`).
            Ok("spill") | Ok("smt") => Mode::Hooks,
            Ok("split") => Mode::Split,   // larp-cores
            Ok("split2") => Mode::Split2, // larp-cores
            Ok("fast") | Err(_) => Mode::Fast,
            Ok(other) => {
                tracing::warn!("thread placement: LARP_CORES={other} is none of fast, title, spread, free, smt, spill, split and split2; fast is used");
                Mode::Fast
            }
        };
        if mode == Mode::Free {
            tracing::info!("thread placement: LARP_CORES=free; nothing is bound");
        }
        mode
    })
}

/// Reads the mode and, in [`Mode::Fast`], which processors threads are
/// bound to, and has the layer's frame threads bound as they start. Called
/// once, before any title code runs.
pub fn start() {
    // The count of the translating threads of deferred lists comes from the host's processors.
    larp_gpu::on_defer_workers(defer_workers);
    let plan = placement_plan();
    let shield = dpc_shield_mask();
    if plan != PlacementPlan::None || shield.is_some() {
        larp_gpu::on_frame_thread(frame_thread);
        #[cfg(feature = "diagnostics")]
        larp_gpu::on_report(report);
    }
    boost_start();
}

/// Active placement plan: [`Mode::Fast`]
/// ([`chosen_plan`]: the hybrid soft tiers where the host has them, else the better cores bound); the
/// `hooks`, `split` and `split2` modes bind their mask hard as before.
fn placement_plan() -> PlacementPlan {
    static PLAN: OnceLock<PlacementPlan> = OnceLock::new();
    *PLAN.get_or_init(|| {
        let hard = |mask: Option<usize>| mask.map_or(PlacementPlan::None, |m| PlacementPlan::HardAffinity(m as u64));
        match mode() {
            Mode::Fast => chosen_plan(),
            // Its `fast` ([`chosen_hooks`]).
            Mode::Hooks => hard(chosen_hooks()),
            // larp-cores: the split modes bind every thread they cannot tell apart where "fast" would; where the
            // host gives no split, they are "fast" ([`split`]).
            Mode::Split | Mode::Split2 => match split() {
                Some(plan) => PlacementPlan::HardAffinity(plan.other),
                None => hard(chosen_hooks()),
            },
            _ => PlacementPlan::None,
        }
    })
}
// ---------------------------------------------------------------- larp-cores: the split placements
//
// `LARP_CORES=split` / `split2` (larp-cores; the default stays `fast`). Three kinds of thread, told apart where they
// are bound:
// - the title's recording threads: the title places each with `SetThreadGroupAffinity` on console processors 8 to
//   12 only (the five of its build; the ones larp adds, `apps/larp` `subrender.rs`, are made by the same code of
//   the title once its count is raised, and placed by it the same way);
//   (measured: the title also places its main thread and some of its other workers on 8 to 12, so they share the
//   recording threads' processors);
// - the title's small-job pools: every other thread the title places on some of the console processors, not all
//   (measured: one pool on 0 to 7);
// - everything else: threads the title never places (its main thread, threads it leaves unplaced), threads it places
//   on all fourteen console processors (measured: its render thread and its submit thread, 0 to 13), the layer's
//   frame threads, and a call whose mask is not one of console processors: "other", bound as `fast` binds.
// A thread is "other" from its start (`CreateThread`) until the title places it.
//
// Where each kind runs, from the host's own description (`GetLogicalProcessorInformationEx`), within the process's
// processors:
// - the best cores: those of the highest efficiency class, under the largest third-level cache where those sizes
//   differ (as `fast`'s [`better`]); "lower" cores: every other core of the process;
// - recording threads: one hardware thread (the lowest-numbered) of each best core;
// - small-job pools: `split`: the lower cores; on a host without lower cores, the other hardware threads of the
//   best cores; `split2`: both the lower cores and the other hardware threads of the best cores;
// - other: all hardware threads of the best cores (as `fast`).
// What it does where a piece is missing (one line in the log at start says which):
// - no lower cores (cores all alike): the pools get the best cores' other hardware threads (split = split2);
// - no second hardware threads (SMT off, or cores without it) and no lower cores: no split: `fast`;
// - fewer best cores than half the recording threads: the recording threads get both hardware threads of the best
//   cores, and the pools the lower cores; without lower cores: `fast`;
// - several processor groups or more than 64 processors, or a host that does not describe its cores: `fast` (which
//   binds nothing there);
// - a process started on fewer processors: everything is cut to them; a kind left with none: `fast`.

/// A host core as the split sees it (larp-cores): its efficiency class, the size of the third-level cache over it
/// (0: none told) and its processors.
#[derive(Clone, Copy, Debug)]
pub struct HostCore {
    pub class: u8,
    pub l3: u64,
    pub mask: u64,
}

/// Where each kind of thread runs in a split (larp-cores): masks of the host's processors.
#[derive(Clone, Debug, PartialEq)]
pub struct SplitPlan {
    pub recording: u64,
    pub pools: u64,
    pub other: u64,
    /// What was done, for the log.
    pub said: String,
}

/// The split for `cores` within the process's processors `allowed` (larp-cores; the text above). `Err`: why
/// there is none, and `fast` is used.
pub fn split_plan(cores: &[HostCore], allowed: u64, split2: bool, recording_threads: usize) -> Result<SplitPlan, String> {
    let cores: Vec<HostCore> = cores.iter().map(|c| HostCore { mask: c.mask & allowed, ..*c }).filter(|c| c.mask != 0).collect();
    let Some(fastest) = cores.iter().map(|c| c.class).max() else {
        return Err("none of the host's cores is the process's".into());
    };
    let top: Vec<&HostCore> = cores.iter().filter(|c| c.class == fastest).collect();
    let largest = top.iter().map(|c| c.l3).max().unwrap_or(0);
    let best: Vec<&HostCore> = top.into_iter().filter(|c| c.l3 == largest).collect();
    let best_mask = best.iter().fold(0, |m, c| m | c.mask);
    let first = best.iter().fold(0, |m, c| m | (c.mask & c.mask.wrapping_neg()));
    let second = best_mask & !first;
    let lower = cores.iter().fold(0, |m, c| m | c.mask) & !best_mask;
    let n_best = best.len();
    let mut notes = vec![format!(
        "{n_best} best cores ({} hardware threads), {} lower processors",
        best_mask.count_ones(),
        lower.count_ones()
    )];
    let (recording, pools) = if n_best * 2 < recording_threads {
        if lower == 0 {
            return Err(format!(
                "{n_best} best cores for {recording_threads} recording threads and no lower cores for the pools"
            ));
        }
        notes.push(format!("fewer best cores than half the {recording_threads} recording threads: they get both hardware threads"));
        (best_mask, lower)
    } else if split2 {
        if lower | second == 0 {
            return Err("no lower cores and no second hardware threads".into());
        }
        (first, lower | second)
    } else if lower != 0 {
        (first, lower)
    } else if second != 0 {
        notes.push("no lower cores: the pools get the best cores' second hardware threads".into());
        (first, second)
    } else {
        return Err("no lower cores and no second hardware threads".into());
    };
    Ok(SplitPlan { recording, pools, other: best_mask, said: notes.join("; ") })
}

/// How many translating threads deferred lists (`LARP_DEFER=1`, `larp-gpu`'s `defer.rs`) get on a host with these
/// cores, within the process's processors `allowed`, with `recording_threads` recording threads of the title's;
/// and what was counted, for the log.
///
/// The rule: half of the process's processors, at least 2 and at most 8, and no more than the title has recording
/// threads (a recording thread closes one list at a time, so no more lists wait for translation at once than there
/// are recording threads); a process with fewer than four processors gets 1. The threads are bound nowhere: on a
/// host of two kinds of cores, binding some of them to the lower cores gained nothing, and where they run best on
/// other shapes of host is not known. The rule is an estimate, kept
/// simple so that it cannot ask for more threads than a small host has processors.
pub fn defer_plan(cores: &[HostCore], allowed: u64, recording_threads: usize) -> (usize, String) {
    let cores: Vec<HostCore> = cores.iter().map(|c| HostCore { mask: c.mask & allowed, ..*c }).filter(|c| c.mask != 0).collect();
    let processors = cores.iter().map(|c| c.mask.count_ones() as usize).sum::<usize>();
    let fastest = cores.iter().map(|c| c.class).max().unwrap_or(0);
    let best: Vec<&HostCore> = cores.iter().filter(|c| c.class == fastest).collect();
    let best_threads = best.iter().map(|c| c.mask.count_ones() as usize).sum::<usize>();
    let workers = if processors < 4 { 1 } else { (processors / 2).clamp(2, 8).min(recording_threads.max(1)) };
    (
        workers,
        format!(
            "{processors} processors on {} cores, {best_threads} of them on the {} best cores, {recording_threads} recording \
             threads; half the processors, 2 to 8, no more than the recording threads; bound nowhere",
            cores.len(),
            best.len()
        ),
    )
}

/// [`defer_plan`] for this host; `None` where the host does not describe its cores in one group or will not say
/// the process's processors (the count is then the default).
fn defer_workers() -> Option<(usize, String)> {
    let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
    let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
    let (mut allowed, mut system) = (0usize, 0usize);
    if get(process, &mut allowed, &mut system) == 0 {
        return None;
    }
    let cores = host_split_cores().ok()?;
    Some(defer_plan(&cores, allowed as u64, recording_threads()))
}

/// The host's cores with their cache sizes (larp-cores).
fn host_split_cores() -> Result<Vec<HostCore>, NoCores> {
    const ENTRY: usize = 56;
    let caches: Vec<(u64, u64)> = described(CACHE)
        .unwrap_or_default()
        .iter()
        .filter(|entry| entry.len() >= ENTRY && entry[8] == 3 && word(entry, 48, 2) == 0)
        .map(|entry| (word(entry, 12, 4), word(entry, 40, 8)))
        .collect();
    Ok(classed_cores()?
        .into_iter()
        .map(|(class, mask)| HostCore {
            class,
            l3: caches.iter().filter(|c| c.1 & mask != 0).map(|c| c.0).max().unwrap_or(0),
            mask,
        })
        .collect())
}

/// The recording threads larp has the title run (`apps/larp` `subrender.rs`: `LARP_SUBRENDER_WORKERS`, 8 by
/// default; 5 is the title's own).
fn recording_threads() -> usize {
    std::env::var("LARP_SUBRENDER_WORKERS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(8)
}

/// The split of this run (larp-cores), decided once and said in one line; `None`: not a split mode, or the host
/// gives none (then `fast`).
fn split() -> Option<&'static SplitPlan> {
    static PLAN: OnceLock<Option<SplitPlan>> = OnceLock::new();
    PLAN.get_or_init(|| {
        let split2 = match mode() {
            Mode::Split => false,
            Mode::Split2 => true,
            _ => return None,
        };
        let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
        let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
        let (mut allowed, mut system) = (0usize, 0usize);
        let result = if get(process, &mut allowed, &mut system) == 0 {
            Err("the host would not say the process's processors".to_owned())
        } else {
            match host_split_cores() {
                Ok(cores) => split_plan(&cores, allowed as u64, split2, recording_threads()),
                Err(NoCores::Groups) => Err("its processors are in more than one group".into()),
                Err(_) => Err("it would not describe its cores".into()),
            }
        };
        match result {
            Ok(plan) => {
                tracing::info!(
                    recording = listed(plan.recording),
                    pools = listed(plan.pools),
                    other = listed(plan.other),
                    "thread placement: LARP_CORES={}: the title's recording threads, its small-job pools and every \
                     other thread of the title's and the layer's frame threads each on their own processors ({})",
                    if split2 { "split2" } else { "split" },
                    plan.said
                );
                Some(plan)
            }
            Err(why) => {
                tracing::info!("thread placement: LARP_CORES={}: no split on this host ({why}); fast is used",
                    if split2 { "split2" } else { "split" });
                None
            }
        }
    })
    .as_ref()
}

/// The kind of thread the title places on console processors `mask` (larp-cores; the text above).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Recording,
    Pool,
    Other,
}

/// Console processors 8 to 12: the title's recording threads' (the module's text).
const RECORDING_CONSOLE: u64 = 0b1_1111 << 8;

fn kind_of(mask: u64) -> Kind {
    // larp-cores: all of the console's processors (0-13: the title's render thread and its submit thread are placed
    // so) is no placement at all: "other", as fast binds it.
    let all = (1u64 << CONSOLE_PROCESSORS) - 1;
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 || mask & all == all {
        Kind::Other
    } else if mask & !RECORDING_CONSOLE == 0 {
        Kind::Recording
    } else {
        Kind::Pool
    }
}

/// Says once for each thread and mask how the title placed it (larp-cores; in every mode, so a run of `fast`
/// shows the title's masks by thread id).
fn said_thread(thread: *mut c_void, mask: u64, kind: Kind, host: Option<u64>) {
    static SAID: Mutex<Vec<(u32, u64)>> = Mutex::new(Vec::new());
    let tid = host!("kernel32.dll", "GetThreadId": extern "system" fn(*mut c_void) -> u32)(thread);
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&(tid, mask)) || said.len() > 4096 {
        return;
    }
    said.push((tid, mask));
    tracing::info!(
        tid,
        console = listed(mask),
        kind = ?kind,
        host = host.map(listed).unwrap_or_default(),
        "thread placement: the title places a thread"
    );
}

/// The `fast` selection ([`Mode::Hooks`], and the split modes where the host gives no split): its better cores
/// ([`better_hooks`]) within the process's processors, where they are fewer than those; no minimum count.
fn chosen_hooks() -> Option<usize> {
    let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
    let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
    let (mut allowed, mut system) = (0usize, 0usize);
    if get(process, &mut allowed, &mut system) == 0 {
        tracing::warn!("thread placement: the host would not say the process's processors; nothing is bound");
        return None;
    }
    let Some(better) = better_hooks() else {
        tracing::info!("thread placement: the host does not describe its cores in one group; nothing is bound");
        return None;
    };
    // (Inside what the process was started with.)
    let wanted = better & allowed as u64;
    if wanted == 0 || wanted == allowed as u64 {
        tracing::info!(
            processors = listed(allowed as u64),
            "thread placement: the host's cores are all alike to the process; nothing is bound"
        );
        return None;
    }
    tracing::info!(
        bound = listed(wanted),
        free = listed(allowed as u64),
        "thread placement: the title's threads and the layer's frame threads are bound to the host's better cores \
         as each starts; every other thread (pipeline compiles, the layer's writers, storage and XMA, the host \
         libraries' threads) runs on all of the process's processors"
    );
    Some(wanted as usize)
}


fn chosen_plan() -> PlacementPlan {
    let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
    let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
    let (mut allowed, mut system) = (0usize, 0usize);
    if get(process, &mut allowed, &mut system) == 0 {
        tracing::warn!("thread placement: the host would not say the process's processors; nothing is bound");
        return PlacementPlan::None;
    }
    let Ok(cores) = classed_cores() else {
        tracing::info!("thread placement: the host does not describe its cores in one group; nothing is bound");
        return PlacementPlan::None;
    };
    let caches = l3_caches();
    let plan = placement_for_topology(
        // Hybrid tiers for the title's threads only with the hybrid policy asked for by name
        // (`LARP_SMT_POLICY=hybrid-auto`); otherwise nothing is bound on a homogeneous processor.
        (larp_core::thread_policy::mode() == larp_core::thread_policy::SmtPolicyMode::HybridAuto)
            .then(larp_core::thread_policy::hybrid_topology)
            .flatten(),
        &cores,
        &caches,
        allowed as u64,
    );
    match plan {
        PlacementPlan::HardAffinity(wanted) => {
            tracing::info!(
                bound = listed(wanted),
                free = listed(allowed as u64),
                "thread placement: the title's threads and the layer's frame threads are bound to the host's better cores \
                 as each starts; every other thread (pipeline compiles, the layer's writers, storage and XMA, the host \
                 libraries' threads) runs on all of the process's processors"
            );
        }
        PlacementPlan::HybridSoft {
            tier_a,
            tier_b,
            tier_c,
            ring_e_mask,
            lpe_mask,
            p_count,
            ring_e_count,
            lpe_count,
        } => {
            tracing::info!(
                tier_a = listed(tier_a),
                tier_b = listed(tier_b),
                tier_c = listed(tier_c),
                ring_e = listed(ring_e_mask),
                lpe_excluded = listed(lpe_mask),
                "thread placement: hybrid 3-tier active (P={p_count}, RingE={ring_e_count}, LPE={lpe_count} excluded)"
            );
        }
        PlacementPlan::None => {
            let wanted = better_from(&cores, &caches).unwrap_or(0) & allowed as u64;
            if wanted == 0 || wanted == allowed as u64 {
                tracing::info!(
                    processors = listed(allowed as u64),
                    "thread placement: the host's cores are all alike to the process; nothing is bound"
                );
            } else {
                tracing::info!(
                    fastest = listed(wanted),
                    processors = wanted.count_ones(),
                    required = CONSOLE_PROCESSORS,
                    "thread placement: the fastest host core class has fewer processors than the console title needs; \
                     nothing is bound"
                );
            }
        }
    }
    plan
}

/// Whose a bound thread is.
#[derive(Clone, Copy)]
enum Side {
    Title,
    Layer,
}

/// Threads bound so far: the title's, the layer's frame threads; and binds
/// the host refused.
static BOUND_THREADS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Binds `thread` according to [`placement_plan`] for the given [`HybridTier`].
fn bind_tier(thread: *mut c_void, side: Side, tier: HybridTier) {
    match placement_plan() {
        PlacementPlan::HardAffinity(mask) => {
            let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
            if set(thread, mask as usize) == 0 {
                if BOUND_THREADS[2].fetch_add(1, Relaxed) == 0 {
                    tracing::warn!(
                        error = %std::io::Error::last_os_error(),
                        "thread placement: the host refused to bind a thread; it runs on all of the process's processors"
                    );
                }
                return;
            }
            BOUND_THREADS[side as usize].fetch_add(1, Relaxed);
        }
        PlacementPlan::HybridSoft { tier_a, tier_b, tier_c, .. } => {
            let mask = match tier {
                HybridTier::TierA => tier_a,
                HybridTier::TierB => tier_b,
                HybridTier::TierC => tier_c,
            };
            if mask == 0 {
                return;
            }
            let label = match (side, tier) {
                (Side::Title, HybridTier::TierA) => "title-tier-a",
                (Side::Title, HybridTier::TierB) => "title-tier-b",
                (Side::Title, HybridTier::TierC) => "title-tier-c",
                (Side::Layer, HybridTier::TierA) => "frame-tier-a",
                (Side::Layer, HybridTier::TierB) => "frame-tier-b",
                (Side::Layer, HybridTier::TierC) => "frame-tier-c",
            };
            match apply_soft_cpuset(thread, label, mask) {
                PlacementOutcome::Applied => {
                    BOUND_THREADS[side as usize].fetch_add(1, Relaxed);
                }
                PlacementOutcome::TemporarilyIneligible => {
                    // Existing process/thread affinity or CPU-set restriction left no overlap;
                    // respect the restriction silently instead of widening it.
                }
                PlacementOutcome::Unsupported | PlacementOutcome::ApiError => {
                    if BOUND_THREADS[2].fetch_add(1, Relaxed) == 0 {
                        tracing::warn!(
                            error = %std::io::Error::last_os_error(),
                            "thread placement: SetThreadSelectedCpuSets unavailable for hybrid tier; leaving OS default"
                        );
                    }
                }
            }
        }
        PlacementPlan::None => {}
    }
}

fn current_thread() -> *mut c_void {
    host!("kernel32.dll", "GetCurrentThread": extern "system" fn() -> *mut c_void)()
}

/// Binds the calling thread, one that runs title code, where the title's
/// threads run (the module's text), and gives it the console's floating
/// point mode ([`console_float_mode`]). Called first by such a thread.
pub fn title_thread() {
    console_float_mode();
    bind_tier(current_thread(), Side::Title, HybridTier::TierA);
}

/// MXCSR's flush-to-zero (results) and denormals-are-zero (inputs) bits.
const FTZ_DAZ: u32 = 0x8000 | 0x0040;

/// Whether title threads get [`FTZ_DAZ`] (`LARP_DENORMALS`): unset, `flush`,
/// or `1` flush (default ON); `keep`, `0`, or `off` leave the host's mode.
fn flush_denormals() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let flush = std::env::var("LARP_DENORMALS")
            .ok()
            .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "keep" | "0" | "off"));
        if flush {
            tracing::info!("title threads: denormal floats flushed to zero as on the console (LARP_DENORMALS=flush)");
        }
        flush
    })
}

/// Sets flush-to-zero and denormals-are-zero on the calling thread, as the
/// console runs title code. Prevents 10-100x x86 microcode denormal stalls
/// in decaying reverb/filter tails and audio/physics math.
pub fn console_float_mode() {
    if flush_denormals() {
        set_ftz_daz();
    }
}

/// [`FTZ_DAZ`] on for the calling thread.
fn set_ftz_daz() {
    #[cfg(target_arch = "x86_64")]
    {
        let mut csr = 0u32;
        // SAFETY: reads and writes this thread's SSE control word; only the
        // two denormal bits change.
        unsafe {
            std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack));
            csr |= FTZ_DAZ;
            std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const csr, options(nostack));
        }
    }
}

/// A title thread's start routine and its parameter, for [`title_start`].
struct Start {
    start: extern "system" fn(*mut c_void) -> u32,
    parameter: *mut c_void,
}

/// Where a title image's new thread starts: the console's floating point
/// mode first, then the title's own start routine.
extern "system" fn title_start(start: *mut c_void) -> u32 {
    // SAFETY: made by `CreateThread` below with `Box::into_raw`, for this
    // thread alone.
    let Start { start, parameter } = *unsafe { Box::from_raw(start.cast::<Start>()) };
    console_float_mode();
    start(parameter)
}

/// [`title_thread`] for a thread of the layer's that does a frame's work
/// (`larp_gpu::on_frame_thread`).
fn frame_thread() {
    let thread = current_thread();
    bind_tier(thread, Side::Layer, HybridTier::TierA);
    if let Some(mask) = dpc_shield_mask() {
        apply_dpc_shield(thread, mask);
    }
}

/// The report's line, when threads were bound since the last one.
#[cfg(feature = "diagnostics")]
fn report() {
    static SAID: Mutex<[u64; 3]> = Mutex::new([0; 3]);
    let now: [u64; 3] = std::array::from_fn(|i| BOUND_THREADS[i].load(Relaxed));
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if *said == now {
        return;
    }
    *said = now;
    tracing::debug!(
        "thread placement: bound to the better cores so far: {} title threads, {} of the layer's frame threads; \
         {} binds refused",
        now[0],
        now[1],
        now[2]
    );
}

/// `CREATE_SUSPENDED`.
const CREATE_SUSPENDED: u32 = 4;

/// Maps `CreateThread` handle -> real engine thread entry RVA (when started
/// via the title's trampoline at `title+0x2215ea0`) so `SetThreadPriority`
/// can fix console-vs-PC priority inversions.
static THREAD_ENTRY_RVA: Mutex<Option<std::collections::HashMap<usize, usize>>> = Mutex::new(None);

fn record_thread_entry(thread: *mut c_void, start: *const c_void, parameter: *mut c_void) -> Option<usize> {
    if thread.is_null() || parameter.is_null() {
        return None;
    }
    let base = crate::runtime::main_image()?;
    if (start as usize).wrapping_sub(base) != 0x221_5ea0 {
        return None;
    }
    // SAFETY: title's thread-start wrapper block `[real_fn, real_arg, handle]`.
    let real_fn = unsafe { (parameter as *const usize).read_unaligned() };
    let rva = real_fn.wrapping_sub(base);
    let mut map = THREAD_ENTRY_RVA.lock().unwrap_or_else(|e| e.into_inner());
    map.get_or_insert_with(std::collections::HashMap::new).insert(thread as usize, rva);
    Some(rva)
}

/// Maps a known title entry RVA to its hybrid 3-tier execution class:
/// - `Render` (`0x23cefb0`/`0x23cefe0`) and `Subrender` (`0x43c4140`) -> Tier A (P-cores)
/// - `SysDependency` job workers & title audio mix (`0x221c1f0`) and other helpers -> Tier B (P + Ring E, NEVER LP-E)
fn hybrid_tier_for_title_rva(rva: Option<usize>) -> HybridTier {
    match rva {
        Some(0x43c_4140 | 0x23c_efb0 | 0x23c_efe0) => HybridTier::TierA,
        _ => HybridTier::TierB,
    }
}

const TITLE_MIX_WORKER: usize = 0x221_c1f0;

fn title_mix_priority(rva: usize, priority: i32, override_value: Option<&str>) -> Option<i32> {
    use windows_sys::Win32::System::Threading::{THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_TIME_CRITICAL};
    (rva == TITLE_MIX_WORKER && priority == THREAD_PRIORITY_TIME_CRITICAL).then(|| {
        override_value.and_then(|s| s.trim().parse().ok()).unwrap_or(THREAD_PRIORITY_ABOVE_NORMAL)
    })
}

/// Adjusts console thread priorities that cause severe priority inversion on
/// 8-core PCs: boosts `Subrender:%02u` (`0x43c4140`) and `Render` (`0x23cefb0`
/// wrapper -> `0x23cefe0`) to `THREAD_PRIORITY_HIGHEST` (+2), and lowers the
/// pure-CPU audio mix worker (`0x221c1f0` at `TIME_CRITICAL` +15) and
/// `SysDependency` job workers (`0x221c1f0` at +2) so they don't preempt
/// Render & Subrender workers.
pub extern "system" fn SetThreadPriority(thread: *mut c_void, mut priority: i32) -> i32 {
    let set = host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32);
    let rva = THREAD_ENTRY_RVA
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|m| m.get(&(thread as usize)).copied());
    // Where its placement switches are set, the title's priorities are passed on as they are (its
    // `LARP_CHAIN_PRIO` and `LARP_LOCK_BOOST` read the title's own levels), unless the in-game menu turned the PC
    // order on ([`set_pc_order`]). Either way the title's threads are noted, for a later switch.
    let pc = larp_core::thread_policy::pc_order();
    if let Some(rva) = rva {
        note_title_priority(thread, rva, priority, pc_priority(rva, priority));
    }
    if !pc {
        return set(thread, priority);
    }
    if let Some(rva) = rva {
        let orig = priority;
        match rva {
            // Subrender recording workers (0 -> +2 HIGHEST)
            0x43c_4140 if priority < 2 => priority = 2,
            // Render thread (+1 -> +2 HIGHEST); `0x23cefb0` tail-calls `0x23cefe0`.
            0x23c_efb0 | 0x23c_efe0 if priority < 2 => priority = 2,
            TITLE_MIX_WORKER if priority == 15 => {
                use larp_core::thread_policy::{AudioThread, place_audio_thread};
                let override_value = std::env::var("LARP_AUDIO_PRIO").ok();
                if let Some(mix_priority) = title_mix_priority(rva, priority, override_value.as_deref()) {
                    priority = mix_priority;
                    place_audio_thread(thread, AudioThread::Mixer, "title audio mixer");
                }
            }
            // SysDependency job workers (+2 -> 0 NORMAL by default,
            // overridable via `LARP_JOB_PRIO`) so wake-boosted job workers
            // (8+1=9) stay strictly below Render & Subrender (+2 HIGHEST = 10)
            // while remaining above dstorage/pipelines (7) and BVH (6).
            TITLE_MIX_WORKER if priority == 2 => {
                if matches!(placement_plan(), PlacementPlan::HybridSoft { .. }) {
                    bind_tier(thread, Side::Title, HybridTier::TierB);
                }
                priority = std::env::var("LARP_JOB_PRIO")
                    .ok()
                    .and_then(|s| s.trim().parse::<i32>().ok())
                    .unwrap_or(0);
            }
            _ => {}
        }
        if matches!(rva, 0x23c_efb0 | 0x23c_efe0)
            && let Some(mask) = dpc_shield_mask()
        {
            apply_dpc_shield(thread, mask);
        }
        if priority != orig {
            tracing::info!(
                entry = format_args!("title+{rva:#x}"),
                from = orig,
                to = priority,
                "thread priority adjusted for PC scheduling"
            );
        }
    }
    set(thread, priority)
}

/// The level the PC order gives a title thread of entry `rva` that asks for `priority` (as [`SetThreadPriority`]
/// sets it with the PC order on, without its placing).
fn pc_priority(rva: usize, priority: i32) -> i32 {
    match rva {
        0x43c_4140 | 0x23c_efb0 | 0x23c_efe0 if priority < 2 => 2,
        TITLE_MIX_WORKER if priority == 15 => {
            title_mix_priority(rva, priority, std::env::var("LARP_AUDIO_PRIO").ok().as_deref()).unwrap_or(priority)
        }
        TITLE_MIX_WORKER if priority == 2 => {
            std::env::var("LARP_JOB_PRIO").ok().and_then(|s| s.trim().parse::<i32>().ok()).unwrap_or(0)
        }
        _ => priority,
    }
}

/// The title's threads of a known entry, by id: a handle of ours (may set the priority), the level the title asked
/// for, the PC order's level.
static TITLE_LEVELS: Mutex<Vec<(u32, usize, i32, i32)>> = Mutex::new(Vec::new());

fn note_title_priority(thread: *mut c_void, _rva: usize, asked: i32, pc: i32) {
    let id = host!("kernel32.dll", "GetThreadId": extern "system" fn(*mut c_void) -> u32)(thread);
    if id == 0 {
        return;
    }
    let mut levels = TITLE_LEVELS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = levels.iter_mut().find(|e| e.0 == id) {
        e.2 = asked;
        e.3 = pc;
        return;
    }
    // THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION | SYNCHRONIZE.
    let open = host!("kernel32.dll", "OpenThread": extern "system" fn(u32, i32, u32) -> *mut c_void);
    let h = open(0x0010_0060, 0, id);
    if !h.is_null() {
        levels.push((id, h as usize, asked, pc));
    }
}

/// The PC priority order (render and recording threads over the job workers, the frame threads raised
/// while a frame is made, background helpers lowered) on or off, from the in-game menu. The title's threads that asked
/// for a level so far get the order's level or their own at once. (The wake-up boost is
/// its own switch: `larp_gpu::set_wake_boost`.)
pub fn set_pc_order(on: bool) {
    larp_core::thread_policy::set_pc_order(on);
    let set = host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32);
    let wait = host!("kernel32.dll", "WaitForSingleObject": extern "system" fn(*mut c_void, u32) -> u32);
    let mut levels = TITLE_LEVELS.lock().unwrap_or_else(|e| e.into_inner());
    let mut moved = 0usize;
    levels.retain(|&(_, h, asked, pc)| {
        let h = h as *mut c_void;
        // A thread that ended is let go (its handle closed).
        if wait(h, 0) == 0 {
            host!("kernel32.dll", "CloseHandle": extern "system" fn(*mut c_void) -> i32)(h);
            return false;
        }
        if asked != pc {
            set(h, if on { pc } else { asked });
            moved += 1;
        }
        true
    });
    tracing::info!(on, moved, threads = levels.len(), "thread placement: PC priority order switched in the in-game menu");
}

/// Whether the PC priority order is in force.
pub fn pc_order_now() -> bool {
    larp_core::thread_policy::pc_order()
}

/// A title image's new thread, bound where the title's threads run (the
/// module's text) before it runs: created suspended, bound, then let go
/// unless the title asked for it suspended.
pub extern "system" fn CreateThread(
    attributes: *const c_void,
    stack: usize,
    start: *const c_void,
    parameter: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> *mut c_void {
    let create = host!("kernel32.dll", "CreateThread": extern "system" fn(*const c_void, usize, *const c_void, *mut c_void, u32, *mut u32) -> *mut c_void);
    let orig_start = start;
    let orig_parameter = parameter;
    // Wrap the title's start routine so each thread sets FTZ|DAZ before running.
    let (start, parameter, wrapped) = if !start.is_null() && flush_denormals() {
        // SAFETY: the title passes a thread start routine.
        let routine = unsafe { std::mem::transmute::<*const c_void, extern "system" fn(*mut c_void) -> u32>(start) };
        let wrapped = Box::into_raw(Box::new(Start { start: routine, parameter }));
        (title_start as *const c_void, wrapped.cast::<c_void>(), Some(wrapped))
    } else {
        (start, parameter, None)
    };
    let free_if_not_made = |thread: *mut c_void| {
        if thread.is_null()
            && let Some(wrapped) = wrapped
        {
            // SAFETY: no thread was made to take it.
            drop(unsafe { Box::from_raw(wrapped) });
        }
        thread
    };
    if placement_plan() == PlacementPlan::None {
        let thread = free_if_not_made(create(attributes, stack, start, parameter, flags, id));
        let _ = record_thread_entry(thread, orig_start, orig_parameter);
        return thread;
    }
    let thread = free_if_not_made(create(attributes, stack, start, parameter, flags | CREATE_SUSPENDED, id));
    if thread.is_null() {
        return thread;
    }
    let rva = record_thread_entry(thread, orig_start, orig_parameter);
    // The mixer and SysDependency share a startup RVA. Their priority request
    // identifies the role before we narrow the thread's inherited CPU sets.
    if rva != Some(TITLE_MIX_WORKER) || !matches!(placement_plan(), PlacementPlan::HybridSoft { .. }) {
        bind_tier(thread, Side::Title, hybrid_tier_for_title_rva(rva));
    }
    if flags & CREATE_SUSPENDED == 0 {
        host!("kernel32.dll", "ResumeThread": extern "system" fn(*mut c_void) -> u32)(thread);
    }
    thread
}

/// A title image's mask for a thread: in [`Mode::Fast`] not passed on (the
/// module's text; the answer is the mask the thread is taken to have, the
/// better cores); in the other modes the host's call as it is.
pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    static SAID: std::sync::Once = std::sync::Once::new();
    match placement_plan() {
        PlacementPlan::HardAffinity(bound) => {
            SAID.call_once(|| {
                tracing::debug!(
                    asked = listed(mask as u64),
                    "thread placement: a title image places a thread with SetThreadAffinityMask; not passed on"
                )
            });
            bound as usize
        }
        PlacementPlan::HybridSoft { .. } => {
            SAID.call_once(|| {
                tracing::debug!(
                    asked = listed(mask as u64),
                    "thread placement: hybrid 3-tier active; title SetThreadAffinityMask not passed on"
                )
            });
            // Preserve Windows' previous hard affinity mask contract (and return 0
            // on an invalid handle) instead of synthesizing a soft tier mask.
            larp_core::thread_policy::query_thread_hard_affinity(thread)
                .map_or(0, |prev| prev as usize)
        }
        PlacementPlan::None => {
            host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize)(thread, mask)
        }
    }
}

fn host_cores() -> Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    // (efficiency class, the core's processors)
    let found = classed_cores()?;
    // On a host with two kinds of core, the faster kind (the higher class).
    let fastest = found.iter().map(|core| core.0).max().ok_or(NoCores::NotTold)?;
    let mut masks: Vec<u64> = found.iter().filter(|core| core.0 == fastest && core.1 != 0).map(|core| core.1).collect();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() < CONSOLE_PROCESSORS {
        return Err(NoCores::Few(masks.len()));
    }
    Ok(std::array::from_fn(|k| masks[k]))
}

/// The processors of `mask` as text: "8-12", "0-7, 13".
fn listed(mask: u64) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    while n < 64 {
        if mask >> n & 1 == 0 {
            n += 1;
            continue;
        }
        let first = n;
        while n < 64 && mask >> n & 1 == 1 {
            n += 1;
        }
        out.push(if n - 1 == first { format!("{first}") } else { format!("{first}-{}", n - 1) });
    }
    out.join(", ")
}

/// What the layer does with a mask the title places a thread with, in
/// [`Mode::Title`].
enum Placed {
    /// A mask of console processors: these host processors.
    Host(u64),
    /// A mask of console processors on a host with no core for each: the
    /// thread is not placed.
    Dropped,
    /// Not console processors (no processor, or one past the console's:
    /// the title's mask of "all", which it makes from the host's own
    /// count): to the host as it is.
    AsItIs,
}

fn placed(mask: u64) -> Placed {
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 {
        return Placed::AsItIs;
    }
    match cores() {
        Ok(cores) => Placed::Host(
            (0..CONSOLE_PROCESSORS).filter(|k| mask >> k & 1 == 1).fold(0, |host, k| host | cores[k]),
        ),
        Err(_) => Placed::Dropped,
    }
}

/// Logical processors ordered fastest efficiency class first, taking each
/// physical core's first logical processor before any core's SMT sibling.
fn spread_logical_order(cores: &[(u8, u64)]) -> Vec<u8> {
    let mut sorted: Vec<(u8, u64)> = cores.iter().copied().filter(|&(_, mask)| mask != 0).collect();
    sorted.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.trailing_zeros().cmp(&b.1.trailing_zeros())));

    let mut order = Vec::new();
    let mut remaining: Vec<u64> = sorted.into_iter().map(|(_, mask)| mask).collect();
    loop {
        let mut pushed = false;
        for mask in &mut remaining {
            if *mask != 0 {
                let bit = mask.trailing_zeros() as u8;
                order.push(bit);
                *mask &= *mask - 1;
                pushed = true;
            }
        }
        if !pushed {
            break;
        }
    }
    order
}

fn remap_spread_mask(mask: u64, order: &[u8]) -> u64 {
    let mut out = 0u64;
    for i in 0..u64::BITS as usize {
        if mask & (1u64 << i) == 0 {
            continue;
        }
        let to = order.get(i).map_or(i, |&p| p as usize);
        if to < u64::BITS as usize {
            out |= 1u64 << to;
        }
    }
    out
}

fn spread_order() -> Option<&'static [u8]> {
    static ORDER: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    ORDER
        .get_or_init(|| match classed_cores() {
            Ok(cores) => {
                let order = spread_logical_order(&cores);
                if order.is_empty() {
                    tracing::info!(
                        "thread placement: LARP_CORES=spread found no processors in group 0; \
                         the title's placement of its threads is not passed on"
                    );
                    return None;
                }
                tracing::info!(
                    order = ?order,
                    "thread placement: LARP_CORES=spread maps console processors across distinct physical cores first"
                );
                Some(order)
            }
            Err(why) => {
                tracing::info!(
                    "thread placement: LARP_CORES=spread could not read host cores ({}); \
                     the title's placement of its threads is not passed on",
                    match why {
                        NoCores::NotTold => "it would not describe its cores".to_owned(),
                        NoCores::Groups => "its processors are in more than one group".to_owned(),
                        NoCores::Few(cores) => format!("it has {cores} cores of its fastest kind"),
                    }
                );
                None
            }
        })
        .as_deref()
}

fn placed_spread(mask: u64) -> Placed {
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 {
        return Placed::AsItIs;
    }
    match spread_order() {
        Some(order) => {
            let mapped = remap_spread_mask(mask, order);
            if mapped != 0 { Placed::Host(mapped) } else { Placed::Dropped }
        }
        None => Placed::Dropped,
    }
}

/// Says each mask of console processors the title places threads with once,
/// with what became of it.
fn said(mask: u64, host: Option<u64>, done: bool) {
    static SAID: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&mask) {
        return;
    }
    said.push(mask);
    match host {
        Some(host) => tracing::debug!(
            console = listed(mask),
            host = listed(host),
            accepted = done,
            "thread placement: the title places a thread on console processors; it runs on the host's"
        ),
        None => tracing::debug!(console = listed(mask), "thread placement: the title places a thread on console processors; not passed on"),
    }
}

/// The title's placement of a thread: not passed on, or translated from the
/// console's processors to the host's, by the mode (the module's text).
pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const GroupAffinity,
    previous: *mut GroupAffinity,
) -> i32 {
    let set = host!("kernel32.dll", "SetThreadGroupAffinity": extern "system" fn(*mut c_void, *const GroupAffinity, *mut GroupAffinity) -> i32);
    if affinity.is_null() {
        return set(thread, affinity, previous);
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    {
        // The F10 menu's "Update threads on fast cores", "Render threads on fast cores" and "Everything else on slow
        // cores", in every mode: the job pool on console processors 0-7 is the update's; the threads placed on all
        // fourteen are the render and submit threads.
        let all = (1u64 << CONSOLE_PROCESSORS) - 1;
        let m = asked.mask as u64;
        let kind = if kind_of(m) == Kind::Pool && m & !0xFF == 0 {
            larp_gpu::KIND_UPDATE
        } else if m & all == all && m >> CONSOLE_PROCESSORS == 0 {
            larp_gpu::KIND_RENDER
        } else {
            larp_gpu::KIND_OTHER
        };
        larp_gpu::game_thread_seen(thread as isize, kind);
    }
    // The `LARP_CORES` values only.
    if matches!(mode(), Mode::Hooks | Mode::Split | Mode::Split2) {
        // larp-cores: in a split, the thread goes where its kind runs; the title is told what it had before.
        let kind = kind_of(asked.mask as u64);
        if let Some(plan) = split() {
            let to = match kind {
                Kind::Recording => plan.recording,
                Kind::Pool => plan.pools,
                Kind::Other => plan.other,
            };
            let get = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
            let told = if previous.is_null() { 1 } else { get(thread, previous) };
            let bind = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
            let done = bind(thread, to as usize) != 0;
            said_thread(thread, asked.mask as u64, kind, Some(if done { to } else { 0 }));
            return told;
        }
        said_thread(thread, asked.mask as u64, kind, None);
        // `LARP_CORES=smt`, `larp_gpu::smt_title_place`: the title's frame-critical kinds, its pool on console
        // processors 0-7 and the threads it places on all fourteen, prefer the fast cores whole; the rest the
        // siblings and slower classes (a thread that resets or executes lists stays frame-critical).
        let all = (1u64 << CONSOLE_PROCESSORS) - 1;
        let m = asked.mask as u64;
        let critical = kind == Kind::Pool && m & !0xFF == 0 || m & all == all && m >> CONSOLE_PROCESSORS == 0;
        larp_gpu::smt_title_place(thread as isize, critical);
    }
    let placed = match mode() {
        Mode::Title => placed(asked.mask as u64),
        Mode::Spread => placed_spread(asked.mask as u64),
        _ => Placed::Dropped,
    };
    match placed {
        Placed::AsItIs => set(thread, affinity, previous),
        Placed::Host(mask) => {
            // (The group as the title has it: it reads the thread's own
            // first, and the cores are all of group 0.)
            let host = GroupAffinity { mask: mask as usize, ..asked };
            let done = set(thread, &host, previous);
            said(asked.mask as u64, Some(mask), done != 0);
            done
        }
        Placed::Dropped => {
            said(asked.mask as u64, None, true);
            if previous.is_null() {
                return 1;
            }
            // What the thread has, as the call would have told it.
            let get = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
            get(thread, previous)
        }
    }
}

/// What `LARP_PRIORITY_BOOST` asks for about the title's
/// `SetProcessPriorityBoost` (the title disables Windows wake boost for the
/// whole process at startup, which hurts layer threads too): `keep`/`1`/unset
/// (default ON) ignores disable requests so wake boost stays active; `report`
/// logs and passes through; `0`/`off` passes through silently.
#[derive(Clone, Copy, PartialEq)]
enum Boost {
    Off,
    Report,
    Keep,
}

fn boost_mode() -> Boost {
    // A choice made in the in-game menu (the wake-up boost or the PC order) first.
    match larp_gpu::wake_boost_asked() {
        Some(true) => return Boost::Keep,
        Some(false) => return Boost::Off,
        None => {}
    }
    static MODE: OnceLock<Boost> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("LARP_PRIORITY_BOOST").as_deref().map(str::trim) {
        // Where its placement switches are set (its `LARP_NO_BOOST`), the title's call is passed on unless this
        // switch is set.
        Err(_) if larp_core::thread_policy::hooks_placement() => Boost::Off,
        Err(_) | Ok("1") | Ok("keep") => Boost::Keep,
        Ok("") | Ok("0") | Ok("off") => Boost::Off,
        Ok("report") => Boost::Report,
        Ok(other) => {
            tracing::warn!("priority boost: LARP_PRIORITY_BOOST={other} is not keep/report/off; off");
            Boost::Off
        }
    })
}

fn boost_text() -> &'static str {
    match boost_mode() {
        Boost::Off => "off",
        Boost::Report => "report",
        Boost::Keep => "keep",
    }
}

/// The title's `SetProcessPriorityBoost` calls: all, asking boost off, held.
static BOOST_CALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn boost_now() -> Option<bool> {
    let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
    let get = host!("kernel32.dll", "GetProcessPriorityBoost": extern "system" fn(*mut c_void, *mut i32) -> i32);
    let mut disabled = 0i32;
    (get(process, &mut disabled) != 0).then_some(disabled != 0)
}

fn boost_now_text() -> &'static str {
    match boost_now() {
        Some(true) => "off",
        Some(false) => "on",
        None => "not told",
    }
}

/// The title's `SetProcessPriorityBoost` (`LARP_PRIORITY_BOOST`).
pub extern "system" fn SetProcessPriorityBoost(process: *mut c_void, disable: i32) -> i32 {
    let set = host!("kernel32.dll", "SetProcessPriorityBoost": extern "system" fn(*mut c_void, i32) -> i32);
    let mode = boost_mode();
    if mode == Boost::Off {
        return set(process, disable);
    }
    BOOST_CALLS[0].fetch_add(1, Relaxed);
    if disable != 0 {
        BOOST_CALLS[1].fetch_add(1, Relaxed);
    }
    let own = {
        let id = host!("kernel32.dll", "GetProcessId": extern "system" fn(*mut c_void) -> u32)(process);
        id != 0 && id == host!("kernel32.dll", "GetCurrentProcessId": extern "system" fn() -> u32)()
    };
    if disable != 0 && mode == Boost::Keep {
        BOOST_CALLS[2].fetch_add(1, Relaxed);
        tracing::info!(
            disable,
            own_process = own,
            calls = BOOST_CALLS[0].load(Relaxed),
            boost_now = boost_now_text(),
            "priority boost (LARP_PRIORITY_BOOST=keep): title SetProcessPriorityBoost(disable=1) answered done, not passed on"
        );
        return 1;
    }
    let done = set(process, disable);
    tracing::info!(
        disable,
        own_process = own,
        done,
        calls = BOOST_CALLS[0].load(Relaxed),
        boost_now = boost_now_text(),
        "priority boost (LARP_PRIORITY_BOOST={}): title SetProcessPriorityBoost passed on",
        boost_text()
    );
    done
}

fn boost_start() {
    if boost_mode() == Boost::Off {
        return;
    }
    tracing::info!(
        "priority boost (LARP_PRIORITY_BOOST={}): {}; process wake boost is {} now",
        boost_text(),
        if boost_mode() == Boost::Keep {
            "keeping Windows wake boost enabled"
        } else {
            "counting and passing through title calls"
        },
        boost_now_text()
    );
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "placement",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![
            hle_export!(SetThreadGroupAffinity),
            hle_export!(SetThreadAffinityMask),
            hle_export!(CreateThread),
            hle_export!(SetThreadPriority),
            hle_export!(SetProcessPriorityBoost),
        ],
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn title_mixer_runs_above_normal() {
        assert_eq!(super::title_mix_priority(0x221c1f0, 15, None), Some(1));
        assert_eq!(super::title_mix_priority(0x221c1f0, 2, None), None);
        assert_eq!(super::title_mix_priority(0x43c4140, 15, None), None);
        assert_eq!(super::title_mix_priority(0x221c1f0, 15, Some("0")), Some(0));
    }

    use super::{CONSOLE_PROCESSORS, largest_cache_mask};

    #[test]
    fn symmetric_l3_domains_choose_one_console_sized_domain() {
        let first = 0xffff;
        let second = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, second), (32, first)], first | second),
            first
        );
    }

    #[test]
    fn symmetric_l3_domains_smaller_than_console_keep_the_union() {
        let first = 0x0fff;
        let second = 0x0fff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, first), (32, second)], first | second),
            first | second
        );
    }

    #[test]
    fn symmetric_l3_tie_uses_the_exact_console_processor_threshold() {
        let fourteen = (1u64 << CONSOLE_PROCESSORS) - 1;
        let second_fourteen = fourteen << 16;
        assert_eq!(
            largest_cache_mask(
                &[(32, second_fourteen), (32, fourteen)],
                fourteen | second_fourteen
            ),
            fourteen
        );

        let thirteen = (1u64 << (CONSOLE_PROCESSORS - 1)) - 1;
        let second_thirteen = thirteen << 16;
        assert_eq!(
            largest_cache_mask(
                &[(32, second_thirteen), (32, thirteen)],
                thirteen | second_thirteen
            ),
            thirteen | second_thirteen
        );
    }

    #[test]
    fn unequal_l3_sizes_keep_the_largest_domain() {
        let first = 0xffff;
        let second = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, first), (96, second)], first | second),
            second
        );
    }

    #[test]
    fn a_single_largest_l3_domain_keeps_existing_selection() {
        let larger_cache = 0x0fff;
        let smaller_cache = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(
                &[(96, larger_cache), (32, smaller_cache)],
                larger_cache | smaller_cache
            ),
            larger_cache
        );
    }

    #[test]
    fn selected_l3_mask_is_limited_to_the_fastest_class() {
        let first = 0xffff;
        let fastest = 0x00ff;
        assert_eq!(largest_cache_mask(&[(96, first)], fastest), fastest);
    }

    #[test]
    fn no_l3_cache_data_returns_an_empty_mask() {
        assert_eq!(largest_cache_mask(&[], u64::MAX), 0);
    }

    #[cfg(target_arch = "x86_64")]
    fn mxcsr() -> u32 {
        let mut csr = 0u32;
        // SAFETY: reads this thread's SSE control word.
        unsafe { std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack)) };
        csr
    }

    #[cfg(target_arch = "x86_64")]
    extern "system" fn report_mxcsr(out: *mut std::ffi::c_void) -> u32 {
        let tiny = std::hint::black_box(f32::from_bits(1));
        // SAFETY: test passes a `[u32; 2]` that outlives the thread.
        unsafe { out.cast::<[u32; 2]>().write([mxcsr(), (tiny * std::hint::black_box(1.0f32)).to_bits()]) };
        7
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn ftz_daz_flushes_denormals() {
        let seen = std::thread::spawn(|| {
            super::set_ftz_daz();
            let mut seen = [0u32; 2];
            report_mxcsr((&raw mut seen).cast());
            seen
        })
        .join()
        .unwrap();
        assert_eq!(seen[0] & super::FTZ_DAZ, super::FTZ_DAZ, "mxcsr {:#x}", seen[0]);
        assert_eq!(seen[1], 0, "the denormal was kept");
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn title_threads_start_with_ftz_daz() {
        let mut seen = [0u32; 2];
        let thread = super::CreateThread(
            std::ptr::null(),
            0,
            report_mxcsr as *const std::ffi::c_void,
            (&raw mut seen).cast(),
            0,
            std::ptr::null_mut(),
        );
        assert!(!thread.is_null());
        let wait = super::host!("kernel32.dll", "WaitForSingleObject": extern "system" fn(*mut std::ffi::c_void, u32) -> u32);
        let code = super::host!("kernel32.dll", "GetExitCodeThread": extern "system" fn(*mut std::ffi::c_void, *mut u32) -> i32);
        assert_eq!(wait(thread, 10_000), 0);
        let mut exit = 0;
        assert!(code(thread, &mut exit) != 0);
        assert_eq!(exit, 7);
        if super::flush_denormals() {
            assert_eq!(seen[0] & super::FTZ_DAZ, super::FTZ_DAZ, "mxcsr {:#x}", seen[0]);
        }
        super::host!("kernel32.dll", "CloseHandle": extern "system" fn(*mut std::ffi::c_void) -> i32)(thread);
    }
}

/// Parses `LARP_DPC_SHIELD` (default OFF; `1`/`on`/`true`/`yes` enables decoupled
/// core-0 exclusion for render/submit/frame-critical threads without requiring `LARP_PLACEMENT=1`).
fn parse_dpc_shield(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        v == "1"
            || v.eq_ignore_ascii_case("on")
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
    })
}

fn dpc_shield_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_dpc_shield(std::env::var("LARP_DPC_SHIELD").ok().as_deref());
        if !on {
            tracing::info!(
                enabled = false,
                "thread placement: LARP_DPC_SHIELD off (default)"
            );
        }
        on
    })
}

/// Computes the core-0-excluded bitmask from per-core `(efficiency_class, lp_mask)`
/// entries, `better_mask` (subset of `allowed`), and `allowed`.
/// Returns `Some(shielded_mask)` iff there are `>= 4` better physical cores,
/// core 0 is among them, and removing core 0 leaves a non-empty mask.
fn compute_dpc_shield_mask(
    cores: &[(u8, u64)],
    better_mask: u64,
    allowed: u64,
) -> Option<(u64, u64)> {
    let effective = better_mask & allowed;
    let core0_mask = cores
        .iter()
        .find(|&&(_, m)| (m & 1) != 0)
        .map(|&(_, m)| m)
        .unwrap_or(1);
    if (effective & core0_mask) == 0 {
        return None;
    }
    let better_phys_cores = cores
        .iter()
        .filter(|&&(_, m)| (m & effective) != 0)
        .count();
    if better_phys_cores < 4 {
        return None;
    }
    let shielded = effective & !core0_mask;
    (shielded != 0).then_some((core0_mask, shielded))
}

/// Decoupled `LARP_DPC_SHIELD=1` core-0-excluded mask for frame-critical threads
/// (works independently without requiring `LARP_PLACEMENT=1`).
fn dpc_shield_mask() -> Option<usize> {
    static MASK: OnceLock<Option<usize>> = OnceLock::new();
    *MASK.get_or_init(|| {
        if !dpc_shield_enabled() {
            return None;
        }
        let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
        let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
        let (mut allowed, mut system) = (0usize, 0usize);
        if get(process, &mut allowed, &mut system) == 0 {
            tracing::warn!("thread placement: LARP_DPC_SHIELD=1 could not query process affinity; skipped");
            return None;
        }
        let Ok(cores) = classed_cores() else {
            tracing::info!(
                "thread placement: LARP_DPC_SHIELD on but not applied (host core topology unavailable); every thread stays where the OS puts it"
            );
            return None;
        };
        let better_mask = better().unwrap_or(allowed as u64);
        let Some((core0, shielded)) = compute_dpc_shield_mask(&cores, better_mask, allowed as u64) else {
            tracing::info!(
                "thread placement: LARP_DPC_SHIELD on but not applied (fewer than 4 better cores, or core 0 is none of them); every thread stays where the OS puts it"
            );
            return None;
        };
        tracing::info!(
            core0 = listed(core0),
            shielded = listed(shielded),
            "thread placement: LARP_DPC_SHIELD=1 active (decoupled); only render, submit and frame-critical threads leave core 0"
        );
        Some(shielded as usize)
    })
}

/// Applies `shielded_mask` to a frame-critical thread (`Render`, submit, present).
/// Uses `larp_core`'s validated live CPU-set path, intersecting with any active
/// hybrid Tier A mask and existing thread/process restrictions so the shield
/// never widens a tier or overrides user affinity. Falls back to hard affinity
/// only on non-hybrid pre-Win10 hosts where CPU-set APIs are unsupported.
fn apply_dpc_shield(thread: *mut c_void, shielded_mask: usize) {
    let plan = placement_plan();
    let target = match plan {
        PlacementPlan::HybridSoft { tier_a, .. } if tier_a != 0 => (shielded_mask as u64) & tier_a,
        _ => shielded_mask as u64,
    };
    if target == 0 {
        return;
    }
    match apply_soft_cpuset(thread, "dpc-shield", target) {
        PlacementOutcome::Applied | PlacementOutcome::TemporarilyIneligible => {}
        PlacementOutcome::Unsupported | PlacementOutcome::ApiError => {
            if !matches!(plan, PlacementPlan::HybridSoft { .. }) {
                let effective = larp_core::thread_policy::query_thread_hard_affinity(thread)
                    .map_or(target, |cur| cur & target);
                if effective != 0 {
                    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
                    let _ = set(thread, effective as usize);
                }
            }
        }
    }
}

// For `LARP_CS_SPIN_FLOOR` (`spin_floor`).
/// The processor mask shared by title-main and recording threads. On a
/// 9950X3D the process mask can span both CCDs while these threads share
/// only the V-Cache CCD.
pub(crate) fn critical_title_mask(process_mask: usize) -> usize {
    let preferred = match placement_plan() {
        PlacementPlan::HardAffinity(mask) => mask,
        PlacementPlan::HybridSoft { tier_a, .. } => tier_a,
        PlacementPlan::None => process_mask as u64,
    };
    process_mask & preferred as usize
}

fn apply_soft_cpuset(thread: *mut c_void, name: &str, target_mask: u64) -> PlacementOutcome {
    larp_core::thread_policy::apply_soft_cpuset_mask_to_thread(thread, name, target_mask)
}

#[cfg(test)]
mod dpc_shield_tests {
    use super::*;

    #[test]
    fn dpc_shield_defaults_off_and_parses_values() {
        assert!(!parse_dpc_shield(None));
        for off in ["", "0", "off", "false", "no"] {
            assert!(!parse_dpc_shield(Some(off)), "{off}");
        }
        for on in ["1", " 1 ", "on", "true", "YES"] {
            assert!(parse_dpc_shield(Some(on)), "{on}");
        }
    }

    #[test]
    fn dpc_shield_excludes_core0_smt_pair_on_8c16t_zen5() {
        // 8 physical cores x 2 SMT threads = 16 LPs (0xFFFF), core 0 = LP 0 & LP 1 (0x0003).
        let cores: Vec<(u8, u64)> = (0..8).map(|c| (0u8, 0b11u64 << (c * 2))).collect();
        let (core0, shielded) = compute_dpc_shield_mask(&cores, 0xFFFF, 0xFFFF).unwrap();
        assert_eq!(core0, 0x0003);
        assert_eq!(shielded, 0xFFFC);
    }

    #[test]
    fn dpc_shield_refuses_fewer_than_4_cores_or_core0_outside_better() {
        let small: Vec<(u8, u64)> = (0..3).map(|c| (0u8, 0b11u64 << (c * 2))).collect();
        assert_eq!(compute_dpc_shield_mask(&small, 0x3F, 0x3F), None);

        // Dual-CCD where better mask is CCD1 (bits 16..31) — core 0 is already excluded!
        let dual: Vec<(u8, u64)> = (0..16).map(|c| (0u8, 0b11u64 << (c * 2))).collect();
        assert_eq!(compute_dpc_shield_mask(&dual, 0xFFFF_0000, 0xFFFF_FFFF), None);
    }

    #[test]
    fn hybrid_3tier_placement_activates_below_14_p_lps_and_preserves_amd() {
        // 1. Core Ultra 9 185H: 6P/12T (0-1, 10-19) + 8E (2-9) + 2LP-E (20-21)
        let u185h_cores = [
            (1u8, 0b11u64 << 0),
            (0, 1u64 << 2),
            (0, 1u64 << 3),
            (0, 1u64 << 4),
            (0, 1u64 << 5),
            (0, 1u64 << 6),
            (0, 1u64 << 7),
            (0, 1u64 << 8),
            (0, 1u64 << 9),
            (1, 0b11u64 << 10),
            (1, 0b11u64 << 12),
            (1, 0b11u64 << 14),
            (1, 0b11u64 << 16),
            (1, 0b11u64 << 18),
            (0, 1u64 << 20),
            (0, 1u64 << 21),
        ];
        let u185h_l3 = [(24 * 1024 * 1024u64, (1u64 << 20) - 1)];
        let lpe_mask = (1u64 << 20) | (1u64 << 21);
        let p_mask = 0b11u64 | (0x3FFu64 << 10);
        let ring_e_mask = 0xFFu64 << 2;
        assert_eq!(
            choose_placement_plan(&u185h_cores, &u185h_l3, (1u64 << 22) - 1),
            PlacementPlan::HybridSoft {
                tier_a: p_mask | ring_e_mask,
                tier_b: p_mask | ring_e_mask,
                tier_c: ring_e_mask,
                ring_e_mask,
                lpe_mask,
                p_count: 12,
                ring_e_count: 8,
                lpe_count: 2,
            }
        );

        // 2. Core Ultra 9 285K: 8P/8T + 16E
        let mut u285k_cores = Vec::new();
        for p in 0..8u8 {
            u285k_cores.push((1u8, 1u64 << p));
        }
        for e in 0..16u8 {
            u285k_cores.push((0u8, 1u64 << (8 + e)));
        }
        let all_24 = (1u64 << 24) - 1;
        assert_eq!(
            choose_placement_plan(&u285k_cores, &[(36 * 1024 * 1024, all_24)], all_24),
            PlacementPlan::HybridSoft {
                tier_a: all_24,
                tier_b: all_24,
                tier_c: 0xFFFF << 8,
                ring_e_mask: 0xFFFF << 8,
                lpe_mask: 0,
                p_count: 8,
                ring_e_count: 16,
                lpe_count: 0,
            }
        );

        // 3. Core Ultra 5 245K: 6P/6T + 8E
        let mut u245k_cores = Vec::new();
        for p in 0..6u8 {
            u245k_cores.push((1u8, 1u64 << p));
        }
        for e in 0..8u8 {
            u245k_cores.push((0u8, 1u64 << (6 + e)));
        }
        let all_14 = (1u64 << 14) - 1;
        assert_eq!(
            choose_placement_plan(&u245k_cores, &[(24 * 1024 * 1024, all_14)], all_14),
            PlacementPlan::HybridSoft {
                tier_a: all_14,
                tier_b: all_14,
                tier_c: 0xFF << 6,
                ring_e_mask: 0xFF << 6,
                lpe_mask: 0,
                p_count: 6,
                ring_e_count: 8,
                lpe_count: 0,
            }
        );

        // 4. i5-13400: 6P/12T + 4E
        let mut i5_cores = Vec::new();
        for p in 0..6u8 {
            i5_cores.push((1u8, 0b11u64 << (p * 2)));
        }
        for e in 0..4u8 {
            i5_cores.push((0u8, 1u64 << (12 + e)));
        }
        let all_16 = (1u64 << 16) - 1;
        assert_eq!(
            choose_placement_plan(&i5_cores, &[(20 * 1024 * 1024, all_16)], all_16),
            PlacementPlan::HybridSoft {
                tier_a: all_16,
                tier_b: all_16,
                tier_c: 0xF000,
                ring_e_mask: 0xF000,
                lpe_mask: 0,
                p_count: 12,
                ring_e_count: 4,
                lpe_count: 0,
            }
        );

        // 5. Ryzen 9 9950X3D (2-CCD: 16T X3D + 16T freq): exact HardAffinity on CCD0!
        let r9950_cores: Vec<(u8, u64)> = (0..16u8).map(|c| (0u8, 0b11u64 << (c * 2))).collect();
        let r9950_l3 = [
            (96 * 1024 * 1024, 0x0000_FFFF),
            (32 * 1024 * 1024, 0xFFFF_0000),
        ];
        assert_eq!(
            choose_placement_plan(&r9950_cores, &r9950_l3, 0xFFFF_FFFF),
            PlacementPlan::HardAffinity(0x0000_FFFF)
        );

        // 6. Wide hybrid i9-14900K (8P/16T + 16E): MUST choose 3-tier HybridSoft
        // BEFORE the >=14-LP HardAffinity shortcut so Tier B workers can spill onto Ring E.
        let mut i9_14900k_cores = Vec::new();
        for p in 0..8u8 {
            i9_14900k_cores.push((1u8, 0b11u64 << (p * 2)));
        }
        for e in 0..16u8 {
            i9_14900k_cores.push((0u8, 1u64 << (16 + e)));
        }
        let all_32 = 0xFFFF_FFFFu64;
        assert_eq!(
            choose_placement_plan(&i9_14900k_cores, &[(36 * 1024 * 1024, all_32)], all_32),
            PlacementPlan::HybridSoft {
                tier_a: 0x0000_FFFF,
                tier_b: all_32,
                tier_c: 0xFFFF_0000,
                ring_e_mask: 0xFFFF_0000,
                lpe_mask: 0,
                p_count: 16,
                ring_e_count: 16,
                lpe_count: 0,
            }
        );

        // 7. Masked-off P-cores on 185H: Ring-E + LP-E must keep LP-E excluded and never promote E to P.
        assert_eq!(
            choose_placement_plan(&u185h_cores, &u185h_l3, ring_e_mask | lpe_mask),
            PlacementPlan::HybridSoft {
                tier_a: ring_e_mask,
                tier_b: ring_e_mask,
                tier_c: ring_e_mask,
                ring_e_mask,
                lpe_mask,
                p_count: 0,
                ring_e_count: 8,
                lpe_count: 2,
            }
        );
        // LP-E-only mask must yield None rather than binding onto LP-E or falling back to HardAffinity.
        assert_eq!(choose_placement_plan(&u185h_cores, &u185h_l3, lpe_mask), PlacementPlan::None);

        // 6. Ryzen 7 9800X3D (1-CCD: 8C/16T): homogeneous -> PlacementPlan::None!
        let r9800_cores: Vec<(u8, u64)> = (0..8u8).map(|c| (0u8, 0b11u64 << (c * 2))).collect();
        let r9800_l3 = [(96 * 1024 * 1024, 0xFFFF)];
        assert_eq!(
            choose_placement_plan(&r9800_cores, &r9800_l3, 0xFFFF),
            PlacementPlan::None
        );

        // 7. Title RVA tier classification: Render/Subrender -> TierA, SysDep/other -> TierB
        assert_eq!(hybrid_tier_for_title_rva(Some(0x43c_4140)), HybridTier::TierA);
        assert_eq!(hybrid_tier_for_title_rva(Some(0x23c_efb0)), HybridTier::TierA);
        assert_eq!(hybrid_tier_for_title_rva(Some(0x23c_efe0)), HybridTier::TierA);
        assert_eq!(hybrid_tier_for_title_rva(Some(0x221_c1f0)), HybridTier::TierB);
        assert_eq!(hybrid_tier_for_title_rva(None), HybridTier::TierB);
    }
}

// larp-cores: the split's decision on made-up hosts. `cargo test -p larp-hle --lib split_hosts -- --nocapture`
// prints what each kind of thread gets.
#[cfg(test)]
mod split_hosts {
    use super::{HostCore, listed, split_plan};

    /// `n` cores of `class` with `threads` hardware threads each and `l3` bytes of cache, numbered from `at`.
    fn cores(n: usize, threads: usize, class: u8, l3: u64, at: usize) -> Vec<HostCore> {
        (0..n).map(|k| HostCore { class, l3, mask: ((1u64 << threads) - 1) << (at + k * threads) }).collect()
    }

    fn all(cores: &[HostCore]) -> u64 {
        cores.iter().fold(0, |m, c| m | c.mask)
    }

    fn show(name: &str, host: &[HostCore], allowed: u64) {
        for split2 in [false, true] {
            let mode = if split2 { "split2" } else { "split" };
            match split_plan(host, allowed, split2, 8) {
                Ok(p) => {
                    assert_eq!(p.recording & p.pools, 0, "{name} {mode}: recording and pools overlap");
                    assert_eq!(p.recording & !allowed, 0);
                    assert_eq!(p.pools & !allowed, 0);
                    println!(
                        "{name:28} {mode:6}: recording {:18} pools {:24} other {:12} ({})",
                        listed(p.recording),
                        listed(p.pools),
                        listed(p.other),
                        p.said
                    );
                }
                Err(why) => println!("{name:28} {mode:6}: fast ({why})"),
            }
        }
    }

    #[test]
    fn split_hosts() {
        const MB: u64 = 1 << 20;
        let h = cores(4, 2, 0, 8 * MB, 0);
        show("4c/8t alike", &h, all(&h));
        let h = cores(6, 2, 0, 32 * MB, 0);
        show("6c/12t alike", &h, all(&h));
        let h = cores(8, 2, 0, 32 * MB, 0);
        show("8c/16t alike", &h, all(&h));
        let mut h = cores(4, 2, 0, 96 * MB, 0);
        h.extend(cores(4, 2, 0, 32 * MB, 8));
        show("8c/16t two cache classes", &h, all(&h));
        let mut h = cores(6, 2, 1, 20 * MB, 0);
        h.extend(cores(4, 1, 0, 20 * MB, 12));
        show("6+4 hybrid", &h, all(&h));
        let mut h = cores(8, 2, 1, 36 * MB, 0);
        h.extend(cores(16, 1, 0, 36 * MB, 16));
        show("8+16", &h, all(&h));
        let h = cores(4, 1, 0, 8 * MB, 0);
        show("4c/4t", &h, all(&h));
        let h = cores(2, 2, 0, 4 * MB, 0);
        show("2c/4t", &h, all(&h));
        let mut h = cores(6, 2, 1, 20 * MB, 0);
        h.extend(cores(4, 1, 0, 20 * MB, 12));
        show("6+4, process on 0-7 only", &h, 0xff);
        let mut h = cores(2, 2, 1, 12 * MB, 0);
        h.extend(cores(8, 1, 0, 12 * MB, 4));
        show("2+8", &h, all(&h));
    }

    /// The count of translating threads over made-up hosts.
    #[test]
    fn defer_hosts() {
        use super::defer_plan;
        const MB: u64 = 1 << 20;
        let mixed = |fast: usize, slow: usize| {
            let mut h = cores(fast, 2, 1, 20 * MB, 0);
            h.extend(cores(slow, 1, 0, 20 * MB, fast * 2));
            h
        };
        // (name, cores, the process's processors, recording threads, the count expected)
        let hosts: Vec<(&str, Vec<HostCore>, u64, usize, usize)> = vec![
            ("2c/2t", cores(2, 1, 0, 4 * MB, 0), u64::MAX, 8, 1),
            ("2c/4t", cores(2, 2, 0, 4 * MB, 0), u64::MAX, 8, 2),
            ("4c/4t", cores(4, 1, 0, 8 * MB, 0), u64::MAX, 8, 2),
            ("4c/8t alike", cores(4, 2, 0, 8 * MB, 0), u64::MAX, 8, 4),
            ("6c/12t alike", cores(6, 2, 0, 32 * MB, 0), u64::MAX, 8, 6),
            ("8c/16t alike", cores(8, 2, 0, 32 * MB, 0), u64::MAX, 8, 8),
            ("16c/32t alike", cores(16, 2, 0, 64 * MB, 0), u64::MAX, 8, 8),
            ("6+4 hybrid", mixed(6, 4), u64::MAX, 8, 8),
            ("6+4, process on 0-7 only", mixed(6, 4), 0xff, 8, 4),
            ("2+8", mixed(2, 8), u64::MAX, 8, 6),
            ("8+16", mixed(8, 16), u64::MAX, 8, 8),
            ("8c/16t, the title's own 5 recording threads", cores(8, 2, 0, 32 * MB, 0), u64::MAX, 5, 5),
            ("no core is the process's", cores(4, 2, 0, 8 * MB, 0), 0, 8, 1),
        ];
        for (name, host, allowed, recording, expected) in hosts {
            let (workers, said) = defer_plan(&host, allowed, recording);
            let processors = (all(&host) & allowed).count_ones() as usize;
            println!("{name:44}: {workers} translating threads ({said})");
            assert_eq!(workers, expected, "{name}");
            assert!(workers >= 1 && workers <= 8 && (workers <= processors.max(1)), "{name}");
        }
    }

    #[test]
    fn title_masks() {
        use super::{Kind, kind_of};
        assert_eq!(kind_of(1 << 8), Kind::Recording);
        assert_eq!(kind_of(0b1_1111 << 8), Kind::Recording);
        assert_eq!(kind_of(1 << 3), Kind::Pool);
        assert_eq!(kind_of(0), Kind::Other);
        assert_eq!(kind_of((1 << 14) - 1), Kind::Other);
        assert_eq!(kind_of(0xff), Kind::Pool);
        assert_eq!(kind_of(1 << 20), Kind::Other);
    }
}
