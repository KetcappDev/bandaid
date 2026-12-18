//! Reads of title memory in place, without a call into the system (x86_64
//! builds), where we know the pages are readable before touching them.
//!
//! A refresh reads title memory through the kernel
//! (`crate::host::copy_mapped`, `ReadProcessMemory` of our own process) so
//! that a page that is not there (the runtime remapping it, a streamed
//! texture's missing mips) makes the read fail instead of faulting. That is
//! a system call per range: 19,592 a frame in the refresh phase of one run,
//! 75.9 ms with their bytes, and under Wine each one also takes the lock
//! over the process's memory map.
//!
//! Here the bytes are copied by one `rep movsb`, only where the source is
//! known readable from our own notes, decided before the copy
//! (`crate::watch::read_only_why`): every 64 KiB block of the range is
//! view memory we made read-only ourselves and the runtime has not remapped
//! since, and the copy runs while the runtime cannot remap it
//! (`crate::watch::title_memory_reading_now`). Only into memory of ours
//! (`crate::host::read_to`). Anything else (write-watched heaps, whose
//! protection is the title's; blocks open for writing; memory that is no
//! title memory, such as the thread stack beside title memory that one run
//! read through its guard page) goes through the kernel, as before.
//!
//! Two kinds of memory are read in place with the guards not asked:
//! - a range that lies whole in one of the title's heaps committed at their
//!   reservation, the write-combined heap and the coherent heaps
//!   (`crate::regions::in_committed_heap`), with nothing asked at all: the
//!   title makes each with one call that reserves and commits it readable
//!   and writable, the runtime answers the call with plain committed memory
//!   and maps no view into it (`larp_hle`, `XMemVirtualAlloc`), the
//!   title has no call that changes a protection, and it frees them only as
//!   it ends. Buffer objects' and taken buffers' bytes are read from them
//!   at every close of a lock;
//! - a range that views the runtime mapped show whole
//!   (`crate::titleviews::shown`), asked while the mapping holds still, for
//!   every reader ([`read`] says why such a view is readable).
//!
//! A vectored handler stays as a backstop: an access violation or in-page
//! error at the routine's one copy instruction sends the thread to the
//! failure return, and the kernel then reads the range. The reads above
//! expect none; one reader relies on it ([`copy_known`] of memory that
//! may be gone). Guard pages and stack overflows are not taken.

