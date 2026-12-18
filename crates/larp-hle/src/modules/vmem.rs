//! The title's own `VirtualAlloc`, `VirtualFree` and `VirtualProtect` (and their `Ex`
//! forms on the title's own process), passed to the host as they are and told to the record of writable
//! title memory (`larp_tracy::writable`, `LARP_INSN_RECORD=1`).
//!
//! Without the switch the module is not among the HLE modules and the title's imports are
//! bound to the host's functions as before.
//!
//! Why the title's calls must be seen: the record answers the loader's exception handler in
//! place of a `VirtualQuery`, so it has to hear of every change of the state of the pages it
//! speaks for. `xmem` tells it of the reservations made through `XMemVirtualAlloc`; the title
//! commits, protects, decommits and releases through these three.
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use larp_tracy::writable as record;

use crate::modules::files::host;
use crate::{HleModule, hle_export};

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const PAGE_NOCACHE: u32 = 0x200;
const PAGE_WRITECOMBINE: u32 = 0x400;

/// The title's calls since the start: allocations, frees, protections.
static CALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Whether pages of this protection may be written, as the loader's handler asks it (a
/// caching modifier aside; a guard page may not).
pub(crate) fn writes(protect: u32) -> bool {
    matches!(protect & !(PAGE_NOCACHE | PAGE_WRITECOMBINE), PAGE_READWRITE | PAGE_EXECUTE_READWRITE)
}

/// The first call of a kind is said (before the host's call, whose last error stays the
/// title's to read).
fn count(which: usize, name: &str) {
    if CALLS[which].fetch_add(1, Relaxed) == 0 {
        tracing::info!("bandaid: the title's first {name}: its calls are told to the record of writable memory (LARP_INSN_RECORD=1)");
    }
}

/// The title's calls since the start, for the report.
pub fn calls() -> [u64; 3] {
    [0, 1, 2].map(|i| CALLS[i].load(Relaxed))
}

fn allocated(asked: *mut c_void, at: *mut c_void, size: usize, kind: u32, protect: u32) {
    if at.is_null() {
        return;
    }
    if kind & MEM_RESERVE != 0 || asked.is_null() {
        record::reserved(at as usize, size);
    }
    if kind & MEM_COMMIT != 0 {
        // (A commit gives pages already committed the protection it names.)
        if writes(protect) {
            record::writable(at as usize, size);
        } else {
            record::changed(at as usize, size.max(1));
        }
    }
}

fn freed(address: *mut c_void, size: usize, kind: u32, done: bool) {
    if kind & MEM_RELEASE != 0 {
        if done {
            record::released(address as usize);
        }
    } else if kind & MEM_DECOMMIT != 0 {
        // (Size 0: the whole reservation, which `address` is the base of.)
        record::changed(address as usize, size);
    }
}

fn protected(address: *mut c_void, size: usize, protect: u32, done: bool) {
    if done && writes(protect) {
        record::writable(address as usize, size);
    } else {
        // (A call that failed may have changed nothing; the record then asks again.)
        record::changed(address as usize, size.max(1));
    }
}

fn own(process: *mut c_void) -> bool {
    // The pseudo handle of the current process.
    process as isize == -1
}

pub extern "system" fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void {
    count(0, "VirtualAlloc");
    let at = host!("kernel32.dll", "VirtualAlloc": extern "system" fn(*mut c_void, usize, u32, u32) -> *mut c_void)(address, size, kind, protect);
    allocated(address, at, size, kind, protect);
    at
}

pub extern "system" fn VirtualAllocEx(process: *mut c_void, address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void {
    count(0, "VirtualAllocEx");
    let at = host!("kernel32.dll", "VirtualAllocEx": extern "system" fn(*mut c_void, *mut c_void, usize, u32, u32) -> *mut c_void)(
        process, address, size, kind, protect,
    );
    if own(process) {
        allocated(address, at, size, kind, protect);
    }
    at
}

pub extern "system" fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32 {
    count(1, "VirtualFree");
    let done = host!("kernel32.dll", "VirtualFree": extern "system" fn(*mut c_void, usize, u32) -> i32)(address, size, kind);
    freed(address, size, kind, done != 0);
    done
}

pub extern "system" fn VirtualFreeEx(process: *mut c_void, address: *mut c_void, size: usize, kind: u32) -> i32 {
    count(1, "VirtualFreeEx");
    let done = host!("kernel32.dll", "VirtualFreeEx": extern "system" fn(*mut c_void, *mut c_void, usize, u32) -> i32)(process, address, size, kind);
    if own(process) {
        freed(address, size, kind, done != 0);
    }
    done
}

pub extern "system" fn VirtualProtect(address: *mut c_void, size: usize, protect: u32, old: *mut u32) -> i32 {
    count(2, "VirtualProtect");
    let done = host!("kernel32.dll", "VirtualProtect": extern "system" fn(*mut c_void, usize, u32, *mut u32) -> i32)(address, size, protect, old);
    protected(address, size, protect, done != 0);
    done
}

pub extern "system" fn VirtualProtectEx(process: *mut c_void, address: *mut c_void, size: usize, protect: u32, old: *mut u32) -> i32 {
    count(2, "VirtualProtectEx");
    let done = host!("kernel32.dll", "VirtualProtectEx": extern "system" fn(*mut c_void, *mut c_void, usize, u32, *mut u32) -> i32)(
        process, address, size, protect, old,
    );
    if own(process) {
        protected(address, size, protect, done != 0);
    }
    done
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "vmem",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-memory-*"],
        exports: vec![
            hle_export!(VirtualAlloc),
            hle_export!(VirtualAllocEx),
            hle_export!(VirtualFree),
            hle_export!(VirtualFreeEx),
            hle_export!(VirtualProtect),
            hle_export!(VirtualProtectEx),
        ],
    }
}
