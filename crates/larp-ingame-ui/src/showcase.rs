use larp_ui::hits::{HitMap, Part};
use larp_ui::primitives::{FramePacket, OutputSpec, PacketError};
use larp_ui::text::TextSystem;

use crate::bundle::BundleNotice;
use crate::host::{DisplayInfo, HostError, OverlayHost, ToastKind};
use crate::input::{InputEvent, InputKind, Key, PadButton, PadFamily};
use crate::settings::{SettingId, Settings, When, value};
use crate::shell::{OverlayShell, node};
use crate::telemetry::{FgHealth, FrameSample, PerfStatus};

pub const NAMES: [&str; 5] = [
    "01_hint_toast_4k.png",
    "02_hud_compact_4k.png",
    "03_hud_expanded_4k.png",
    "04_quicksheet_conflict_4k.png",
    "05_quicksheet_fixed_restart_4k.png",
];

#[derive(Clone, Debug, Default)]
pub struct RecordingHost {
    pub applied: Vec<(SettingId, u8, When)>,
    pub persisted: Vec<(SettingId, u8)>,
    pub undone: Vec<Vec<(SettingId, u8)>>,
    pub toasts: Vec<ToastKind>,
    pub force_restart: Option<SettingId>,
    pub fail_apply: Option<SettingId>,
    pub fail_persist: Option<SettingId>,
    pub timing: Vec<(SettingId, When)>,
    pub holds: Vec<(SettingId, u8)>,
    pub full_menus: usize,
    pub refuse_full_menu: bool,
    pub held: Option<Settings>,
    pub fixed: Vec<SettingId>,
    pub bundles: usize,
    pub refuse_bundle: bool,
    pub bundle_done: Option<BundleNotice>,
}

impl RecordingHost {
    pub fn calls(&self) -> usize {
        self.applied.len() + self.persisted.len() + self.undone.len() + self.toasts.len()
    }
}

impl OverlayHost for RecordingHost {
    fn apply_live_setting(
        &mut self,
        id: SettingId,
        value: u8,
        when: When,
    ) -> Result<When, HostError> {
        if self.fail_apply == Some(id) {
            return Err(HostError::Rejected);
        }
        let effective = if self.force_restart == Some(id) {
            When::Start
        } else {
            when
        };
        self.applied.push((id, value, effective));
        Ok(effective)
    }

    fn persist_setting(&mut self, id: SettingId, value: u8) -> Result<(), HostError> {
        if self.fail_persist == Some(id) {
            return Err(HostError::Io);
        }
        self.persisted.push((id, value));
        Ok(())
    }

    fn undo_last(&mut self, restored: &[(SettingId, u8)]) {
        self.undone.push(restored.to_vec());
    }

    fn current_display_info(&self) -> DisplayInfo {
        display_4k()
    }

    fn trigger_toast(&mut self, kind: ToastKind) {
        self.toasts.push(kind);
    }

    fn timing(&self, id: SettingId) -> When {
        self.timing
            .iter()
            .find(|(t, _)| *t == id)
            .map_or(id.spec().when, |(_, w)| *w)
    }

    fn current(&self, id: SettingId) -> Option<u8> {
        self.holds.iter().find(|(h, _)| *h == id).map(|(_, v)| *v)
    }

    fn open_full_menu(&mut self) -> bool {
        self.full_menus += 1;
        !self.refuse_full_menu
    }

    fn snapshot(&self) -> Option<Settings> {
        self.held
    }

    fn fixed(&self, id: SettingId) -> bool {
        self.fixed.contains(&id)
    }

    fn request_bug_bundle(&mut self) -> Result<(), HostError> {
        self.bundles += 1;
        if self.refuse_bundle {
            return Err(HostError::Rejected);
        }
        Ok(())
    }

    fn poll_bundle_toast(&mut self) -> Option<BundleNotice> {
        self.bundle_done.take()
    }
}

pub fn display_4k() -> DisplayInfo {
    DisplayInfo {
        width: 3840,
        height: 2160,
        refresh_hz: 144,
        vrr: true,
        hdr: true,
        peak_nits: 1000,
    }
}