#[cfg(target_arch = "x86_64")]
std::arch::global_asm!(
    ".section .text,\"xr\"",
    ".p2align 4",
    ".globl larp_read_in_place",
    ".def larp_read_in_place; .scl 2; .type 32; .endef",
    ".seh_proc larp_read_in_place",
    "larp_read_in_place:",
    "push rdi",
    ".seh_pushreg rdi",
    "push rsi",
    ".seh_pushreg rsi",
    ".seh_endprologue",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "shr rcx, 3",
    ".globl larp_read_in_place_at",
    "larp_read_in_place_at:",
    "rep movsq",
    "mov rcx, r8",
    "and rcx, 7",
    "rep movsb",
    ".globl larp_read_in_place_end",
    "larp_read_in_place_end:",
    "xor eax, eax",
    "pop rsi",
    "pop rdi",
    "ret",
    ".globl larp_read_in_place_fault",
    "larp_read_in_place_fault:",
    "mov eax, 1",
    "pop rsi",
    "pop rdi",
    "ret",
    ".seh_endproc",
    ".p2align 4",
    ".globl larp_read_in_place_avx2",
    ".def larp_read_in_place_avx2; .scl 2; .type 32; .endef",
    ".seh_proc larp_read_in_place_avx2",
    "larp_read_in_place_avx2:",
    "push rdi",
    ".seh_pushreg rdi",
    "push rsi",
    ".seh_pushreg rsi",
    ".seh_endprologue",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    ".globl larp_read_in_place_avx2_at",
    "larp_read_in_place_avx2_at:",
    "cmp rcx, 128",
    "jb 10f",
    "11:",
    "vmovdqu ymm0, ymmword ptr [rsi]",
    "vmovdqu ymm1, ymmword ptr [rsi + 32]",
    "vmovdqu ymm2, ymmword ptr [rsi + 64]",
    "vmovdqu ymm3, ymmword ptr [rsi + 96]",
    "vmovdqu ymmword ptr [rdi], ymm0",
    "vmovdqu ymmword ptr [rdi + 32], ymm1",
    "vmovdqu ymmword ptr [rdi + 64], ymm2",
    "vmovdqu ymmword ptr [rdi + 96], ymm3",
    "add rsi, 128",
    "add rdi, 128",
    "sub rcx, 128",
    "cmp rcx, 128",
    "jae 11b",
    "10:",
    "shr rcx, 5",
    "jz 2f",
    "1:",
    "vmovdqu ymm0, ymmword ptr [rsi]",
    "vmovdqu ymmword ptr [rdi], ymm0",
    "add rsi, 32",
    "add rdi, 32",
    "dec rcx",
    "jnz 1b",
    "2:",
    "vzeroupper",
    "mov rcx, r8",
    "and rcx, 31",
    "shr rcx, 3",
    "rep movsq",
    "mov rcx, r8",
    "and rcx, 7",
    "rep movsb",
    ".globl larp_read_in_place_avx2_end",
    "larp_read_in_place_avx2_end:",
    "xor eax, eax",
    "pop rsi",
    "pop rdi",
    "ret",
    ".globl larp_read_in_place_avx2_fault",
    "larp_read_in_place_avx2_fault:",
    "vzeroupper",
    "mov eax, 1",
    "pop rsi",
    "pop rdi",
    "ret",
    ".seh_endproc",
    ".p2align 4",
    ".globl larp_read_in_place_fast",
    ".def larp_read_in_place_fast; .scl 2; .type 32; .endef",
    ".seh_proc larp_read_in_place_fast",
    "larp_read_in_place_fast:",
    ".seh_endprologue",
    "mov rax, r8",
    ".globl larp_read_in_place_fast_at",
    "larp_read_in_place_fast_at:",
    "cmp rax, 256",
    "jb 30f",
    "mov r10, rcx",
    "neg r10",
    "and r10, 31",
    "jz 40f",
    "sub rax, r10",
    "test r10b, 1",
    "jz 22f",
    "movzx r9d, byte ptr [rdx]",
    "mov byte ptr [rcx], r9b",
    "add rdx, 1",
    "add rcx, 1",
    "22:",
    "test r10b, 2",
    "jz 23f",
    "movzx r9d, word ptr [rdx]",
    "mov word ptr [rcx], r9w",
    "add rdx, 2",
    "add rcx, 2",
    "23:",
    "test r10b, 4",
    "jz 24f",
    "mov r9d, dword ptr [rdx]",
    "mov dword ptr [rcx], r9d",
    "add rdx, 4",
    "add rcx, 4",
    "24:",
    "test r10b, 8",
    "jz 25f",
    "mov r9, qword ptr [rdx]",
    "mov qword ptr [rcx], r9",
    "add rdx, 8",
    "add rcx, 8",
    "25:",
    "test r10b, 16",
    "jz 40f",
    "vmovdqu xmm0, xmmword ptr [rdx]",
    "vmovdqu xmmword ptr [rcx], xmm0",
    "add rdx, 16",
    "add rcx, 16",
    "jmp 40f",
    "30:",
    "cmp rax, 128",
    "jb 50f",
    ".p2align 4",
    "40:",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vmovdqu ymm1, ymmword ptr [rdx + 32]",
    "vmovdqu ymm2, ymmword ptr [rdx + 64]",
    "vmovdqu ymm3, ymmword ptr [rdx + 96]",
    "vmovdqu ymmword ptr [rcx], ymm0",
    "vmovdqu ymmword ptr [rcx + 32], ymm1",
    "vmovdqu ymmword ptr [rcx + 64], ymm2",
    "vmovdqu ymmword ptr [rcx + 96], ymm3",
    "add rdx, 128",
    "add rcx, 128",
    "sub rax, 128",
    "cmp rax, 128",
    "jae 40b",
    "50:",
    "test al, 64",
    "jz 52f",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vmovdqu ymm1, ymmword ptr [rdx + 32]",
    "vmovdqu ymmword ptr [rcx], ymm0",
    "vmovdqu ymmword ptr [rcx + 32], ymm1",
    "add rdx, 64",
    "add rcx, 64",
    "52:",
    "test al, 32",
    "jz 53f",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vmovdqu ymmword ptr [rcx], ymm0",
    "add rdx, 32",
    "add rcx, 32",
    "53:",
    "test al, 16",
    "jz 54f",
    "vmovdqu xmm0, xmmword ptr [rdx]",
    "vmovdqu xmmword ptr [rcx], xmm0",
    "add rdx, 16",
    "add rcx, 16",
    "54:",
    "test al, 8",
    "jz 55f",
    "mov r9, qword ptr [rdx]",
    "mov qword ptr [rcx], r9",
    "add rdx, 8",
    "add rcx, 8",
    "55:",
    "test al, 4",
    "jz 56f",
    "mov r9d, dword ptr [rdx]",
    "mov dword ptr [rcx], r9d",
    "add rdx, 4",
    "add rcx, 4",
    "56:",
    "test al, 2",
    "jz 57f",
    "movzx r9d, word ptr [rdx]",
    "mov word ptr [rcx], r9w",
    "add rdx, 2",
    "add rcx, 2",
    "57:",
    "test al, 1",
    "jz 58f",
    "movzx r9d, byte ptr [rdx]",
    "mov byte ptr [rcx], r9b",
    "58:",
    ".globl larp_read_in_place_fast_end",
    "larp_read_in_place_fast_end:",
    "vzeroupper",
    "xor eax, eax",
    "ret",
    ".globl larp_read_in_place_fast_fault",
    "larp_read_in_place_fast_fault:",
    "vzeroupper",
    "mov eax, 1",
    "ret",
    ".seh_endproc",
    ".p2align 4",
    ".globl larp_read_16_safe",
    ".def larp_read_16_safe; .scl 2; .type 32; .endef",
    ".seh_proc larp_read_16_safe",
    "larp_read_16_safe:",
    ".seh_endprologue",
    ".globl larp_read_16_safe_at",
    "larp_read_16_safe_at:",
    "movdqa xmm0, xmmword ptr [rdx]",
    "movdqa xmmword ptr [rcx], xmm0",
    ".globl larp_read_16_safe_end",
    "larp_read_16_safe_end:",
    "xor eax, eax",
    "ret",
    ".globl larp_read_16_safe_fault",
    "larp_read_16_safe_fault:",
    "mov eax, 1",
    "ret",
    ".seh_endproc",
);

