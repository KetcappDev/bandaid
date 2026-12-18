//! Alternative versions of two of the engine levers in `rage_opt`: each runs
//! in place of the main one when its switch is set to 1, and the main one runs as before when it is unset.
//!
//! - `LARP_PSO_CACHE=1`: a per-thread 2-way 256-entry L1 cache over `0xb5a5d0` (PSO lookup), keyed on the
//!   descriptor's words, refreshed every 128 frames ([`bump_frame_epoch`]) and at any resize of the title's table.
//! - `LARP_CAS_TO_LOCK_ADD=1`: the verified `+-0x4000000` `lock cmpxchg` retry loops on `[grcContext + 0x12198]`,
//!   found by a scan of the title's code, become one `lock add` each.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind, Register};
use larp_pe::ImageInfo;

const PSO_LOOKUP_RVA: usize = 0x00b5_a5d0;
/// `push r15; push r14; push r13` (6 bytes, 0 RIP-relative operands).
const PSO_LOOKUP_PROLOGUE: [u8; 6] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55];
/// Global fallback u16 read when `[desc + 0x1f] == 0`.
const PSO_FALLBACK_U16_RVA: usize = 0x09dd_6f40;
/// Global PSO hash table capacity (`u32`) and data pointer (`usize`).
const PSO_TABLE_CAP_RVA: usize = 0x075d_5ad8;
const PSO_TABLE_PTR_RVA: usize = 0x075d_5ae0;

static TITLE_BASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_PSO_LOOKUP: AtomicUsize = AtomicUsize::new(0);
static FRAME_EPOCH: AtomicU64 = AtomicU64::new(1);

/// Switch reading for these levers: on only when set to 1 (or true, on, yes).
pub(super) fn env_on(name: &str) -> bool {
    matches!(std::env::var(name).ok().as_deref().map(str::trim), Some("1" | "true" | "on" | "yes"))
}

