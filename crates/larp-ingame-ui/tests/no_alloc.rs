use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use larp_ingame_ui::host::{DisplayInfo, HostError, OverlayHost, ToastKind};
use larp_ingame_ui::input::{InputEvent, InputKind, Key};
use larp_ingame_ui::settings::{SettingId, Settings, When, value};
use larp_ingame_ui::showcase::{display_4k, gameplay_samples, perf_status, states};
use larp_ingame_ui::{FrameSample, OverlayShell};
use larp_ui::primitives::{FramePacket, OutputSpec};
use larp_ui::text::TextSystem;

struct Counting;

thread_local! {
    static ALLOCS: Cell<u64> = const { Cell::new(0) };
}

/// Forwards each allocation and its safety contract to the system allocator.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.with(|c| c.set(c.get() + 1));
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations(f: impl FnOnce()) -> u64 {
    let before = ALLOCS.with(Cell::get);
    f();
    ALLOCS.with(Cell::get) - before
}

struct NullHost;

impl OverlayHost for NullHost {
    fn apply_live_setting(&mut self, _: SettingId, _: u8, when: When) -> Result<When, HostError> {
        Ok(when)
    }
    fn persist_setting(&mut self, _: SettingId, _: u8) -> Result<(), HostError> {
        Ok(())
    }
    fn undo_last(&mut self, _: &[(SettingId, u8)]) {}
    fn current_display_info(&self) -> DisplayInfo {
        display_4k()
    }
    fn trigger_toast(&mut self, _: ToastKind) {}
}

#[test]
fn pushing_frame_samples_never_allocates() {
    let mut shell = OverlayShell::new(Settings::defaults(), display_4k(), 0.0);
    let samples = gameplay_samples();
    let n = allocations(|| {
        for _ in 0..3 {
            for s in &samples {
                shell.push_frame_sample(*s);
            }
        }
        shell.push_frame_sample(FrameSample {
            frame_ms: f32::NAN,
            gpu_ms: Some(1.0),
            cpu_ms: 1.0,
        });
    });
    assert_eq!(n, 0);
    assert_eq!(shell.telemetry().len(), samples.len());
}

#[test]
fn steady_state_frames_never_allocate_in_any_showcase_state() {
    let spec = OutputSpec::new(3840, 2160, 1);
    let mut text = TextSystem::new();
    let mut packet = FramePacket::with_capacity();
    let mut host = NullHost;
    for (name, mut shell) in states(spec).unwrap() {
        let mut t = shell.now();
        for rev in 0..8 {
            t += 1.0 / 120.0;
            shell.tick(t, &mut host);
            shell.build(&mut packet, &mut text, spec, rev).unwrap();
        }
        let samples = gameplay_samples();
        let n = allocations(|| {
            for (rev, s) in samples.iter().take(240).enumerate() {
                t += 1.0 / 120.0;
                shell.push_frame_sample(*s);
                shell.tick(t, &mut host);
                shell
                    .build(&mut packet, &mut text, spec, 100 + rev as u64)
                    .unwrap();
            }
        });
        assert_eq!(n, 0, "{name}");
    }
}

#[test]
fn input_routing_and_the_closed_gate_never_allocate() {
    let boot = Settings::defaults().with(SettingId::BootHint, value::OFF).with(SettingId::PerfHud, value::HUD_OFF);
    let mut shell = OverlayShell::new(boot, display_4k(), 0.0);
    shell.set_perf_status(perf_status());
    let spec = OutputSpec::new(3840, 2160, 1);
    let mut text = TextSystem::new();
    let mut packet = FramePacket::with_capacity();
    let mut host = NullHost;
    shell.tick(0.1, &mut host);
    shell.build(&mut packet, &mut text, spec, 1).unwrap();
    let n = allocations(|| {
        for i in 0..600u64 {
            let t = 0.2 + i as f64 / 120.0;
            shell.tick(t, &mut host);
            let kind = InputKind::Key {
                key: Key::Other(0x41),
                down: i % 2 == 0,
            };
            shell.handle(InputEvent { t, kind }, &mut host);
            assert_eq!(shell.build(&mut packet, &mut text, spec, 2 + i).unwrap(), 0);
        }
    });
    assert_eq!(n, 0);
}