#[cfg(target_arch = "x86_64")]
unsafe extern "C" {
    /// Copies `len` bytes from `src` to `dst`; 0 if done, 1 if a page
    /// faulted (part of `dst` may be written). Callers must pass non-overlapping
    /// `[src, src + len)` and `[dst, dst + len)` ranges.
    fn larp_read_in_place(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn larp_read_in_place_avx2(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn larp_read_in_place_fast(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn larp_read_16_safe(dst: *mut u8, src: *const u8) -> u32;
    /// The copy instruction range `[at, end)`, and where a fault in it goes on.
    static larp_read_in_place_at: u8;
    static larp_read_in_place_end: u8;
    static larp_read_in_place_fault: u8;
    static larp_read_in_place_avx2_at: u8;
    static larp_read_in_place_avx2_end: u8;
    static larp_read_in_place_avx2_fault: u8;
    static larp_read_in_place_fast_at: u8;
    static larp_read_in_place_fast_end: u8;
    static larp_read_in_place_fast_fault: u8;
    static larp_read_16_safe_at: u8;
    static larp_read_16_safe_end: u8;
    static larp_read_16_safe_fault: u8;
}

#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn read_in_place(dst: *mut u8, src: *const u8, len: usize) -> u32 {
    static HAS_AVX2: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let avx2 = *HAS_AVX2.get_or_init(|| std::arch::is_x86_feature_detected!("avx2"));
    let fast = avx2 && crate::w4::guest_read_fast();
    crate::w4::guest_read(len, fast);
    if fast {
        return unsafe { larp_read_in_place_fast(dst, src, len) };
    }
    // SAFETY: caller guarantees `dst` is writable for `len` bytes and VEH handler is installed.
    if avx2 && len >= 64 {
        unsafe { larp_read_in_place_avx2(dst, src, len) }
    } else {
        unsafe { larp_read_in_place(dst, src, len) }
    }
}

#[cfg(target_arch = "x86_64")]
fn install() {
    use windows_sys::Win32::Foundation::{
        EXCEPTION_ACCESS_VIOLATION, EXCEPTION_GUARD_PAGE, EXCEPTION_IN_PAGE_ERROR, NTSTATUS,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{
        AddVectoredExceptionHandler, EXCEPTION_CONTINUE_EXECUTION, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
    };
    unsafe extern "system" fn on_fault(info: *mut EXCEPTION_POINTERS) -> i32 {
        // SAFETY: the system passes the exception being dispatched and the
        // faulting thread's context.
        unsafe {
            let r = &*(*info).ExceptionRecord;
            let code = r.ExceptionCode;
            let context = &mut *(*info).ContextRecord;
            let rip = context.Rip as usize;
            let r16_at = std::ptr::addr_of!(larp_read_16_safe_at) as usize;
            let r16_end = std::ptr::addr_of!(larp_read_16_safe_end) as usize;
            if rip >= r16_at && rip < r16_end {
                if code == EXCEPTION_ACCESS_VIOLATION as NTSTATUS
                    || code == EXCEPTION_IN_PAGE_ERROR as NTSTATUS
                    || code == EXCEPTION_GUARD_PAGE as NTSTATUS
                {
                    context.Rip = std::ptr::addr_of!(larp_read_16_safe_fault) as u64;
                    return EXCEPTION_CONTINUE_EXECUTION;
                }
                return EXCEPTION_CONTINUE_SEARCH;
            }
            if code != EXCEPTION_ACCESS_VIOLATION as NTSTATUS && code != EXCEPTION_IN_PAGE_ERROR as NTSTATUS {
                return EXCEPTION_CONTINUE_SEARCH;
            }
            let at = std::ptr::addr_of!(larp_read_in_place_at) as usize;
            let end = std::ptr::addr_of!(larp_read_in_place_end) as usize;
            let avx2_at = std::ptr::addr_of!(larp_read_in_place_avx2_at) as usize;
            let avx2_end = std::ptr::addr_of!(larp_read_in_place_avx2_end) as usize;
            if rip >= at && rip < end {
                context.Rip = std::ptr::addr_of!(larp_read_in_place_fault) as u64;
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            if rip >= avx2_at && rip < avx2_end {
                context.Rip = std::ptr::addr_of!(larp_read_in_place_avx2_fault) as u64;
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            let fast_at = std::ptr::addr_of!(larp_read_in_place_fast_at) as usize;
            let fast_end = std::ptr::addr_of!(larp_read_in_place_fast_end) as usize;
            if rip >= fast_at && rip < fast_end {
                context.Rip = std::ptr::addr_of!(larp_read_in_place_fast_fault) as u64;
                return EXCEPTION_CONTINUE_EXECUTION;
            }
            EXCEPTION_CONTINUE_SEARCH
        }
    }
    static ONCE: std::sync::Once = std::sync::Once::new();
    // SAFETY: the handler reads the exception and moves only a thread that
    // faulted on our copy instruction to that routine's failure return.
    ONCE.call_once(|| unsafe {
        AddVectoredExceptionHandler(1, Some(on_fault));
    });
}

/// Ensures the `larp_read_in_place` / `larp_read_in_place_avx2` vectored
/// exception handler is installed. Must be called outside `watch::GUARDS`
/// (never install a VEH while holding `GUARDS`).
#[inline]
pub(crate) fn ensure_installed() {
    #[cfg(target_arch = "x86_64")]
    install();
}

/// Whether `rip` lies inside either copy routine (`larp_read_in_place` or
/// `larp_read_in_place_avx2`). Used by `watch`'s VEH handlers (`on_write`,
/// `on_gap`) to pass faults directly to `safecopy::on_fault` without taking
/// `GUARDS` or `SPANS` (preventing self-deadlock when `write_in_place` runs
/// under `GUARDS`).
#[inline]
pub(crate) fn is_in_place_rip(rip: u64) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let r = rip as usize;
        let at = std::ptr::addr_of!(larp_read_in_place_at) as usize;
        let end = std::ptr::addr_of!(larp_read_in_place_end) as usize;
        let avx2_at = std::ptr::addr_of!(larp_read_in_place_avx2_at) as usize;
        let avx2_end = std::ptr::addr_of!(larp_read_in_place_avx2_end) as usize;
        let fast_at = std::ptr::addr_of!(larp_read_in_place_fast_at) as usize;
        let fast_end = std::ptr::addr_of!(larp_read_in_place_fast_end) as usize;
        (r >= at && r < end) || (r >= avx2_at && r < avx2_end) || (r >= fast_at && r < fast_end)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = rip;
        false
    }
}

/// Copies `len` bytes from `src` to `dst` in userspace with VEH fault recovery.
/// Caller must have called [`ensure_installed`] outside `watch::GUARDS`, opened
/// any write guards covering `[dst, dst + len)`, and blocked concurrent view
/// remaps (`watch::title_memory_reading_now`). Returns `false` if any page
/// faulted so the caller can fall back to `host::write_mapped`.
#[inline]
pub(crate) fn write_in_place(dst: *mut u8, src: *const u8, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: `src` is a readable host slice of `len` bytes; `dst` is title
        // memory whose write guards were opened and whose remaps are held off;
        // any unexpected unmapped/read-only page faults inside
        // `[larp_read_in_place_at, end)` or `[larp_read_in_place_avx2_at, end)`
        // and returns `1` via `on_fault`.
        unsafe { read_in_place(dst, src, len) == 0 }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (dst, src, len);
        false
    }
}

/// Since the last frame-rate line, reads of title memory that went through
/// the kernel, by why, as (reads, bytes): 0 into title memory (a title
/// buffer copy), 1 unused, 2 the runtime was changing the
/// range's mapping, 3 the guards' lock was held, 4 view memory the guards
/// know but do not hold read-only now, 5 memory the guards do not keep.
pub(crate) static NOT_IN_PLACE: [[std::sync::atomic::AtomicU64; 2]; 6] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 2] }; 6];