/// Bumped once per render frame from `subrender.rs` so thread-local caches
/// periodically refresh on epoch boundaries without per-frame memset cost.
pub(super) fn bump_frame_epoch() {
    FRAME_EPOCH.fetch_add(1, Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// 3A: Per-thread 2-way 256-entry L1 PSO cache over `0xb5a5d0`
// ---------------------------------------------------------------------------

const PSO_SETS: usize = 128;

#[derive(Clone, Copy)]
struct PsoEntry {
    k0: u64,
    k1: u64,
    k2: u64,
    pso: usize,
    tag: u64,
}

impl Default for PsoEntry {
    fn default() -> Self {
        Self {
            k0: 0,
            k1: 0,
            k2: 0,
            pso: 0,
            tag: 0,
        }
    }
}

struct PsoCache {
    sets: [[PsoEntry; 2]; PSO_SETS],
    lru: [u8; PSO_SETS],
    last_ptr: usize,
    last_cap: u32,
    last_bucket: u64,
    epoch_tag: u64,
}

impl PsoCache {
    fn new() -> Self {
        Self {
            sets: [[PsoEntry::default(); 2]; PSO_SETS],
            lru: [0; PSO_SETS],
            last_ptr: 0,
            last_cap: 0,
            last_bucket: u64::MAX,
            epoch_tag: 1,
        }
    }

    #[inline(always)]
    fn validate(&mut self, table_ptr: usize, table_cap: u32, bucket: u64) -> u64 {
        if self.last_ptr != table_ptr
            || self.last_cap != table_cap
            || self.last_bucket != bucket
        {
            self.last_ptr = table_ptr;
            self.last_cap = table_cap;
            self.last_bucket = bucket;
            self.epoch_tag = self.epoch_tag.wrapping_add(1);
            if self.epoch_tag == 0 {
                for set in &mut self.sets {
                    set[0].tag = 0;
                    set[1].tag = 0;
                }
                self.epoch_tag = 1;
            }
        }
        self.epoch_tag
    }
}

thread_local! {
    static TL_PSO_CACHE: UnsafeCell<PsoCache> = UnsafeCell::new(PsoCache::new());
}

#[inline(always)]
fn pso_set_index(k0: u64, k1: u64, k2: u64) -> usize {
    let mut h = k0
        ^ k1.wrapping_mul(0x9e37_79b9_7f4a_7c15)
        ^ k2.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 32;
    h ^= h >> 16;
    (h as usize) & (PSO_SETS - 1)
}

unsafe extern "C" fn hook_pso_lookup(desc: *const u8, sync_compile: u8) -> usize {
    let orig: unsafe extern "C" fn(*const u8, u8) -> usize =
        unsafe { std::mem::transmute(ORIG_PSO_LOOKUP.load(Ordering::Relaxed)) };
    if desc.is_null() {
        return unsafe { orig(desc, sync_compile) };
    }
    let prog = unsafe { (desc as *const *const u8).read() };
    if prog.is_null() {
        return unsafe { orig(desc, sync_compile) };
    }
    // Match `0xb5a5fc..0xb5ad06`: fast path iff `desc[+8] == null` OR `prog[+8] == null`
    // OR `(prog[+8][+0x56] & 0x10) != 0` (otherwise `0x53c46c0` hashes extra vertex layout).
    let extra = unsafe { (desc.add(8) as *const *const u8).read() };
    if !extra.is_null() {
        let prog8 = unsafe { (prog.add(8) as *const *const u8).read() };
        if !prog8.is_null() && unsafe { (*prog8.add(0x56) & 0x10) == 0 } {
            return unsafe { orig(desc, sync_compile) };
        }
    }

    let base = TITLE_BASE.load(Ordering::Relaxed);
    let k0 = unsafe { (prog.add(0x68) as *const u64).read() };
    let mut k1 = unsafe { (desc.add(0x10) as *const u64).read_unaligned() };
    let k2 = unsafe { (desc.add(0x18) as *const u64).read_unaligned() };
    // Match `0xb5a691: and ecx, 0x7f` on `[desc + 0x15]` (byte 5 of k1).
    k1 &= !(0x80u64 << 40);
    // Match `0xb5a607..0xb5a63f`: when `[desc + 0x1f] == 0`, replace `[desc + 0x12..0x14]`
    // with the live global fallback `u16` at `base + 0x9dd6f40`.
    if (k2 >> 56) as u8 == 0 {
        let fb = unsafe { ((base + PSO_FALLBACK_U16_RVA) as *const u16).read_volatile() } as u64;
        k1 = (k1 & !0x0000_0000_FFFF_0000) | (fb << 16);
    }

    let table_cap = unsafe { ((base + PSO_TABLE_CAP_RVA) as *const u32).read_volatile() };
    let table_ptr = unsafe { ((base + PSO_TABLE_PTR_RVA) as *const usize).read_volatile() };
    if table_cap == 0 || table_ptr == 0 {
        return unsafe { orig(desc, sync_compile) };
    }
    // Refresh periodically every 128 frames (~2.5s) AND immediately on any table resize/rehash.
    let bucket = FRAME_EPOCH.load(Ordering::Relaxed) >> 7;
    let set_idx = pso_set_index(k0, k1, k2);

    let hit = TL_PSO_CACHE.with(|cell| {
        let cache = unsafe { &mut *cell.get() };
        let cur_tag = cache.validate(table_ptr, table_cap, bucket);
        let set = &cache.sets[set_idx];
        if set[0].tag == cur_tag && set[0].k0 == k0 && set[0].k1 == k1 && set[0].k2 == k2 {
            cache.lru[set_idx] = 1;
            return set[0].pso;
        }
        if set[1].tag == cur_tag && set[1].k0 == k0 && set[1].k1 == k1 && set[1].k2 == k2 {
            cache.lru[set_idx] = 0;
            return set[1].pso;
        }
        0
    });
    if hit != 0 {
        return hit;
    }

    let pso = unsafe { orig(desc, sync_compile) };
    if pso != 0 {
        // Re-read table identity in case `orig` grew/rehashed the global PSO table.
        let new_cap = unsafe { ((base + PSO_TABLE_CAP_RVA) as *const u32).read_volatile() };
        let new_ptr = unsafe { ((base + PSO_TABLE_PTR_RVA) as *const usize).read_volatile() };
        if new_cap != 0 && new_ptr != 0 {
            TL_PSO_CACHE.with(|cell| {
                let cache = unsafe { &mut *cell.get() };
                let cur_tag = cache.validate(new_ptr, new_cap, bucket);
                let way = (cache.lru[set_idx] & 1) as usize;
                cache.sets[set_idx][way] = PsoEntry {
                    k0,
                    k1,
                    k2,
                    pso,
                    tag: cur_tag,
                };
                cache.lru[set_idx] = (way ^ 1) as u8;
            });
        }
    }
    pso
}

pub(super) fn install_pso_cache(base: usize) {
    if !env_on("LARP_PSO_CACHE") {
        tracing::info!("rage_opt: PSO cache disabled (LARP_PSO_CACHE=0)");
        return;
    }
    TITLE_BASE.store(base, Ordering::Relaxed);
    let target = base + PSO_LOOKUP_RVA;
    match unsafe {
        larp_loader::detour(
            target,
            &PSO_LOOKUP_PROLOGUE,
            &[],
            hook_pso_lookup as *const () as usize,
            &ORIG_PSO_LOOKUP,
        )
    } {
        Ok(()) => tracing::info!(
            target = format_args!("{PSO_LOOKUP_RVA:#x}"),
            sets = PSO_SETS,
            ways = 2,
            "rage_opt: per-thread L1 PSO cache installed (LARP_PSO_CACHE=1)"
        ),
        Err(e) => tracing::warn!("rage_opt: PSO cache skipped: {e}"),
    }
}

// ---------------------------------------------------------------------------
// 3B: Replace `+-0x4000000` `lock cmpxchg` CAS retry loops with `lock add`
// ---------------------------------------------------------------------------

fn reg64_index(reg: Register) -> Option<u8> {
    match reg {
        Register::RAX => Some(0),
        Register::RCX => Some(1),
        Register::RDX => Some(2),
        Register::RBX => Some(3),
        Register::RSP => Some(4),
        Register::RBP => Some(5),
        Register::RSI => Some(6),
        Register::RDI => Some(7),
        Register::R8 => Some(8),
        Register::R9 => Some(9),
        Register::R10 => Some(10),
        Register::R11 => Some(11),
        Register::R12 => Some(12),
        Register::R13 => Some(13),
        Register::R14 => Some(14),
        Register::R15 => Some(15),
        _ => None,
    }
}

/// Encodes `lock add dword ptr [base_reg], delta` (7 to 9 bytes).
fn encode_lock_add_mem32(base_reg: u8, delta: i32) -> Vec<u8> {
    let hi = (base_reg >> 3) & 1;
    let lo = base_reg & 7;
    let mut out = Vec::with_capacity(9);
    out.push(0xF0); // LOCK
    if hi != 0 {
        out.push(0x41); // REX.B
    }
    out.push(0x81); // ADD r/m32, imm32 (/0)
    if lo == 4 {
        // [rsp] / [r12] requires SIB 0x24
        out.push(0x04);
        out.push(0x24);
    } else if lo == 5 {
        // [rbp] / [r13] requires mod=01 disp8=0
        out.push(0x45);
        out.push(0x00);
    } else {
        out.push(lo); // mod=00, reg=0, rm=lo
    }
    out.extend_from_slice(&delta.to_le_bytes());
    out
}

fn fill_nops(mut dst: &mut [u8]) {
    const NOPS: [&[u8]; 9] = [
        &[0x90],
        &[0x66, 0x90],
        &[0x0F, 0x1F, 0x00],
        &[0x0F, 0x1F, 0x40, 0x00],
        &[0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x44, 0x00, 0x00],
        &[0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00],
        &[0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
        &[0x66, 0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00],
    ];
    while !dst.is_empty() {
        let take = dst.len().min(9);
        dst[..take].copy_from_slice(NOPS[take - 1]);
        dst = &mut dst[take..];
    }
}

pub(super) fn install_cas_to_lock_add(base: usize, info: &ImageInfo) {
    if !env_on("LARP_CAS_TO_LOCK_ADD") {
        tracing::info!("rage_opt: CAS->lock_add disabled (LARP_CAS_TO_LOCK_ADD=0)");
        return;
    }
    let Some(text) = info
        .sections
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(".text"))
    else {
        return;
    };
    let Some(pdata) = info
        .sections
        .iter()
        .find(|s| s.name.eq_ignore_ascii_case(".pdata"))
    else {
        return;
    };

    let text_rva = text.rva as usize;
    let text_len = text.virtual_size as usize;
    let text_end = text_rva + text_len;
    let code = unsafe { std::slice::from_raw_parts((base + text_rva) as *const u8, text_len) };
    let pdata_bytes = unsafe {
        std::slice::from_raw_parts((base + pdata.rva as usize) as *const u8, pdata.virtual_size as usize)
    };

    let mut funcs: Vec<(u32, u32)> = Vec::with_capacity(pdata_bytes.len() / 12);
    for chunk in pdata_bytes.chunks_exact(12) {
        let fb = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
        let fe = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
        if fe > fb && (fb as usize) >= text_rva && (fe as usize) <= text_end {
            funcs.push((fb, fe));
        }
    }
    funcs.sort_unstable_by_key(|&(b, _)| b);

    // Pre-filter candidate functions containing `0x04000000` or `0xfc000000` near `lock cmpxchg`.
    let mut cand_funcs: Vec<(u32, u32)> = Vec::new();
    for pat in [[0x00, 0x00, 0x00, 0x04u8], [0x00, 0x00, 0x00, 0xFCu8]] {
        let mut pos = 0usize;
        while pos + 20 <= code.len() {
            if let Some(rel) = memchr::memmem::find(&code[pos..], &pat) {
                let p = pos + rel;
                let win_end = (p + 20).min(code.len());
                let win = &code[p + 4..win_end];
                if win.contains(&0xF0) && memchr::memmem::find(win, &[0x0F, 0xB1]).is_some() {
                    let rva = (text_rva + p) as u32;
                    let idx = funcs.partition_point(|&(b, _)| b <= rva);
                    if idx > 0 {
                        let (fb, fe) = funcs[idx - 1];
                        if rva >= fb && rva < fe {
                            cand_funcs.push((fb, fe));
                        }
                    }
                }
                pos = p + 1;
            } else {
                break;
            }
        }
    }
    cand_funcs.sort_unstable();
    cand_funcs.dedup();

    let mut patches: Vec<(usize, Vec<u8>, Vec<u8>)> = Vec::new();
    let mut insns: Vec<Instruction> = Vec::new();
    let mut branch_targets: HashMap<u64, usize> = HashMap::new();

    for (fb, fe) in cand_funcs {
        let fb_off = (fb as usize) - text_rva;
        let fe_off = (fe as usize) - text_rva;
        insns.clear();
        branch_targets.clear();
        let mut decoder = Decoder::with_ip(64, &code[fb_off..fe_off], fb as u64, DecoderOptions::NONE);
        while decoder.can_decode() {
            let ins = decoder.decode();
            if ins.is_invalid() {
                break;
            }
            if matches!(
                ins.flow_control(),
                FlowControl::UnconditionalBranch | FlowControl::ConditionalBranch
            ) {
                *branch_targets.entry(ins.near_branch_target()).or_insert(0) += 1;
            }
            insns.push(ins);
        }
        if insns.len() < 7 {
            continue;
        }
        for k in 2..insns.len().saturating_sub(3) {
            let cmpx = &insns[k];
            if cmpx.mnemonic() != Mnemonic::Cmpxchg
                || !cmpx.has_lock_prefix()
                || cmpx.op0_kind() != OpKind::Memory
                || cmpx.memory_index() != Register::None
                || cmpx.memory_displacement64() != 0
            {
                continue;
            }
            let Some(base_reg) = reg64_index(cmpx.memory_base()) else {
                continue;
            };
            let i_lea = &insns[k - 2];
            let i_mov = &insns[k - 1];
            let i_cmp = &insns[k + 1];
            let i_m2 = &insns[k + 2];
            let i_jne = &insns[k + 3];
            if i_lea.mnemonic() != Mnemonic::Lea
                || i_mov.mnemonic() != Mnemonic::Mov
                || i_cmp.mnemonic() != Mnemonic::Cmp
                || i_m2.mnemonic() != Mnemonic::Mov
                || i_jne.mnemonic() != Mnemonic::Jne
                || i_jne.near_branch_target() != i_lea.ip()
            {
                continue;
            }
            let delta = i_lea.memory_displacement32() as i32;
            if delta != 0x0400_0000 && delta != -0x0400_0000 {
                continue;
            }
            // Verify operands match `lea r_new, [r_cur ± 0x4000000]; mov eax, r_cur;
            // lock cmpxchg [base], r_new; cmp r_cur, eax; mov r_cur, eax; jne lea`.
            // Note: `lea edx, [rcx + disp]` has 64-bit `memory_base()` (`RCX`), while
            // `mov eax, ecx` has 32-bit `ECX`, so compare via `.full_register()`.
            let r_new = i_lea.op0_register();
            let r_cur_full = i_lea.memory_base().full_register();
            if i_mov.op0_register() != Register::EAX
                || i_mov.op1_register().full_register() != r_cur_full
                || cmpx.op1_register() != r_new
                || i_m2.op0_register().full_register() != r_cur_full
                || i_m2.op1_register() != Register::EAX
            {
                continue;
            }
            // Check no external branch jumps strictly inside `(lea_ip .. jne_end)`.
            let loop_start_addr = i_lea.ip();
            let loop_end_addr = i_jne.next_ip();
            if branch_targets
                .keys()
                .any(|&t| t > loop_start_addr && t < loop_end_addr)
            {
                continue;
            }

            // Optionally absorb the immediately preceding `mov r_cur, dword ptr [base]`
            // (+ optional alignment NOP) if ONLY `jne` targets `loop_start_addr`.
            let mut patch_start_addr = loop_start_addr;
            let pre_idx = if k >= 3 && insns[k - 3].mnemonic() == Mnemonic::Nop && k >= 4 {
                Some(k - 4)
            } else if k >= 3 {
                Some(k - 3)
            } else {
                None
            };
            if let Some(pi) = pre_idx {
                let p_ins = &insns[pi];
                if p_ins.mnemonic() == Mnemonic::Mov
                    && p_ins.op0_register().full_register() == r_cur_full
                    && p_ins.op1_kind() == OpKind::Memory
                    && p_ins.memory_base() == cmpx.memory_base()
                    && p_ins.memory_index() == Register::None
                    && p_ins.memory_displacement64() == 0
                    && branch_targets.get(&loop_start_addr).copied().unwrap_or(0) <= 1
                    && !branch_targets
                        .keys()
                        .any(|&t| t > p_ins.ip() && t < loop_start_addr)
                {
                    patch_start_addr = p_ins.ip();
                }
            }

            let start_off = (patch_start_addr as usize) - text_rva;
            let end_off = (loop_end_addr as usize) - text_rva;
            let span = end_off - start_off;
            let lock_add = encode_lock_add_mem32(base_reg, delta);
            if lock_add.len() > span {
                continue;
            }
            let old_bytes = code[start_off..end_off].to_vec();
            let mut new_bytes = vec![0x90u8; span];
            new_bytes[..lock_add.len()].copy_from_slice(&lock_add);
            fill_nops(&mut new_bytes[lock_add.len()..]);
            patches.push((base + patch_start_addr as usize, old_bytes, new_bytes));
        }
    }

    let mut applied = 0usize;
    for (target, old_bytes, new_bytes) in &patches {
        if unsafe { larp_loader::patch(*target, old_bytes, new_bytes) }.is_ok() {
            applied += 1;
        }
    }
    tracing::info!(
        applied,
        found = patches.len(),
        "rage_opt: ±0x4000000 CAS retry loops replaced with single lock add (LARP_CAS_TO_LOCK_ADD=1)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_lock_add_decodes_cleanly_for_all_16_regs() {
        let expected_regs = [
            Register::RAX, Register::RCX, Register::RDX, Register::RBX,
            Register::RSP, Register::RBP, Register::RSI, Register::RDI,
            Register::R8,  Register::R9,  Register::R10, Register::R11,
            Register::R12, Register::R13, Register::R14, Register::R15,
        ];
        for (idx, &reg) in expected_regs.iter().enumerate() {
            for delta in [0x0400_0000i32, -0x0400_0000i32] {
                let bytes = encode_lock_add_mem32(idx as u8, delta);
                let mut dec = Decoder::with_ip(64, &bytes, 0x1000, DecoderOptions::NONE);
                let ins = dec.decode();
                assert!(!ins.is_invalid(), "invalid encoding for {reg:?} delta={delta:#x}");
                assert_eq!(ins.len(), bytes.len());
                assert_eq!(ins.mnemonic(), Mnemonic::Add);
                assert!(ins.has_lock_prefix());
                assert_eq!(ins.memory_base(), reg);
                assert_eq!(ins.memory_displacement64(), 0);
                assert_eq!(ins.immediate32() as i32, delta);
            }
        }
    }
}