pub fn perf_status() -> PerfStatus {
    PerfStatus {
        fg: FgHealth::Active,
        fg_factor: 2,
        fg_name: "Skodar",
        upscaler: "DLSS K",
        rt: true,
        hdr: true,
        reflex_cap_fps: 118,
        vram_used_gb: 9.8,
        vram_total_gb: 31.4,
    }
}

pub fn gameplay_samples() -> [FrameSample; 600] {
    let mut seed = 0x9e37_79b9u32;
    let mut out = std::array::from_fn(|i| {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        let noise = (seed % 1000) as f32 / 1000.0 - 0.5;
        let frame = 13.1 + noise * 0.6 + (i as f32 * 0.19).sin() * 0.18;
        FrameSample {
            frame_ms: frame,
            gpu_ms: Some(frame * 0.83),
            cpu_ms: frame * 0.55,
        }
    });
    for (i, ms) in [
        (571usize, 21.4f32),
        (572, 15.2),
        (589, 18.6),
        (120, 24.0),
        (330, 19.5),
    ] {
        out[i].frame_ms = ms;
        out[i].gpu_ms = Some(ms * 0.83);
        out[i].cpu_ms = ms * 0.55;
    }
    let tail = &mut out[600 - 60..];
    let mean = tail.iter().map(|s| s.frame_ms as f64).sum::<f64>() / 60.0;
    let shift = (13.1 - mean) as f32;
    for s in tail.iter_mut() {
        s.frame_ms += shift;
    }
    out
}

struct Driver {
    shell: OverlayShell,
    host: RecordingHost,
    t: f64,
}

impl Driver {
    fn new(boot: Settings) -> Self {
        let mut shell = OverlayShell::new(boot, display_4k(), 0.0);
        shell.set_perf_status(perf_status());
        Self {
            shell,
            host: RecordingHost::default(),
            t: 0.0,
        }
    }

    fn feed_until(&mut self, t: f64) {
        let samples = gameplay_samples();
        let start = self.t;
        let n = samples.len();
        for (i, s) in samples.iter().enumerate() {
            let at = start + (t - start) * (i + 1) as f64 / n as f64;
            self.shell.push_frame_sample(*s);
            self.shell.tick(at, &mut self.host);
        }
        self.t = t;
    }

    fn wait(&mut self, dt: f64) {
        let end = self.t + dt;
        while self.t < end {
            self.t = (self.t + 1.0 / 120.0).min(end);
            self.shell.tick(self.t, &mut self.host);
        }
    }

    fn send(&mut self, kind: InputKind) {
        self.shell
            .handle(InputEvent { t: self.t, kind }, &mut self.host);
    }

    fn key(&mut self, key: Key) {
        self.send(InputKind::Key { key, down: true });
        self.wait(0.05);
        self.send(InputKind::Key { key, down: false });
        self.wait(0.05);
    }

    fn pad_down(&mut self, button: PadButton, down: bool) {
        self.send(InputKind::Pad {
            button,
            down,
            family: PadFamily::Xbox,
        });
    }

    fn pad(&mut self, button: PadButton) {
        self.pad_down(button, true);
        self.wait(0.06);
        self.pad_down(button, false);
        self.wait(0.12);
    }

    fn chord(&mut self) {
        self.pad_down(PadButton::Start, true);
        self.wait(0.04);
        self.pad_down(PadButton::Select, true);
        self.wait(0.1);
        self.pad_down(PadButton::Start, false);
        self.pad_down(PadButton::Select, false);
        self.wait(0.02);
    }
}

pub fn fix_button_center(hits: &HitMap) -> Option<(f32, f32)> {
    hits.iter()
        .find(|h| h.node == node::FIX && h.part == Part::Button)
        .map(|h| (h.rect.x + h.rect.w * 0.5, h.rect.y + h.rect.h * 0.5))
}

