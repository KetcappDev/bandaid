//! The pre-render bucket still claims one index at a time. Prefetch a later
//! record once an in-range index is known, without adding a branch or a call.

const BODY: usize = 0x04ee_a9a0;
const BODY_LEN: usize = 205;
const BODY_HASH: &str = "45f47cb8dab55d69db4cbedb32a0707c35425df3fa9306bf026103bbe8940e01";
const RECORD: usize = 0x04ee_aa03 - BODY;
const ABSENT: usize = 0x04ee_aa69 - BODY;
const BLOCK_LEN: usize = 0x4eeaa1b - 0x4eeaa03;

const OLD: [u8; BLOCK_LEN] = [
    0x89, 0xc0, // mov eax,eax
    0x48, 0xc1, 0xe0, 0x05, // shl rax,5
    0xf6, 0x44, 0x03, 0x0c, 1, // test byte [rbx+rax+0xc],1
    0x74, 0x59, // je absent
    0x48, 0x8b, 0x14, 0x03, // mov rdx,[rbx+rax]
    0x48, 0x8b, 0x4a, 0x28, // mov rcx,[rdx+0x28]
    0x48, 0x01, 0xd8, // add rax,rbx
];

const NEW: [u8; BLOCK_LEN] = [
    0x48, 0xc1, 0xe0, 0x05, // shl rax,5
    0x48, 0x01, 0xd8, // add rax,rbx
    0x0f, 0x18, 0x48, 0x40, // prefetcht0 [rax+0x40]
    0xf6, 0x40, 0x0c, 1, // test byte [rax+0xc],1
    0x74, 0x55, // je absent
    0x48, 0x8b, 0x10, // mov rdx,[rax]
    0x48, 0x8b, 0x4a, 0x28, // mov rcx,[rdx+0x28]
];

const OLD_ABSENT: [u8; 4] = [0x31, 0xd2, 0xeb, 0xa7]; // xor edx,edx; jmp 0x4eeaa14
const NEW_ABSENT: [u8; 4] = [0x31, 0xd2, 0xeb, 0xaa]; // xor edx,edx; jmp 0x4eeaa17

fn requested(raw: Option<&std::ffi::OsStr>) -> bool {
    raw == Some(std::ffi::OsStr::new("1"))
}

