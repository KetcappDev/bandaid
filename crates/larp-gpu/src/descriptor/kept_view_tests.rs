use super::*;

const LEN: u64 = 0x1_0000;
const R32_UINT: u32 = 42;

#[repr(align(32))]
struct Slots([[u32; 8]; 8]);

type Placed = ([u32; 14], [u32; 16]);

fn typed_view(address: u64, elements: u32) -> Placed {
    let width = u64::from(elements) * 4;
    let resource = [1, 0, 0, 0, width as u32, (width >> 32) as u32, 1, 1 | 1 << 16, 0, 1, 0, 1, 0, 0];
    let desc = [R32_UINT, 1, 0x1688, 0, 0, 0, elements, 0, 0, 0, address as u32, (address >> 32) as u32, 0, 0, 0, 0];
    (resource, desc)
}

fn low_memory() -> usize {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    (0x20..0x40usize)
        .map(|n| n << 32)
        .find(|&at| !unsafe { VirtualAlloc(at as *const _, LEN as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.is_null())
        .expect("memory below the record's 40 address bits")
}

struct PerFrame {
    base: u64,
    slots: Box<Slots>,
    _host: host::HostHeap,
}

impl PerFrame {
    fn new() -> Self {
        larp_core::logging::init();
        crate::host::host().expect("software D3D12 device");
        let host = host::HostHeap::new(false, 32).expect("view heap");
        assert!(stage::region_in(&host.heap));
        let base = low_memory();
        crate::regions::reserved(base, LEN as usize, 0, 0x27, 4, true);
        crate::shadow::register(1, base as u64, LEN);
        Self { base: base as u64, slots: Box::new(Slots([[0; 8]; 8])), _host: host }
    }

    fn handle(&mut self, slot: usize) -> u64 {
        (&raw mut self.slots.0[slot]) as u64
    }

    fn create(&mut self, slot: usize, (resource, desc): &Placed) -> [u32; 4] {
        let handle = self.handle(slot);
        create_placed_srv(std::ptr::null_mut(), resource, desc, handle);
        let [tag, _, _, a, b, c, d, check] = read_record::<8>(handle);
        assert_eq!(tag, VIEW_TAG);
        assert_ne!(check, 0, "the rig makes views of per-frame memory");
        [a, b, c, d]
    }

    fn bound(&mut self, slot: usize) -> Option<u32> {
        let record = staged_record(self.handle(slot))?;
        stage::quick(&record).filter(|quick| quick.carried).map(|quick| quick.index)
    }
}

#[test]
#[ignore = "requires D3D12"]
fn a_view_of_per_frame_memory_created_again_keeps_its_slot_until_its_memory_changes() {
    let _w4_guard = crate::w4::TEST_GATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut rig = PerFrame::new();
    let view = typed_view(rig.base, 16);
    let other = typed_view(rig.base + 256, 16);
    let was_cache = crate::w4::set_placed_srv_cache(false);
    let was_stats = crate::w4::set_stats(true);
    let apart = [rig.create(0, &view), rig.create(1, &view)];
    assert_ne!(apart[0][0], apart[1][0], "with the lever off every create makes a view");
    assert!(rig.bound(0).is_some() && rig.bound(1).is_some());
    assert_ne!(rig.bound(0), rig.bound(1));

    crate::w4::set_placed_srv_cache(true);
    let (kept, made) = (crate::w4::Count::PlacedSrvKept, crate::w4::Count::PlacedSrvMade);
    let before = [crate::w4::counted(kept), crate::w4::counted(made)];
    let first = rig.create(0, &view);
    assert_eq!(rig.create(1, &view), first, "a view created again in its set keeps its slot");
    assert!(rig.bound(0).is_some());
    assert_eq!(rig.bound(1), rig.bound(0));
    let elsewhere = rig.create(2, &other);
    assert_ne!(elsewhere[0], first[0], "another view has another slot");
    assert_eq!(rig.create(3, &other), elsewhere);
    assert_eq!(rig.create(1, &view), first);
    assert_eq!([crate::w4::counted(kept) - before[0], crate::w4::counted(made) - before[1]], [3, 2]);

    stage::changed(rig.base, rig.base + 64);
    assert_eq!(rig.bound(0), None, "a change met the view the records carry");
    let after = rig.create(0, &view);
    assert_ne!(after[0], first[0], "a view a change met is made again");
    assert_eq!(rig.create(1, &view), after);
    assert_eq!(rig.bound(1), rig.bound(0));
    assert!(rig.bound(0).is_some());
    assert_eq!(rig.create(3, &other), elsewhere, "a change elsewhere leaves a kept view");

    crate::frame::begin_next();
    let next = rig.create(0, &view);
    assert_ne!([next[1], next[2]], [after[1], after[2]], "a new frame begins another set");
    assert_eq!(rig.bound(1), None, "the ended set's slot answers no more");
    assert_eq!(rig.create(1, &view), next);
    assert_eq!(rig.bound(1), rig.bound(0));
    crate::w4::set_stats(was_stats);
    crate::w4::set_placed_srv_cache(was_cache);
    println!("W4_KEPT_VIEW apart={apart:?} first={first:?} after={after:?} next={next:?}");
}

#[test]
#[ignore = "requires D3D12"]
fn views_whose_keys_collide_never_share_a_slot() {
    let _w4_guard = crate::w4::TEST_GATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            stage::KEPT_KEYS_ALIKE.store(false, std::sync::atomic::Ordering::Relaxed);
            crate::w4::set_placed_srv_cache(self.0);
        }
    }
    let mut rig = PerFrame::new();
    let _reset = Reset(crate::w4::set_placed_srv_cache(true));
    stage::KEPT_KEYS_ALIKE.store(true, std::sync::atomic::Ordering::Relaxed);
    let (a, b) = (typed_view(rig.base, 4), typed_view(rig.base + 64, 8));
    let first = rig.create(0, &a);
    let second = rig.create(1, &b);
    assert_ne!(second[0], first[0], "another view under the same key is made in its own slot");
    assert_ne!(rig.bound(1), rig.bound(0));
    assert_eq!(rig.create(2, &b), second, "the view last kept under the key is found");
    let again = rig.create(3, &a);
    assert_ne!(again[0], second[0], "a view never takes the slot of another view under its key");
    assert_eq!(rig.create(4, &a), again);
    assert_ne!(rig.bound(4), rig.bound(2));
    assert!(rig.bound(4).is_some() && rig.bound(2).is_some());
}