pub fn states(spec: OutputSpec) -> Result<Vec<(&'static str, OverlayShell)>, PacketError> {
    let mut out = Vec::with_capacity(NAMES.len());

    let mut a = Driver::new(Settings::defaults().with(SettingId::PerfHud, value::HUD_OFF));
    a.wait(1.2);
    out.push((NAMES[0], a.shell.clone()));

    a.feed_until(10.0);
    a.key(Key::F9);
    a.wait(0.9);
    out.push((NAMES[1], a.shell.clone()));

    a.key(Key::F9);
    a.wait(0.9);
    out.push((NAMES[2], a.shell.clone()));

    let boot = Settings::defaults()
        .with(SettingId::RayReconstruction, value::ON)
        .with(SettingId::Upscaler, 1)
        .with(SettingId::PerfHud, value::HUD_COMPACT)
        .with(SettingId::BootHint, value::OFF);
    let mut b = Driver::new(boot);
    b.feed_until(8.0);
    b.chord();
    b.wait(0.3);
    for _ in 0..2 {
        b.pad(PadButton::Rb);
    }
    b.pad(PadButton::DpadRight);
    b.wait(1.0);
    out.push((NAMES[3], b.shell.clone()));

    let mut packet = FramePacket::with_capacity();
    let mut text = TextSystem::new();
    let drawn = b.shell.build(&mut packet, &mut text, spec, 1)?;
    let at = fix_button_center(packet.hits()).ok_or(PacketError::ZeroOutput)?;
    let displayed = packet.stamp();
    b.shell.presented(displayed, drawn);
    for down in [true, false] {
        b.send(InputKind::PointerButton {
            x: at.0,
            y: at.1,
            down,
            displayed,
        });
    }
    b.wait(0.3);
    out.push((NAMES[4], b.shell));
    Ok(out)
}

pub fn frames(
    spec: OutputSpec,
    text: &mut TextSystem,
) -> Result<Vec<(&'static str, FramePacket)>, PacketError> {
    let mut out = Vec::with_capacity(NAMES.len());
    for (i, (name, mut shell)) in states(spec)?.into_iter().enumerate() {
        let mut packet = FramePacket::with_capacity();
        shell.build(&mut packet, text, spec, 10 + i as u64)?;
        out.push((name, packet));
    }
    Ok(out)
}