/// Counts a read the kernel does, `why` as in [`NOT_IN_PLACE`].
pub(crate) fn not_in_place(why: usize, len: usize) {
    NOT_IN_PLACE[why][0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    NOT_IN_PLACE[why][1].fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
}

/// How a copy or fill step's first read of title memory went
/// ([`step`]); the index of a row of [`STEPS`].
pub(crate) mod how {
    /// In place: views the runtime mapped show every byte ([`super::read`]).
    pub(crate) const VIEWS: u8 = 0;
    /// In place by the guards' rule (blocks read-only by our hand).
    pub(crate) const GUARDS: u8 = 1;
    /// Done on the card (`host::copy_late`, `host::fill_late`): no
    /// read on the CPU.
    #[cfg(feature = "diagnostics")]
    pub(crate) const CARD: u8 = 2;
    /// Through the kernel: the destination is title memory (a title buffer
    /// copy on the CPU), which is only written through it.
    pub(crate) const TITLE_DST: u8 = 3;
    /// Through the kernel: views do not show every byte and the guards'
    /// rule says no.
    pub(crate) const NOT_SHOWN: u8 = 4;
    /// Through the kernel: the runtime was changing the range's mapping.
    pub(crate) const CHANGING: u8 = 5;
    /// Through the kernel: the copy in place faulted (expected never).
    pub(crate) const FAULTED: u8 = 6;
    /// In place: the source lies whole in a heap of the title's committed
    /// at its reservation, for the run ([`super::read`]).
    pub(crate) const HEAPS: u8 = 7;
    /// No read of title memory (nothing to copy, or a diagnostics copy
    /// mode).
    pub(crate) const NONE: u8 = 8;
    #[cfg(feature = "diagnostics")]
    pub(crate) const N: usize = 9;
}

/// Outside a step.
const NOT_STEP: u8 = u8::MAX;

thread_local! {
    /// In a copy or fill step: [`how::NONE`] until its first read says how
    /// it went; [`NOT_STEP`] outside one.
    static STEP: std::cell::Cell<u8> = const { std::cell::Cell::new(NOT_STEP) };
}

/// While it lives, reads of title memory on this thread are a copy or
/// fill step's ([`step`]).
pub(crate) struct Step(());

impl Step {
    /// How the step's first read went ([`how`]).
    #[cfg(feature = "diagnostics")]
    pub(crate) fn how(&self) -> u8 {
        STEP.with(|s| s.get())
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        STEP.with(|s| s.set(NOT_STEP));
    }
}

/// Reads of title memory on this thread are a copy or fill step's until
/// what it returns is dropped.
pub(crate) fn step() -> Step {
    STEP.with(|s| s.set(how::NONE));
    Step(())
}

/// Notes how a read went, if it is a step's first.
pub(crate) fn step_read(how: u8) {
    STEP.with(|s| {
        if s.get() == how::NONE {
            s.set(how);
        }
    });
}

/// Diagnostics: copy and fill steps since the last line, by producer
/// (`crate::host::StepFrom`) and [`how`] their first read went, as
/// (steps, bytes).
#[cfg(feature = "diagnostics")]
static STEPS: [[[std::sync::atomic::AtomicU64; 2]; how::N]; crate::host::StepFrom::N] =
    [const { [const { [const { std::sync::atomic::AtomicU64::new(0) }; 2] }; how::N] }; crate::host::StepFrom::N];

/// Diagnostics: counts a step of `from` of `len` bytes that went `how`.
#[cfg(feature = "diagnostics")]
pub(crate) fn count_step(from: crate::host::StepFrom, how: u8, len: usize) {
    use std::sync::atomic::Ordering::Relaxed;
    let row = &STEPS[from as usize][usize::from(how).min(how::N - 1)];
    row[0].fetch_add(1, Relaxed);
    row[1].fetch_add(len as u64, Relaxed);
}

/// Diagnostics: the steps' lines, one per producer that made steps, per
/// frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn steps_line(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    for from in crate::host::StepFrom::ALL {
        let r: Vec<[f64; 2]> = STEPS[from as usize]
            .iter()
            .map(|r| [r[0].swap(0, Relaxed) as f64 / frames, r[1].swap(0, Relaxed) as f64 / 1e6 / frames])
            .collect();
        let (steps, mb) = r.iter().fold((0.0, 0.0), |(n, b), r| (n + r[0], b + r[1]));
        if steps == 0.0 {
            continue;
        }
        let kernel: f64 = [how::TITLE_DST, how::NOT_SHOWN, how::CHANGING, how::FAULTED]
            .iter()
            .map(|&h| r[usize::from(h)][0])
            .sum();
        let f = |h: u8| {
            let r = r[usize::from(h)];
            format!("{:.0} ({:.2} MB)", r[0], r[1])
        };
        tracing::debug!(
            "  copy and fill steps per frame, {}: {steps:.0} steps, {mb:.2} MB; in place by the runtime's views {}, \
             by the guards' rule {}, in a heap committed at its reservation {}; on the card {}; through the kernel {kernel:.0}: the destination title memory {}, \
             views not showing every byte {}, the runtime changing the mapping {}, the copy in place faulted {}; \
             no read {}",
            from.name(),
            f(how::VIEWS),
            f(how::GUARDS),
            f(how::HEAPS),
            f(how::CARD),
            f(how::TITLE_DST),
            f(how::NOT_SHOWN),
            f(how::CHANGING),
            f(how::FAULTED),
            f(how::NONE),
        );
    }
}

/// Copies `len` bytes of title memory at `src` to `dst` with the routine's
/// one instruction and nothing asked first: for a source the caller knows
/// committed (the fed heap's memory, `crate::heapfeed`, shown whole by the
/// runtime's views when its card buffer was made, and reserved for the
/// run), or for one that may be gone, where a failed read is the answer
/// (a piece's system copy in the streaming allocator's arena, read by the
/// rectangle expansion at submission: `crate::draw`). False if a page
/// faulted (the vectored handler's backstop; part of `dst` may be
/// written): the caller then reads through the kernel or gives up. `dst`
/// is mapped writable memory of ours of `len` bytes.
#[repr(align(16))]
pub(crate) struct Aligned16(pub(crate) [u8; 16]);