/// Installs the pre-render hint independently of the `LARP_RECOMP` modules.
///
/// # Safety
/// The entire image at `base` and of length `size` must be readable, and no
/// guest code may run until this function returns.
pub unsafe fn install(base: usize, size: usize) {
    if !requested(std::env::var_os("LARP_RECOMP_TUPDATE_OPT").as_deref()) {
        return;
    }
    if size < BODY + BODY_LEN {
        tracing::warn!("T_update pre-render hint: title image is too short");
        return;
    }
    let body = unsafe { std::slice::from_raw_parts((base + BODY) as *const u8, BODY_LEN) };
    if blake3::hash(body).to_hex().as_str() != BODY_HASH
        || body[RECORD..RECORD + BLOCK_LEN] != OLD
        || body[ABSENT..ABSENT + OLD_ABSENT.len()] != OLD_ABSENT
    {
        tracing::warn!("T_update pre-render hint: title body differs at 0x4eea9a0");
        return;
    }

    // RCX initially holds the bucket. The only in-range entries to RECORD
    // are the initial jump at 0x4eea9e4 and the loop fallthrough from
    // 0x4eeaa01. Both edges follow a 32-bit LOCK XADD and unsigned bound
    // check. XADD zero-extends EAX, so the redundant mov can be removed.
    //
    // The only interior branch target is the absent-path jump to
    // 0x4eeaa14, updated along with the block. The next flag consumers are
    // after the SHR and vtable pointer CMP, which overwrite the flags
    // changed by moving ADD. The hint performs no architectural read of
    // the later cache line, even at the end.
    let mut original = [0u8; BODY_LEN];
    original.copy_from_slice(body);
    let mut patched = original;
    patched[RECORD..RECORD + BLOCK_LEN].copy_from_slice(&NEW);
    patched[ABSENT..ABSENT + NEW_ABSENT.len()].copy_from_slice(&NEW_ABSENT);

    // Verify and publish both sides of the branch together, after other
    // installers ran and before any title threads start.
    match unsafe { larp_loader::patch(base + BODY, &original, &patched) } {
        Ok(()) => tracing::info!("T_update: pre-render record prefetch active at 0x4eeaa03"),
        Err(error) => tracing::warn!(%error, "T_update pre-render hint unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READWRITE, PAGE_NOACCESS, VirtualAlloc,
        VirtualFree, VirtualProtect,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    #[test]
    fn opt_in_is_independent_and_strict() {
        assert!(!requested(None));
        for v in ["0", "", " 1", "2"] {
            assert!(!requested(Some(OsStr::new(v))));
        }
        assert!(requested(Some(OsStr::new("1"))));
    }

    #[test]
    fn prefetch_preserves_claimed_address_handler_and_record_bytes() {
        type Probe = unsafe extern "win64" fn(
            *const u8,
            *mut [u32; 2],
            *const usize,
            *mut [usize; 4],
        ) -> usize;
        const PAGE: usize = 4096;
        // Poison the high half of RAX before the real 32-bit LOCK XADD.
        // That instruction must clear it. Use the unsigned guest bound and
        // test terminal claims, including wrap. The absent label gets a
        // synthetic fallback entity in R8 so its handler can be checked.
        const HEAD: &[u8] = &[
            0x53, 0x48, 0x89, 0xcb, // push rbx; mov rbx,rcx
            0x48, 0xb8, 1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, // mov rax,0xffffffff00000001
            0xf0, 0x0f, 0xc1, 0x02, // lock xadd dword [rdx],eax
            0x3b, 0x42, 0x04, // cmp eax,[rdx+4]
            0x73, 0x00, // jae terminal (displacement filled below)
        ];
        const TAIL: &[u8] = &[
            0x49, 0x89, 0x01, // mov [r9],rax
            0x49, 0x89, 0x49, 0x08, // mov [r9+8],rcx
            0x49, 0x89, 0x51, 0x10, // mov [r9+16],rdx
            0x9c, 0x41, 0x5a, // pushfq; pop r10
            0x4d, 0x89, 0x51, 0x18, // mov [r9+24],r10
            0xb8, 1, 0, 0, 0, // mov eax,1
            0x5b, 0xc3, // pop rbx; ret
        ];
        const ABSENT_AT: usize = HEAD.len() + ABSENT - RECORD;
        let code = |block: &[u8], resume: u8| {
            let mut code = [HEAD, block, TAIL].concat();
            code.resize(ABSENT_AT, 0xcc);
            code.extend([0x4c, 0x89, 0xc2, 0xeb, resume]); // mov rdx,r8; jmp handler load
            code[HEAD.len() - 1] = (code.len() - HEAD.len()) as u8;
            code.extend([0x31, 0xc0, 0x5b, 0xc3]); // terminal: xor eax,eax; pop rbx; ret
            code
        };
        let reference = code(&OLD, OLD_ABSENT[3].wrapping_sub(1));
        let optimized = code(&NEW, NEW_ABSENT[3].wrapping_sub(1));

        unsafe {
            let page = VirtualAlloc(
                std::ptr::null(),
                3 * PAGE,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_EXECUTE_READWRITE,
            )
            .cast::<u8>();
            assert!(!page.is_null());
            let mut old = 0;
            assert_ne!(
                VirtualProtect(page.add(2 * PAGE).cast(), PAGE, PAGE_NOACCESS, &mut old),
                0
            );
            let patched = page.add(PAGE / 2);
            for (addr, bytes) in [(page, &reference), (patched, &optimized)] {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), addr, bytes.len());
            }
            FlushInstructionCache(GetCurrentProcess(), page.cast(), PAGE);
            let reference: Probe = std::mem::transmute(page);
            let optimized: Probe = std::mem::transmute(patched);
            let data = page.add(PAGE);
            let mut expected = [0u8; PAGE];
            let fallback = [0, 0, 0, 0, 0, 17];
            let entities: Vec<_> = (0..PAGE / 32).map(|n| [0, 0, 0, 0, 0, 256 + n]).collect();
            for (index, entity) in entities.iter().enumerate() {
                expected[index * 32..index * 32 + 8]
                    .copy_from_slice(&(entity.as_ptr() as usize).to_le_bytes());
            }
            for flag in u8::MIN..=u8::MAX {
                for index in 0..PAGE / 32 {
                    expected[index * 32 + 12] = flag.wrapping_add(index as u8);
                }
                std::ptr::copy_nonoverlapping(expected.as_ptr(), data, PAGE);
                for index in 0..PAGE / 32 {
                    let mut before = [index as u32, (PAGE / 32) as u32];
                    let mut after = before;
                    let (mut old_regs, mut new_regs) = ([0; 4], [0; 4]);
                    assert_eq!(
                        reference(data, &mut before, fallback.as_ptr(), &mut old_regs),
                        1
                    );
                    assert_eq!(
                        optimized(data, &mut after, fallback.as_ptr(), &mut new_regs),
                        1
                    );
                    let present = expected[index * 32 + 12] & 1 != 0;
                    let (handler, entity) = if present {
                        (256 + index, entities[index].as_ptr() as usize)
                    } else {
                        (17, fallback.as_ptr() as usize)
                    };
                    let element = data as usize + 32 * index;
                    assert_eq!(old_regs[..3], [element, handler, entity]);
                    assert_eq!(new_regs[..3], old_regs[..3]);
                    // The guest immediately overwrites the old ADD flags.
                    // Exclude AF, undefined by TEST/XOR on the new path.
                    const ARITH: usize = 0x8c5;
                    let parity = if (element as u8).count_ones().is_multiple_of(2) {
                        4
                    } else {
                        0
                    };
                    assert_eq!(old_regs[3] & ARITH, parity);
                    assert_eq!(new_regs[3] & ARITH, if present { 0 } else { 0x44 });
                    assert_eq!(before, [index as u32 + 1, (PAGE / 32) as u32]);
                    assert_eq!(after, before);
                }
                for index in [(PAGE / 32) as u32, u32::MAX - 1, u32::MAX] {
                    let mut before = [index, (PAGE / 32) as u32];
                    let mut after = before;
                    let mut untouched = [usize::MAX; 4];
                    assert_eq!(
                        reference(data, &mut before, fallback.as_ptr(), &mut untouched),
                        0
                    );
                    assert_eq!(
                        optimized(data, &mut after, fallback.as_ptr(), &mut untouched),
                        0
                    );
                    assert_eq!(untouched, [usize::MAX; 4]);
                    assert_eq!(before, [index.wrapping_add(1), (PAGE / 32) as u32]);
                    assert_eq!(after, before);
                }
                // The last two hints address the inaccessible next page.
                assert_eq!(std::slice::from_raw_parts(data, PAGE), &expected);
            }
            assert_ne!(VirtualFree(page.cast(), 0, MEM_RELEASE), 0);
        }
    }
}