pub fn closed_frame(spec: OutputSpec, text: &mut TextSystem) -> Result<FramePacket, PacketError> {
    let boot = Settings::defaults()
        .with(SettingId::BootHint, value::OFF)
        .with(SettingId::PerfHud, value::HUD_OFF);
    let mut d = Driver::new(boot);
    d.feed_until(2.0);
    let mut packet = FramePacket::with_capacity();
    d.shell.build(&mut packet, text, spec, 1)?;
    Ok(packet)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::ToastKind;
    use crate::shell::{HudMode, SheetState, ToastState};

    const SPEC: OutputSpec = OutputSpec::new(3840, 2160, 1);

    #[test]
    fn the_showcase_is_driven_into_the_five_promised_states() {
        let s = states(SPEC).unwrap();
        let names: Vec<_> = s.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, NAMES);
        let (_, hint) = &s[0];
        assert!(hint.hint_visible());
        assert_eq!(hint.hud_mode(), HudMode::Off);
        assert_eq!(s[1].1.hud_mode(), HudMode::Compact);
        assert_eq!(s[2].1.hud_mode(), HudMode::Expanded);
        let stats = s[1].1.telemetry().stats();
        assert_eq!(
            format!("{:.0} FPS · {:.1} ms", stats.fps, stats.frame_ms),
            "76 FPS · 13.1 ms"
        );
        assert!(stats.jitter_ms < 1.0);
        let conflict = &s[3].1;
        assert_eq!(conflict.sheet_state(), SheetState::Open);
        assert_eq!(conflict.conflicts().count(), 1);
        assert_eq!(conflict.pending_restart().count(), 1);
        assert_eq!(conflict.focused(), Some(SettingId::RtQuality));
        assert_eq!(
            conflict.settings().get(SettingId::RtQuality),
            value::RT_CRISP
        );
        let fixed = &s[4].1;
        assert!(fixed.conflicts().is_empty());
        assert_eq!(fixed.pending_restart().count(), 1);
        assert!(fixed.restart_banner_visible());
        assert!(fixed.undo_available());
        assert_eq!(fixed.toast_state(), ToastState::Visible);
        assert!(fixed.view().flash[SettingId::RayReconstruction.index()] > 0.2);
    }

    fn overlaps(a: [i32; 4], b: [i32; 4]) -> bool {
        a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
    }

    fn toast_and_hud_pairs(packet: &FramePacket) -> (usize, usize, Vec<String>) {
        use larp_ui::primitives::{SLOT_CORNER, SLOT_TOP};
        let glass = packet.glass();
        let tops: Vec<_> = glass.iter().filter(|g| g.slot == SLOT_TOP).collect();
        let huds: Vec<_> = glass.iter().filter(|g| g.slot == SLOT_CORNER).collect();
        let mut hits = Vec::new();
        for top in &tops {
            for hud in &huds {
                if overlaps(top.rect, hud.rect) {
                    hits.push(format!("{:?} over {:?}", top.rect, hud.rect));
                }
            }
        }
        (tops.len(), huds.len(), hits)
    }

    #[test]
    fn toasts_stack_clear_of_the_hud_in_every_state() {
        use larp_ui::blur::ui_scale;
        use larp_ui::views::Painter;
        let mut text = TextSystem::new();
        for (name, packet) in frames(SPEC, &mut text).unwrap() {
            let (_, _, hits) = toast_and_hud_pairs(&packet);
            assert!(hits.is_empty(), "{name}: {hits:?}");
        }
        let fixed = states(SPEC).unwrap().remove(4).1;
        let mut packet = FramePacket::with_capacity();
        text.set_scale(ui_scale(SPEC.width, SPEC.height));
        let mut sampled = 0;
        for (hud, morph) in [("compact", 0.0f32), ("expanded", 1.0)] {
            for level in [0.0f32, 0.25, 0.5, 0.75, 1.0] {
                for toast in [ToastKind::AutoFixed, ToastKind::BootHint] {
                    let mut v = fixed.view();
                    v.hud_vis = 1.0;
                    v.hud_morph = morph;
                    v.notice_kind = ToastKind::AutoFixed;
                    v.notice = if toast == ToastKind::AutoFixed {
                        level
                    } else {
                        0.0
                    };
                    v.hint = if toast == ToastKind::BootHint {
                        level
                    } else {
                        0.0
                    };
                    packet.reset(SPEC, 1);
                    let mut p = Painter::new(&mut packet, &mut text);
                    crate::paint::overlay(&mut p, &v);
                    assert!(p.error().is_none());
                    packet.finish();
                    use larp_ui::primitives::{SLOT_CORNER, SLOT_MIDDLE};
                    let glass = packet.glass();
                    let corner = glass.iter().find(|g| g.slot == SLOT_CORNER).unwrap();
                    let margin = (crate::paint::HUD_MARGIN * ui_scale(SPEC.width, SPEC.height)) as i32;
                    assert_eq!(&corner.rect[..2], &[margin, margin]);
                    assert!(glass.iter().any(|g| g.slot == SLOT_MIDDLE));
                    assert!(glass.iter().filter(|g| g.slot == SLOT_MIDDLE).all(|g| !overlaps(corner.rect, g.rect)));
                    let (tops, huds, hits) = toast_and_hud_pairs(&packet);
                    assert!(huds >= 1, "{hud} {level} {toast:?}");
                    assert!(hits.is_empty(), "{hud} t={level} {toast:?}: {hits:?}");
                    if level > 0.0 {
                        assert!(tops >= 1, "{hud} {level} {toast:?}");
                        sampled += 1;
                    }
                }
            }
        }
        assert_eq!(sampled, 16);
    }

    #[test]
    fn the_closed_frame_is_empty() {
        let mut text = TextSystem::new();
        let p = closed_frame(SPEC, &mut text).unwrap();
        assert_eq!(p.slot_mask(), 0);
        assert!(p.quads().is_empty() && p.glass().is_empty() && p.hits().is_empty());
    }
}