/// Reads 16 bytes from 16-byte aligned `src` into 16-byte aligned `dst` with a single aligned
/// `movdqa` load under the VEH backstop (Intel SDM §11.1.1 16-byte atomic load guarantee).
/// When `own_memory` is `false` (a placed heap not owned by our `Memory::zeroed`), requires the
/// range to satisfy the same committed / non-`PAGE_GUARD` readability contract as [`read`]
/// (`in_committed_heap` or `titleviews::shown`/`watch::read_only_why` under
/// `title_memory_reading_now`) before touching `src`, preventing `STATUS_GUARD_PAGE_VIOLATION`.
#[cfg(target_arch = "x86_64")]
fn is_committed_readable_non_guard(src: usize, len: usize) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_EXECUTE_WRITECOPY, PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
        PAGE_WRITECOPY, VirtualQuery,
    };
    let Some(end) = src.checked_add(len) else {
        return false;
    };
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `mbi` is owned stack storage; `VirtualQuery` does not dereference `src`.
    let got = unsafe { VirtualQuery(src as *const _, &mut mbi, std::mem::size_of::<MEMORY_BASIC_INFORMATION>()) };
    if got < std::mem::size_of::<MEMORY_BASIC_INFORMATION>() || mbi.State != MEM_COMMIT {
        return false;
    }
    if (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
        return false;
    }
    const READABLE: u32 = PAGE_READONLY
        | PAGE_READWRITE
        | PAGE_WRITECOPY
        | PAGE_EXECUTE_READ
        | PAGE_EXECUTE_READWRITE
        | PAGE_EXECUTE_WRITECOPY;
    if (mbi.Protect & READABLE) == 0 {
        return false;
    }
    let region_base = mbi.BaseAddress as usize;
    let Some(region_end) = region_base.checked_add(mbi.RegionSize) else {
        return false;
    };
    src >= region_base && end <= region_end
}

pub(crate) fn read_16_aligned_safe(src: *const u8, dst: &mut Aligned16, own_memory: bool) -> bool {
    if src.is_null() || !(src as usize).is_multiple_of(16) {
        return false;
    }
    #[cfg(target_arch = "x86_64")]
    {
        install();
        if !own_memory && !is_committed_readable_non_guard(src as usize, 16) {
            return false;
        }
        // SAFETY: both `src` and `dst` are 16-byte aligned; `own_memory` is our own committed
        // `Memory::zeroed` heap and placed heaps passed `VirtualQuery` (`MEM_COMMIT`, readable,
        // non-`PAGE_GUARD`, full 16 B in region); VEH backstop handles any concurrent unmap.
        unsafe { larp_read_16_safe(dst.0.as_mut_ptr(), src) == 0 }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = own_memory;
        crate::host::read_into(src, &mut dst.0)
    }
}

pub(crate) fn copy_known(src: *const u8, dst: *mut u8, len: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        install();
        // SAFETY: `dst` is the caller's mapped writable memory of `len`
        // bytes; a fault reading the source goes to the failure return.
        unsafe { read_in_place(dst, src, len) == 0 }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (src, dst, len);
        false
    }
}

