//! The kept threads of [`super::wide`] sized by the machine, its work cut
//! into smaller pieces, and helpers woken in proportion to a call's work (`LARP_WORK_BALANCE`, off by default).
//!
//! `LARP_WORK_BALANCE=1` (or `auto`) picks the mode from the host: wide with 12 or more logical processors and
//! 22 GiB or more of memory, compact otherwise; `compact` and `wide` name one. Off (unset or anything else), every
//! answer here is `None` and [`super::wide`] runs as before (`LARP_WIDE_SMALL` and the fixed [`super::WIDE_JOB`]
//! pieces). Only where the work runs changes, never what it does: every job still runs once and a call still returns
//! when all of them are done.
//!
//! How the work is told. A call is told its estimated work (`super::Work`, nanoseconds: items and
//! bytes, each with its weight, `wide_small`), so a lane is that many nanoseconds of work, its bytes weighed as a
//! copy's (100 ps a byte, `wide_small`'s `COPY_PS`): 128 KiB a lane is about 13 us; and work under `wide_small`'s
//! fan-out price still runs on the calling thread ([`request`]). Where the
//! processor-count switch (`LARP_THREADS_AUTO`, `crate::cpus`) is on, it still sizes the kept threads.

use std::sync::OnceLock;

use super::Work;

/// How wide the refresh work is spread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Workload {
    Off,
    Compact,
    Wide,
}

/// The mode of `LARP_WORK_BALANCE`, read once (an info line when it is on).
pub(crate) fn workload() -> Workload {
    static WORK: OnceLock<Workload> = OnceLock::new();
    *WORK.get_or_init(|| {
        let flag = std::env::var("LARP_WORK_BALANCE").unwrap_or_default();
        let flag = flag.trim();
        if !matches!(flag, "1" | "auto" | "compact" | "wide") {
            return Workload::Off;
        }
        let threads = std::thread::available_parallelism().map_or(4, usize::from);
        let ram = physical_memory();
        let mode = workload_for(flag, threads, ram);
        if mode != Workload::Off {
            tracing::info!(
                ?mode,
                threads,
                ram_mib = ram >> 20,
                helpers = threads_for(mode, threads),
                group_kib = group_for(mode) >> 10,
                "perf: refresh work spread in proportion to its size (LARP_WORK_BALANCE)"
            );
        }
        mode
    })
}

/// The machine's memory in bytes (0 if Windows does not say).
fn physical_memory() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data filled by GlobalMemoryStatusEx.
    let mut memory: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    memory.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: an initialized length and a writable structure.
    if unsafe { GlobalMemoryStatusEx(&mut memory) } != 0 { memory.ullTotalPhys } else { 0 }
}

fn workload_for(flag: &str, threads: usize, ram: u64) -> Workload {
    match flag {
        "compact" => Workload::Compact,
        "wide" => Workload::Wide,
        "1" | "auto" if threads >= 12 && ram >= 22 << 30 => Workload::Wide,
        "1" | "auto" => Workload::Compact,
        _ => Workload::Off,
    }
}

/// The kept threads for `processors` logical processors.
fn threads_for(mode: Workload, processors: usize) -> usize {
    match mode {
        Workload::Off => (processors / 4).clamp(2, 6),
        Workload::Compact => (processors / 4).clamp(1, 3),
        Workload::Wide => (processors / 3).clamp(2, 8),
    }
}

/// The bytes of a piece of work of the snapshots and compares.
fn group_for(mode: Workload) -> usize {
    match mode {
        Workload::Off => super::WIDE_JOB,
        Workload::Compact => 768 << 10,
        Workload::Wide => 384 << 10,
    }
}

/// The kept threads to start, with the switch on.
pub(super) fn helpers() -> Option<usize> {
    let mode = workload();
    (mode != Workload::Off)
        .then(|| threads_for(mode, std::thread::available_parallelism().map_or(16, usize::from)))
}

/// The bytes of a piece of work for the snapshots and compares ([`super::WIDE_JOB`] with the switch off).
pub(super) fn group_bytes() -> usize {
    group_for(workload())
}

/// Picoseconds of work a byte copied or compared weighs (`wide_small`'s `COPY_PS`).
const LANE_PS: u64 = 100;

/// The helpers to wake for `jobs` jobs of `work`, at most `max`: 0 runs them all on the calling thread. A lane is
/// [`LANE_PS`]-weighed bytes of the mode's target; a sixth of the jobs is a floor (many small views each cost a
/// call); the calling thread is a lane of its own. (Work under the fan-out's price, `wide_small`'s
/// `THRESHOLD_NS`, runs here: the estimate weighs each item's fixed cost, and
/// waking helpers for a few small refreshes costs more than the refreshes.)
fn request(mode: Workload, jobs: usize, work: Work, max: usize) -> usize {
    if jobs < 2 || work.0 < super::wide_small::THRESHOLD_NS {
        return 0;
    }
    let target: u64 = if mode == Workload::Compact { 256 << 10 } else { 128 << 10 };
    let lane_ns = (target * LANE_PS / 1000).max(1);
    let lanes = (work.0.div_ceil(lane_ns) as usize).max(jobs.div_ceil(6));
    lanes.saturating_sub(1).min(max).min(jobs - 1)
}

/// With the switch on, the helpers to wake for `jobs` jobs of `work` with `threads` kept; None with it off.
pub(super) fn wake(work: Work, jobs: usize, threads: usize) -> Option<usize> {
    let mode = workload();
    (mode != Workload::Off).then(|| request(mode, jobs, work, threads))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_come_from_the_host_and_off_stays_off() {
        use Workload::*;
        assert_eq!(workload_for("", 32, 64 << 30), Off);
        assert_eq!(workload_for("auto", 8, 32 << 30), Compact);
        assert_eq!(workload_for("1", 24, 16 << 30), Compact);
        assert_eq!(workload_for("auto", 16, 32 << 30), Wide);
        assert_eq!(workload_for("wide", 8, 16 << 30), Wide);
        assert_eq!(threads_for(Compact, 8), 2);
        assert_eq!(threads_for(Wide, 32), 8);
        assert_eq!(threads_for(Off, 32), 6);
    }

    #[test]
    fn helpers_scale_with_the_work_and_never_reach_the_jobs() {
        use Workload::*;
        // A few small refreshes run here.
        assert_eq!(request(Compact, 5, Work::bytes(5, 24 << 10), 3), 0);
        assert_eq!(request(Wide, 1, Work::bytes(1, 64 << 20), 8), 0);
        // A megabyte in nine pieces: most of the kept threads.
        assert!(request(Wide, 9, Work::bytes(9, 1 << 20), 8) >= 7);
        for n in 2..64 {
            for size in [0, 4096, 1 << 20, usize::MAX] {
                assert!(request(Wide, n, Work::bytes(n, size), 8) < n);
                assert!(request(Compact, n, Work::bytes(n, size), 3) <= 3);
            }
        }
    }
}