/// Copies `len` bytes of title memory at `src` to `dst` in place; false if
/// it did not (the source is not known readable, the runtime is changing
/// the range's mapping, or reads in place are off): the caller then reads
/// through the kernel. `dst` is mapped writable memory of ours of `len`
/// bytes.
///
/// A source that views the runtime mapped show whole is read in place,
/// whoever reads it. The guards' rule
/// ([`crate::watch::read_only_why`]) knows readable only what they made
/// read-only themselves; memory nothing guards would go to the kernel. A
/// view the runtime mapped and told of (`crate::titleviews::title_memory_view`) is
/// committed (`xmem` commits a reserved section's pages before it tells;
/// under Wine the section is committed whole) and read-write, or read-only
/// by the guards' hand; it stays so until the runtime changes the mapping,
/// which it does only under [`crate::watch::title_memory_remapping`] and
/// after taking the view out of the table
/// ([`crate::watch::title_memory_remapped`]). The read holds
/// [`crate::watch::title_memory_reading_now`] across the question and the
/// copy, so a view found there stays mapped until the bytes are read.
///
/// What it assumes, as the guards do: the title changes view memory's
/// mapping and protection only through the runtime. If not, the copy
/// faults, the vectored handler sends it to the failure return, and the
/// kernel reads the range (counted as "the copy faulted").
pub(crate) fn read(src: *const u8, dst: *mut u8, len: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        install();
        // A heap the title committed at its reservation: no view of the
        // runtime's, so nothing there is remapped or guarded and neither is
        // asked.
        if crate::regions::in_committed_heap(src as usize, len) {
            // SAFETY: `dst` is the caller's mapped writable memory of `len`
            // bytes; the source is committed readable memory of the
            // title's for the run (a fault goes to the failure return).
            let done = crate::vmcalls::timed(
                || unsafe { read_in_place(dst, src, len) } == 0,
                |_| crate::vmcalls::Vm::ReadInPlace,
            );
            step_read(if done { how::HEAPS } else { how::FAULTED });
            return done;
        }
        // While the runtime cannot change what the range shows; if it is
        // changing it now, the kernel reads it (and waits for it there).
        let Some(_held) = crate::watch::title_memory_reading_now(src as usize, len) else {
            not_in_place(2, len);
            step_read(how::CHANGING);
            return false;
        };
        // A source that views the runtime mapped show whole, asked while
        // the mapping holds still: a step's or any other reader's.
        let shown = crate::titleviews::shown(src as usize, len);
        let taken = if shown {
            how::VIEWS
        } else {
            // Known readable, asked while the mapping holds still.
            let why = crate::watch::read_only_why(src as usize, len);
            if why != 0 {
                not_in_place(2 + usize::from(why), len);
                step_read(how::NOT_SHOWN);
                return false;
            }
            how::GUARDS
        };
        // SAFETY: `dst` is the caller's mapped writable memory of `len`
        // bytes; the source's pages are committed and read-only by our
        // hand, or shown by views the runtime mapped committed, and stay
        // committed while `_held` is held.
        let done = crate::vmcalls::timed(
            || unsafe { read_in_place(dst, src, len) } == 0,
            |_| crate::vmcalls::Vm::ReadInPlace,
        );
        step_read(if done { taken } else { how::FAULTED });
        done
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (src, dst, len);
        false
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    /// Verifies that BOTH the scalar (`< 64 B`, `larp_read_in_place`) and AVX2
    /// (`>= 64 B`, `larp_read_in_place_avx2`) paths cleanly recover via VEH
    /// without deadlocking when `write_in_place` faults on `PAGE_NOACCESS`
    /// while `watch::our_write` holds `watch::GUARDS`.
    static DISPATCH_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn write_in_place_faults_cleanly_under_our_write_both_scalar_and_avx2() {
        let _guard = DISPATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        ensure_installed();
        // SAFETY: allocates a private 64 KiB `PAGE_NOACCESS` region and frees it at end of test.
        let noaccess = unsafe { VirtualAlloc(std::ptr::null(), 64 << 10, MEM_RESERVE | MEM_COMMIT, PAGE_NOACCESS) } as *mut u8;
        assert!(!noaccess.is_null(), "VirtualAlloc PAGE_NOACCESS failed");
        let rw = unsafe { VirtualAlloc(std::ptr::null(), 64 << 10, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as *mut u8;
        assert!(!rw.is_null(), "VirtualAlloc PAGE_READWRITE failed");

        // Trigger watch VEH installation outside our_write so both on_write and on_gap can fire.
        let _remap = crate::watch::title_memory_remapping(noaccess as usize, 64 << 10);
        drop(_remap);

        let small_src = [0xA5u8; 32];
        let large_src = [0x5Au8; 256];

        // Writing into PAGE_NOACCESS while `our_write` holds `GUARDS` MUST return false
        // (handled by `safecopy::on_fault`, skipped by `watch::on_write`/`on_gap`) and never deadlock.
        let (small_ok, large_ok) = crate::watch::our_write(noaccess as usize, 64 << 10, || {
            let a = write_in_place(noaccess, small_src.as_ptr(), small_src.len());
            let b = write_in_place(noaccess, large_src.as_ptr(), large_src.len());
            (a, b)
        });
        assert!(!small_ok, "scalar (<64B) write_in_place into PAGE_NOACCESS must fault cleanly");
        assert!(!large_ok, "AVX2 (>=64B) write_in_place into PAGE_NOACCESS must fault cleanly");

        // Writing into writable memory succeeds on both scalar and AVX2 paths.
        let (rw_small, rw_large) = crate::watch::our_write(rw as usize, 64 << 10, || {
            let a = write_in_place(rw, small_src.as_ptr(), small_src.len());
            let b = write_in_place(unsafe { rw.add(64) }, large_src.as_ptr(), large_src.len());
            (a, b)
        });
        assert!(rw_small);
        assert!(rw_large);
        unsafe {
            assert_eq!(std::slice::from_raw_parts(rw, 32), &small_src);
            assert_eq!(std::slice::from_raw_parts(rw.add(64), 256), &large_src);
            VirtualFree(noaccess.cast(), 0, MEM_RELEASE);
            VirtualFree(rw.cast(), 0, MEM_RELEASE);
        }
    }

    const PAGE: usize = 4096;

    struct Fenced {
        base: *mut u8,
        pages: usize,
    }

    impl Fenced {
        fn new(pages: usize) -> Self {
            use windows_sys::Win32::System::Memory::{
                MEM_COMMIT, MEM_RESERVE, PAGE_NOACCESS, PAGE_READWRITE, VirtualAlloc, VirtualProtect,
            };
            let all = (pages + 1) * PAGE;
            let base = unsafe { VirtualAlloc(std::ptr::null(), all, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as *mut u8;
            assert!(!base.is_null());
            let mut old = 0;
            assert!(unsafe { VirtualProtect(base.add(pages * PAGE).cast(), PAGE, PAGE_NOACCESS, &mut old) } != 0);
            Self { base, pages }
        }

        fn ending(&self, len: usize) -> *mut u8 {
            unsafe { self.base.add(self.pages * PAGE - len) }
        }

        fn open(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.base, self.pages * PAGE) }
        }
    }

    impl Drop for Fenced {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
            unsafe { VirtualFree(self.base.cast(), 0, MEM_RELEASE) };
        }
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i.wrapping_mul(131) >> 3) as u8 ^ 0x5C).collect()
    }

    fn has_avx2() -> bool {
        std::arch::is_x86_feature_detected!("avx2")
    }

    #[test]
    fn the_fast_copy_writes_each_byte_asked_and_no_other() {
        if !has_avx2() {
            return;
        }
        let source = pattern(8192);
        let lens = (0..=700).chain([1023, 1024, 1025, 4095, 4096, 4097, 6000]);
        for len in lens {
            for dst_at in (0..40).step_by(if len > 700 { 7 } else { 1 }) {
                let src_at = (dst_at * 5 + len) % 37;
                let mut got = vec![0xEEu8; len + 96];
                let mut want = got.clone();
                want[dst_at..dst_at + len].copy_from_slice(&source[src_at..src_at + len]);
                let failed = unsafe { larp_read_in_place_fast(got.as_mut_ptr().add(dst_at), source.as_ptr().add(src_at), len) };
                assert_eq!(failed, 0);
                assert!(got == want, "len {len} dst {dst_at} src {src_at}");
            }
        }
    }

    #[test]
    fn the_fast_copy_touches_nothing_past_its_ranges_and_fails_cleanly_past_them() {
        if !has_avx2() {
            return;
        }
        ensure_installed();
        let mut from = Fenced::new(2);
        let mut to = Fenced::new(2);
        let bytes = pattern(2 * PAGE);
        from.open().copy_from_slice(&bytes);
        let mut ours = vec![0u8; 2 * PAGE + 64];
        for len in (1..=600).chain([1024, 4096, 4097, 8000]) {
            let src = from.ending(len);
            ours.fill(0xEE);
            assert_eq!(unsafe { larp_read_in_place_fast(ours.as_mut_ptr().add(3), src, len) }, 0, "len {len}");
            assert!(ours[3..3 + len] == bytes[2 * PAGE - len..], "len {len}");
            assert!(ours[..3].iter().chain(&ours[3 + len..]).all(|&b| b == 0xEE), "len {len}");
            to.open().fill(0xEE);
            let dst = to.ending(len);
            assert_eq!(unsafe { larp_read_in_place_fast(dst, bytes.as_ptr().add(1), len) }, 0, "len {len}");
            let written = to.open();
            assert!(written[2 * PAGE - len..] == bytes[1..1 + len], "len {len}");
            assert!(written[..2 * PAGE - len].iter().all(|&b| b == 0xEE), "len {len}");
            for over in [1, 9, 40] {
                let read_over = unsafe { larp_read_in_place_fast(ours.as_mut_ptr(), from.ending(len).add(over), len) };
                assert_eq!(read_over, 1, "a read {over} past the source, len {len}");
                let write_over = unsafe { larp_read_in_place_fast(to.ending(len).add(over), bytes.as_ptr(), len) };
                assert_eq!(write_over, 1, "a write {over} past the destination, len {len}");
            }
        }
    }

    #[test]
    fn the_fast_copy_is_the_readers_copy_when_asked_and_faults_cleanly_under_our_write() {
        if !has_avx2() {
            return;
        }
        let _w4_guard = crate::w4::TEST_GATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = DISPATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let was_stats = crate::w4::set_stats(true);
        ensure_installed();
        let mut from = Fenced::new(1);
        let mut to = Fenced::new(1);
        let bytes = pattern(PAGE);
        from.open().copy_from_slice(&bytes);
        let _remap = crate::watch::title_memory_remapping(to.base as usize, 2 * PAGE);
        drop(_remap);
        let (reads, fast) = (crate::w4::Count::GuestReads, crate::w4::Count::GuestReadsFast);
        for on in [false, true] {
            let was = crate::w4::set_guest_read_fast(on);
            let before = [crate::w4::counted(reads), crate::w4::counted(fast)];
            let mut ours = vec![0u8; PAGE];
            for len in [1, 24, 63, 64, 200, 256, 300, 1000] {
                assert!(copy_known(from.ending(len), ours.as_mut_ptr(), len));
                assert!(ours[..len] == bytes[PAGE - len..]);
                assert!(!copy_known(from.ending(len).wrapping_add(1), ours.as_mut_ptr(), len), "len {len}");
                let at = to.ending(len);
                let (over, inside) = crate::watch::our_write(to.base as usize, 2 * PAGE, || {
                    (write_in_place(at.wrapping_add(1), bytes.as_ptr(), len), write_in_place(at, bytes.as_ptr(), len))
                });
                assert!(inside && !over, "len {len}");
                assert!(to.open()[PAGE - len..] == bytes[..len]);
            }
            let counted = [crate::w4::counted(reads) - before[0], crate::w4::counted(fast) - before[1]];
            crate::w4::set_guest_read_fast(was);
            assert_eq!(counted, [32, if on { 32 } else { 0 }]);
        }
        crate::w4::set_stats(was_stats);
    }

    #[test]
    fn stage2_rrhit_cbv_guide_dims_under_guest_read_fast_and_guard_page_tail() {
        let _w4_guard = crate::w4::TEST_GATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _guard = DISPATCH_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        ensure_installed();

        struct GateRestore {
            was_stats: bool,
            was_fast: bool,
        }
        impl Drop for GateRestore {
            fn drop(&mut self) {
                crate::w4::set_guest_read_fast(self.was_fast);
                crate::w4::set_stats(self.was_stats);
            }
        }
        let _gate_restore = GateRestore {
            was_stats: crate::w4::set_stats(true),
            was_fast: crate::w4::set_guest_read_fast(false),
        };

        let mut fenced = Fenced::new(1);
        let base = fenced.base as usize;
        // Register the readable page in `titleviews` so `host::read_into` -> `safecopy::read`
        // takes the in-place fast copy path (`larp_read_in_place_fast` when `GUEST_READ_FAST=1`).
        struct ViewCleanup(usize, usize);
        impl Drop for ViewCleanup {
            fn drop(&mut self) {
                crate::titleviews::views_gone(self.0, self.1);
            }
        }
        crate::titleviews::title_memory_view(base, PAGE, 0x57A6_E200, 0);
        let _view_cleanup = ViewCleanup(base, PAGE);

        #[repr(align(32))]
        struct CbvSlots([[u32; 8]; 4]);
        let mut cbv_slots = CbvSlots([[0; 8]; 4]);
        let cb_handle = (&raw mut cbv_slots.0[0]) as u64;

        let bind_cbv = |addr: u64, size: u32| {
            let desc = [addr as u32, (addr >> 32) as u32, size, 0];
            crate::descriptor::create_cbv(std::ptr::null_mut(), &desc, cb_handle);
            let crate::descriptor::View::Constant(got_addr, got_size) =
                crate::descriptor::view_safe(cb_handle, true).expect("CBV recorded")
            else {
                panic!("expected View::Constant");
            };
            (got_addr, got_size)
        };

        let cases: &[([u32; 2], [f32; 2], [u32; 2])] = &[
            ([2688, 1560], [2688.0, 1560.0], [2688, 1560]),
            ([3840, 2160], [3840.0, 2160.0], [3840, 2160]),
            ([1920, 1080], [960.0, 540.0], [960, 540]),
        ];

        let (reads, fast) = (crate::w4::Count::GuestReads, crate::w4::Count::GuestReadsFast);
        for fast_on in [false, true] {
            crate::w4::set_guest_read_fast(fast_on);

            for &(src_size, dims, expected_active) in cases {
                let mut pair = [0u8; 8];
                pair[0..4].copy_from_slice(&dims[0].to_le_bytes());
                pair[4..8].copy_from_slice(&dims[1].to_le_bytes());

                // 1) Interior aligned CBV address: verify per-call fast-path delta directly.
                fenced.open()[64..72].copy_from_slice(&pair);
                let (addr, sz) = bind_cbv((base + 64) as u64, 256);
                let b0 = [crate::w4::counted(reads), crate::w4::counted(fast)];
                let got = crate::rrhit::read_cbv_refl_size(addr, sz);
                let d0 = [crate::w4::counted(reads) - b0[0], crate::w4::counted(fast) - b0[1]];
                assert_eq!(got, Some(dims), "interior CBV read failed (fast={fast_on})");
                if has_avx2() {
                    assert_eq!(d0, [1, u64::from(fast_on)], "interior CBV read-path delta mismatch (fast={fast_on})");
                }
                assert_eq!(
                    crate::rrhit::resolve_active_size(src_size, got, Some(src_size)),
                    Some(expected_active),
                );

                // 2) Exact guard-page tail boundary (`page_end - 8`): 8 readable bytes flush against PAGE_NOACCESS.
                fenced.open()[PAGE - 8..PAGE].copy_from_slice(&pair);
                let tail_addr = fenced.ending(8) as u64;
                let (addr, sz) = bind_cbv(tail_addr, 8);
                let b1 = [crate::w4::counted(reads), crate::w4::counted(fast)];
                let got = crate::rrhit::read_cbv_refl_size(addr, sz);
                let d1 = [crate::w4::counted(reads) - b1[0], crate::w4::counted(fast) - b1[1]];
                assert_eq!(got, Some(dims), "guard-page tail CBV read failed (fast={fast_on})");
                if has_avx2() {
                    assert_eq!(d1, [1, u64::from(fast_on)], "guard-page tail CBV read-path delta mismatch (fast={fast_on})");
                }
                assert_eq!(
                    crate::rrhit::resolve_active_size(src_size, got, Some(src_size)),
                    Some(expected_active),
                );
            }

            // 3) Straddling / past guard-page boundary must fault cleanly and feed its actual `None`
            //    result into `resolve_active_size` to suppress ambiguous full-res guides.
            for over in [1usize, 4, 7, 8] {
                let bad_addr = fenced.ending(8).wrapping_add(over) as u64;
                let (addr, sz) = bind_cbv(bad_addr, 256);
                let got = crate::rrhit::read_cbv_refl_size(addr, sz);
                assert_eq!(
                    got,
                    None,
                    "straddling guard-page CBV read +{over} must fail cleanly (fast={fast_on})"
                );
                assert_eq!(
                    crate::rrhit::resolve_active_size([2688, 1560], got, Some([2688, 1560])),
                    None,
                );
                // Also verify direct `copy_known` across the guard boundary under `GUEST_READ_FAST`.
                let mut scratch = [0u8; 8];
                assert!(
                    !copy_known(bad_addr as *const u8, scratch.as_mut_ptr(), 8),
                    "copy_known +{over} must fault cleanly (fast={fast_on})"
                );
            }

            // 4) Null / undersized CBV guard rails.
            assert_eq!(crate::rrhit::read_cbv_refl_size(0, 256), None);
            assert_eq!(crate::rrhit::read_cbv_refl_size((base + 64) as u64, 7), None);
        }
    }

    #[test]
    fn read_16_safe_catches_guard_page_toctou_without_terminating() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_GUARD, PAGE_READWRITE, VirtualAlloc,
            VirtualFree, VirtualProtect,
        };
        ensure_installed();
        let page = unsafe { VirtualAlloc(std::ptr::null(), PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        assert!(!page.is_null());
        let mut old = 0u32;
        assert!(unsafe { VirtualProtect(page, PAGE, PAGE_READWRITE | PAGE_GUARD, &mut old) } != 0);
        // Simulate a concurrent VirtualProtect(PAGE_GUARD) landing after VirtualQuery:
        // calling `larp_read_16_safe` directly must catch EXCEPTION_GUARD_PAGE and return 1.
        let mut dst = Aligned16([0u8; 16]);
        let rc = unsafe { larp_read_16_safe(dst.0.as_mut_ptr(), page.cast()) };
        assert_eq!(rc, 1, "larp_read_16_safe must catch EXCEPTION_GUARD_PAGE cleanly");
        unsafe { VirtualFree(page, 0, MEM_RELEASE) };
    }

    #[test]
    #[ignore = "timing"]
    fn guest_read_cost() {
        assert!(has_avx2());
        let source = pattern(1 << 16);
        let mut ours = vec![0u8; (1 << 16) + 64];
        let sizes = [8usize, 24, 48, 64, 96, 128, 200, 256, 384, 512, 1024, 2048, 4096, 16384];
        let ns = |fast: bool, size: usize, dst_at: usize, ours: &mut [u8]| {
            let rounds = (64 << 20) / size.max(64);
            let mut samples: Vec<f64> = (0..5)
                .map(|_| {
                    let started = std::time::Instant::now();
                    for round in 0..rounds {
                        let src = unsafe { source.as_ptr().add(round & 7) };
                        let dst = unsafe { ours.as_mut_ptr().add(dst_at) };
                        let failed = unsafe {
                            if fast {
                                larp_read_in_place_fast(dst, src, size)
                            } else if size >= 64 {
                                larp_read_in_place_avx2(dst, src, size)
                            } else {
                                larp_read_in_place(dst, src, size)
                            }
                        };
                        assert_eq!(std::hint::black_box(failed), 0);
                    }
                    started.elapsed().as_nanos() as f64 / rounds as f64
                })
                .collect();
            samples.sort_by(f64::total_cmp);
            samples[2]
        };
        let mut sums = [0.0; 2];
        for size in sizes {
            for dst_at in [0, 13] {
                let (base, fast) = (ns(false, size, dst_at, &mut ours), ns(true, size, dst_at, &mut ours));
                sums[0] += base;
                sums[1] += fast;
                println!("W4_GUEST_READ size={size} dst_at={dst_at} base_ns={base:.2} fast_ns={fast:.2}");
            }
        }
        println!("W4_GUEST_READ_SUM base_ns={:.2} fast_ns={:.2}", sums[0], sums[1]);
    }
}
