use larp_ui::blur::ui_scale;
use larp_ui::hits::{HitMap, MAX_HITS, Part};
use larp_ui::primitives::{FramePacket, MAX_OUTPUT_DIM, OutputSpec, PacketError, Stamp};
use larp_ui::text::TextSystem;
use larp_ui::theme::{SPRING_FOCUS, SPRING_GENTLE, SPRING_SHEET, SPRING_SNAP, SPRING_TOAST};
use larp_ui::views::Painter;

use crate::anim::Anim;
use crate::bundle;
use crate::conflict::{Conflict, ConflictSet};
use crate::host::{DisplayInfo, GamePauseState, HostError, OverlayHost, ToastKind};
use crate::input::{Action, Device, Dir, InputController, InputEvent, Replays, RouteCtx, Routed};
use crate::paint::{self, ROW_H, View};
use crate::restart::{PendingSet, RestartTracker};
use crate::settings::{Control, Rows, SETTING_COUNT, SettingId, Settings, Tab, When, value};
use crate::telemetry::{FrameSample, PerfStatus, SPARK_FRAMES, Telemetry};

pub const HINT_SECONDS: f64 = 4.0;
pub const UNDO_SECONDS: f64 = 5.0;
pub const UNDONE_SECONDS: f64 = 2.5;
pub const FLASH_DECAY_S: f64 = 0.35;
pub const FLASH_CUTOFF_S: f64 = 1.2;
pub const FAILED_SECONDS: f64 = 4.0;
pub const DELTA_SETTLE_S: f64 = 1.0;
const HIT_HISTORY: usize = 3;
const UNDO_MAX: usize = Conflict::ALL.len();

pub mod node {
    pub const SCRIM: u32 = 1;
    pub const SHEET: u32 = 2;
    pub const MODE_SIMPLE: u32 = 3;
    pub const MODE_ADVANCED: u32 = 4;
    pub const TAB_BASE: u32 = 10;
    pub const ROW_BASE: u32 = 20;
    pub const FIX: u32 = 60;
    pub const LATER: u32 = 61;
    pub const UNDO: u32 = 62;
    pub const FULL_MENU: u32 = 63;
    pub const BUG_BUNDLE: u32 = 64;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SheetState {
    Closed,
    Open,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HudMode {
    Off,
    Compact,
    Expanded,
}

impl HudMode {
    pub fn from_value(v: u8) -> Self {
        match v {
            value::HUD_COMPACT => HudMode::Compact,
            value::HUD_EXPANDED => HudMode::Expanded,
            _ => HudMode::Off,
        }
    }

    pub fn value(self) -> u8 {
        match self {
            HudMode::Off => value::HUD_OFF,
            HudMode::Compact => value::HUD_COMPACT,
            HudMode::Expanded => value::HUD_EXPANDED,
        }
    }

    pub fn next(self) -> Self {
        match self {
            HudMode::Off => HudMode::Compact,
            HudMode::Compact => HudMode::Expanded,
            HudMode::Expanded => HudMode::Off,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastState {
    Hidden,
    Visible,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    Simple,
    Advanced,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Toast {
    pub kind: ToastKind,
    until: f64,
    anim: Anim,
}

impl Toast {
    fn new(t: f64) -> Self {
        Self {
            kind: ToastKind::BootHint,
            until: f64::NEG_INFINITY,
            anim: Anim::unit(0.0, SPRING_TOAST, t),
        }
    }

    fn show(&mut self, kind: ToastKind, t: f64, seconds: f64) {
        self.kind = kind;
        self.until = t + seconds;
        self.anim.set(1.0, t, false);
    }

    fn dismiss(&mut self, t: f64) {
        self.until = self.until.min(t);
        self.anim.set(0.0, t, false);
    }

    fn tick(&mut self, t: f64) {
        if t >= self.until && self.anim.target() != 0.0 {
            self.anim.set(0.0, self.until, false);
        }
    }

    pub fn shown(&self, t: f64) -> bool {
        t < self.until
    }

    pub fn level(&self, t: f64) -> f32 {
        self.anim.value(t).clamp(0.0, 1.0)
    }

    fn active(&self, t: f64) -> bool {
        self.shown(t) || !self.anim.resting_at(0.0, t)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UndoRecord {
    changes: [(u8, u8, u8); UNDO_MAX],
    len: usize,
}

impl UndoRecord {
    fn push(&mut self, id: SettingId, old: u8, new: u8) {
        if self.len < UNDO_MAX {
            self.changes[self.len] = (id as u8, old, new);
            self.len += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn get(&self, i: usize) -> Option<(SettingId, u8, u8)> {
        (i < self.len).then(|| {
            let (id, old, new) = self.changes[i];
            (SettingId::ALL[id as usize], old, new)
        })
    }
}

fn check_spec(spec: OutputSpec) -> Result<(), PacketError> {
    if spec.width == 0 || spec.height == 0 {
        return Err(PacketError::ZeroOutput);
    }
    if spec.width > MAX_OUTPUT_DIM || spec.height > MAX_OUTPUT_DIM {
        return Err(PacketError::OutputTooLarge {
            width: spec.width,
            height: spec.height,
        });
    }
    Ok(())
}

#[derive(Clone)]
pub struct OverlayShell {
    settings: Settings,
    effective: [When; SETTING_COUNT],
    restart: RestartTracker,
    input: InputController,
    telemetry: Telemetry,
    status: PerfStatus,
    display: DisplayInfo,
    pause: GamePauseState,
    now: f64,
    sheet_open: bool,
    sheet: Anim,
    hud_hidden: bool,
    hud_vis: Anim,
    hud_morph: Anim,
    view_mode: ViewMode,
    mode: Anim,
    tab: Tab,
    tab_pos: Anim,
    focus: usize,
    focus_y: Anim,
    badge: Anim,
    hint: Toast,
    notice: Toast,
    hint_shown: bool,
    undo: Option<UndoRecord>,
    fixed: UndoRecord,
    flash: [f64; SETTING_COUNT],
    hits: [HitMap; HIT_HISTORY],
    hit_layout: [u64; HIT_HISTORY],
    next_hits: usize,
    latest_hits: usize,
    layout: u64,
    last_spec: Option<OutputSpec>,
    presented: Option<Presented>,
    hover: Option<usize>,
    focus_visible: bool,
    fps_base: Option<(f32, f64)>,
    locked: u32,
    bundle_since: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Presented {
    stamp: Stamp,
    drawn_mask: u32,
}

impl OverlayShell {
    pub fn new(boot: Settings, display: DisplayInfo, t: f64) -> Self {
        let hud = HudMode::from_value(boot.get(SettingId::PerfHud));
        let on = |b: bool| if b { 1.0 } else { 0.0 };
        Self {
            settings: boot,
            effective: SettingId::ALL.map(|id| id.spec().when),
            restart: RestartTracker::new(boot),
            input: InputController::new(),
            telemetry: Telemetry::new(),
            status: PerfStatus::default(),
            display,
            pause: GamePauseState::Playing,
            now: t,
            sheet_open: false,
            sheet: Anim::unit(0.0, SPRING_SHEET, t),
            hud_hidden: false,
            hud_vis: Anim::unit(on(hud != HudMode::Off), SPRING_SHEET, t),
            hud_morph: Anim::unit(on(hud == HudMode::Expanded), SPRING_SHEET, t),
            view_mode: ViewMode::Simple,
            mode: Anim::unit(0.0, SPRING_SNAP, t),
            tab: Tab::Quick,
            tab_pos: Anim::unit(0.0, SPRING_FOCUS, t),
            focus: 0,
            focus_y: Anim::px(0.0, SPRING_FOCUS, t),
            badge: Anim::unit(0.0, SPRING_GENTLE, t),
            hint: Toast::new(t),
            notice: Toast::new(t),
            hint_shown: false,
            undo: None,
            fixed: UndoRecord::default(),
            flash: [f64::NEG_INFINITY; SETTING_COUNT],
            hits: std::array::from_fn(|_| HitMap::with_capacity(MAX_HITS)),
            hit_layout: [0; HIT_HISTORY],
            next_hits: 0,
            latest_hits: 0,
            layout: 1,
            last_spec: None,
            presented: None,
            hover: None,
            focus_visible: true,
            fps_base: None,
            locked: 0,
            bundle_since: None,
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Takes each row's restart timing from the host instead of the catalog.
    pub fn adopt_timing(&mut self, host: &dyn OverlayHost) {
        self.effective = SettingId::ALL.map(|id| host.timing(id));
    }

    /// Closes the sheet without touching any setting.
    pub fn close(&mut self, t: f64) {
        self.close_sheet(t.max(self.now));
    }

    /// Hands every held key, button and pointer press back to the game.
    pub fn release_input(&mut self) -> Replays {
        self.hover = None;
        self.input.release_all()
    }

    pub fn effective(&self, id: SettingId) -> When {
        self.effective[id.index()]
    }

    pub fn sheet_state(&self) -> SheetState {
        if self.sheet_open {
            SheetState::Open
        } else {
            SheetState::Closed
        }
    }

    pub fn hud_mode(&self) -> HudMode {
        HudMode::from_value(self.live(SettingId::PerfHud))
    }

    fn live(&self, id: SettingId) -> u8 {
        self.restart.applied().get(id)
    }

    pub fn toast_state(&self) -> ToastState {
        if self.hint.active(self.now) || self.notice.active(self.now) {
            ToastState::Visible
        } else {
            ToastState::Hidden
        }
    }

    pub fn view_mode(&self) -> ViewMode {
        self.view_mode
    }

    pub fn tab(&self) -> Tab {
        self.tab
    }

    pub fn pause_state(&self) -> GamePauseState {
        self.pause
    }

    pub fn device(&self) -> Device {
        match self.live(SettingId::Prompts) {
            value::PROMPTS_XBOX => Device::Xbox,
            value::PROMPTS_PLAYSTATION => Device::PlayStation,
            value::PROMPTS_KEYBOARD => Device::Keyboard,
            _ => self.input.device(),
        }
    }

    pub fn now(&self) -> f64 {
        self.now
    }

    pub fn rows(&self) -> Rows {
        Rows::for_tab(self.tab, self.view_mode == ViewMode::Advanced)
    }

    pub fn focused(&self) -> Option<SettingId> {
        self.rows().as_slice().get(self.focus).copied()
    }

    pub fn conflicts(&self) -> ConflictSet {
        ConflictSet::detect(&self.settings)
    }

    pub fn pending_restart(&self) -> PendingSet {
        self.restart.pending(&self.settings)
    }

    pub fn restart_banner_visible(&self) -> bool {
        self.restart
            .banner_visible(self.pending_restart(), &self.settings)
    }

    pub fn undo_available(&self) -> bool {
        self.sheet_open
            && self.undo.is_some()
            && self.notice.kind == ToastKind::AutoFixed
            && self.notice.shown(self.now)
    }

    pub fn hint_visible(&self) -> bool {
        self.hint.shown(self.now)
    }

    pub fn badge_visible(&self) -> bool {
        self.pause == GamePauseState::NativePauseMenu && !self.sheet_open
    }

    pub fn hit_map(&self) -> &HitMap {
        &self.hits[self.latest_hits]
    }

    pub fn perf_status(&self) -> &PerfStatus {
        &self.status
    }

    pub fn telemetry(&self) -> &Telemetry {
        &self.telemetry
    }

    pub fn clear_telemetry(&mut self) {
        self.telemetry.clear();
    }

    pub fn push_frame_sample(&mut self, sample: FrameSample) {
        self.telemetry.push_frame_sample(sample);
    }

    pub fn set_perf_status(&mut self, status: PerfStatus) {
        self.status = status;
    }

    pub fn display_info(&self) -> DisplayInfo {
        self.display
    }

    pub fn set_display_info(&mut self, display: DisplayInfo) {
        if display != self.display {
            self.display = display;
            self.relayout();
        }
    }

    pub fn presented(&mut self, stamp: Stamp, drawn_mask: u32) {
        self.presented = Some(Presented { stamp, drawn_mask });
    }

    pub fn input(&self) -> &InputController {
        &self.input
    }

    pub fn resized(&mut self) {
        self.input.reset_held();
        self.relayout();
    }

    fn relayout(&mut self) {
        self.layout += 1;
        self.hover = None;
    }

    fn reduce_motion(&self) -> bool {
        self.live(SettingId::ReduceMotion) == value::ON
    }

    fn ctx(&self) -> RouteCtx {
        RouteCtx {
            sheet_open: self.sheet_open,
            pause: self.pause,
        }
    }

    pub fn handle(&mut self, ev: InputEvent, host: &mut dyn OverlayHost) -> Routed {
        let t = ev.t.max(self.now);
        let (routed, actions) = self.input.route(ev, self.ctx());
        for a in actions.as_slice() {
            self.apply(*a, t, host);
        }
        routed
    }

    pub fn tick(&mut self, t: f64, host: &mut dyn OverlayHost) -> Replays {
        let t = t.max(self.now);
        self.now = t;
        let (actions, replays) = self.input.tick(t, self.ctx());
        for a in actions.as_slice() {
            self.apply(*a, t, host);
        }
        if self.boot_hint_pending() {
            self.hint_shown = true;
            self.hint.show(ToastKind::BootHint, t, HINT_SECONDS);
            host.trigger_toast(ToastKind::BootHint);
        }
        self.poll_bundle(t, host);
        self.hint.tick(t);
        self.notice.tick(t);
        if !self.notice.shown(t) {
            self.undo = None;
        }
        replays
    }

    pub fn set_pause_state(&mut self, pause: GamePauseState, t: f64) {
        let t = t.max(self.now);
        if pause == self.pause {
            return;
        }
        self.pause = pause;
        self.input.reset_held();
        self.relayout();
        if pause != GamePauseState::Playing {
            if self.sheet_open {
                self.close_sheet(t);
            }
            self.hint.dismiss(t);
        }
        self.sync_badge(t);
    }

    fn sync_badge(&mut self, t: f64) {
        let v = if self.badge_visible() { 1.0 } else { 0.0 };
        self.badge.set(v, t, false);
    }

    /// Enter from the full settings menu without synthesizing a key press.
    pub fn open_from_menu(&mut self, t: f64, host: &dyn OverlayHost) {
        self.focus_visible = true;
        self.sync_host(t, host);
        self.open_sheet(t);
    }

    fn open_sheet(&mut self, t: f64) {
        if self.sheet_open || !self.pause.allows_sheet() {
            return;
        }
        self.sheet_open = true;
        self.input.reset_held();
        self.relayout();
        self.sheet.set(1.0, t, false);
        self.hint.dismiss(t);
        self.clamp_focus(t, true);
        if self.focus == self.bundle_slot() {
            self.set_focus(0, t, true);
        }
        self.sync_badge(t);
    }

    fn sync_host(&mut self, t: f64, host: &dyn OverlayHost) {
        self.locked = SettingId::ALL
            .into_iter()
            .filter(|&id| host.fixed(id))
            .fold(0, |mask, id| mask | 1 << id.index());
        let Some(held) = host.snapshot() else {
            return;
        };
        for id in SettingId::ALL {
            if self.effective(id) != When::Start && held.known(id) != self.settings.known(id) {
                self.restart.adopt(id, &held);
            }
        }
        self.settings = held;
        self.sync_hud(t);
    }

    fn is_locked(&self, id: SettingId) -> bool {
        self.locked & 1 << id.index() != 0
    }

    fn close_sheet(&mut self, t: f64) {
        if !self.sheet_open {
            return;
        }
        self.sheet_open = false;
        self.fps_base = None;
        self.input.reset_held();
        self.relayout();
        self.sheet.set(0.0, t, false);
        self.sync_badge(t);
    }

    fn focus_slots(&self) -> usize {
        self.rows().len() + self.restart_banner_visible() as usize + 2
    }

    fn set_focus(&mut self, i: usize, t: f64, instant: bool) {
        self.focus = i;
        let instant = instant || self.reduce_motion();
        self.focus_y.set(i as f32 * ROW_H, t, instant);
    }

    fn clamp_focus(&mut self, t: f64, instant: bool) {
        let max = self.focus_slots().saturating_sub(1);
        self.set_focus(self.focus.min(max), t, instant);
    }

    fn set_tab(&mut self, tab: Tab, t: f64) {
        if tab == self.tab {
            return;
        }
        self.tab = tab;
        self.input.reset_held();
        self.relayout();
        self.tab_pos
            .set(tab.index() as f32, t, self.reduce_motion());
        self.set_focus(0, t, true);
    }

    fn set_view_mode(&mut self, mode: ViewMode, t: f64) {
        if mode == self.view_mode {
            return;
        }
        let keep = self.focused();
        self.view_mode = mode;
        self.input.reset_held();
        self.relayout();
        let target = if mode == ViewMode::Advanced { 1.0 } else { 0.0 };
        self.mode.set(target, t, self.reduce_motion());
        let i = keep
            .and_then(|id| self.rows().as_slice().iter().position(|&r| r == id))
            .unwrap_or(0);
        self.set_focus(i, t, true);
    }

    fn sync_hud(&mut self, t: f64) {
        let mode = self.hud_mode();
        let visible = self.hud_vis.value(t) > 0.0 || self.hud_vis.target() > 0.0;
        self.hud_vis
            .set(if mode == HudMode::Off { 0.0 } else { 1.0 }, t, false);
        if mode != HudMode::Off {
            let morph = if mode == HudMode::Expanded { 1.0 } else { 0.0 };
            self.hud_morph.set(morph, t, !visible);
        }
    }

    fn notify(&mut self, kind: ToastKind, seconds: f64, t: f64, host: &mut dyn OverlayHost) {
        self.notice.show(kind, t, seconds);
        host.trigger_toast(kind);
    }

    fn write(
        &mut self,
        id: SettingId,
        v: u8,
        t: f64,
        host: &mut dyn OverlayHost,
    ) -> Result<bool, HostError> {
        let mut next = self.settings;
        if !next.set(id, v) {
            return Ok(false);
        }
        let v = next.get(id);
        let when = match host.apply_live_setting(id, v, self.effective[id.index()]) {
            Ok(when) => when,
            Err(e) => {
                self.undo = None;
                self.notify(ToastKind::ApplyFailed(id), FAILED_SECONDS, t, host);
                return Err(e);
            }
        };
        self.settings = next;
        self.effective[id.index()] = when;
        let live = when != When::Start;
        if live {
            self.restart.mark_applied(id, v);
            let stats = self.telemetry.stats();
            if stats.samples > 0 {
                self.fps_base = Some((stats.fps, t));
            }
        }
        if host.persist_setting(id, v).is_err() {
            self.undo = None;
            self.notify(ToastKind::SaveFailed(id), FAILED_SECONDS, t, host);
        }
        self.refresh_linked(id, live, host);
        if live {
            match id {
                SettingId::PerfHud => self.sync_hud(t),
                SettingId::BootHint if v == value::OFF => self.hint.dismiss(t),
                _ => {}
            }
        }
        if self.sheet_open {
            self.clamp_focus(t, false);
        }
        Ok(true)
    }

    fn refresh_linked(&mut self, id: SettingId, live: bool, host: &mut dyn OverlayHost) {
        let partner = match id {
            SettingId::Upscaler => SettingId::RayReconstruction,
            SettingId::RayReconstruction => SettingId::Upscaler,
            _ => return,
        };
        let Some(v) = host.current(partner) else {
            return;
        };
        self.settings.set(partner, v);
        if live {
            self.restart.mark_applied(partner, v);
        }
    }

    fn edit(&mut self, id: SettingId, v: u8, t: f64, host: &mut dyn OverlayHost) {
        if let Ok(true) = self.write(id, v, t, host) {
            self.undo = None;
            if id == SettingId::MenuStyle && v == value::STYLE_CLASSIC {
                self.full_menu(t, host);
            }
        }
    }

    fn full_menu(&mut self, t: f64, host: &mut dyn OverlayHost) {
        if host.open_full_menu() {
            self.close_sheet(t);
            self.sheet.set(0.0, t, true);
        }
    }

    fn full_menu_slot(&self) -> usize {
        self.focus_slots() - 2
    }

    fn bundle_slot(&self) -> usize {
        self.focus_slots() - 1
    }

    pub fn bundle_focused(&self) -> bool {
        self.sheet_open && self.focus == self.bundle_slot()
    }

    /// Asks the host for a bug bundle (the Quick panel's button or Ctrl+F12) and says so in a toast.
    pub fn request_bug_bundle(&mut self, t: f64, host: &mut dyn OverlayHost) -> bool {
        let t = t.max(self.now);
        if host.request_bug_bundle().is_err() {
            return false;
        }
        self.bundle_since = Some(t);
        self.notify(ToastKind::BundleCapturing, bundle::GIVE_UP_S, t, host);
        true
    }

    fn poll_bundle(&mut self, t: f64, host: &mut dyn OverlayHost) {
        let Some(since) = self.bundle_since else {
            return;
        };
        if let Some(notice) = host.poll_bundle_toast() {
            self.bundle_since = None;
            self.notify(ToastKind::Bundle(notice), bundle::TOAST_S, t, host);
        } else if t - since >= bundle::GIVE_UP_S {
            self.bundle_since = None;
            if self.notice.kind == ToastKind::BundleCapturing {
                self.notice.dismiss(t);
            }
        }
    }

    fn scroll(&mut self, notches: i8, t: f64) {
        let n = self.rows().len();
        if n == 0 {
            return;
        }
        let at = self.focus.min(n - 1) as i32 - i32::from(notches);
        self.set_focus(at.clamp(0, n as i32 - 1) as usize, t, false);
    }

    pub fn full_menu_focused(&self) -> bool {
        self.sheet_open && self.focus == self.full_menu_slot()
    }

    fn step(&mut self, id: SettingId, delta: i32, wrap: bool, t: f64, host: &mut dyn OverlayHost) {
        if self.is_locked(id) {
            return;
        }
        let toggle = id.spec().control == Control::Toggle;
        let v = self.settings.stepped(id, delta, wrap || toggle);
        self.edit(id, v, t, host);
    }

    fn auto_fix(&mut self, t: f64, host: &mut dyn OverlayHost) {
        let mut record = UndoRecord::default();
        for _ in 0..UNDO_MAX {
            let Some(c) = self.conflicts().first() else {
                break;
            };
            let (id, v) = c.fix();
            let old = self.settings.get(id);
            match self.write(id, v, t, host) {
                Ok(true) => {}
                Ok(false) => break,
                Err(_) => return,
            }
            record.push(id, old, self.settings.get(id));
            self.flash[id.index()] = t;
        }
        if record.is_empty() {
            return;
        }
        self.fixed = record;
        if self.notice.shown(t) && matches!(self.notice.kind, ToastKind::SaveFailed(_)) {
            return;
        }
        self.undo = Some(record);
        self.notify(ToastKind::AutoFixed, UNDO_SECONDS, t, host);
    }

    fn undo_fix(&mut self, t: f64, host: &mut dyn OverlayHost) {
        let Some(record) = self.undo.take() else {
            return;
        };
        let mut restored = [(SettingId::Upscaler, 0); UNDO_MAX];
        let mut n = 0;
        let mut failed = false;
        for i in (0..record.len()).rev() {
            let Some((id, old, _)) = record.get(i) else {
                continue;
            };
            if self.write(id, old, t, host).is_err() {
                failed = true;
                break;
            }
            restored[n] = (id, old);
            n += 1;
            self.flash[id.index()] = t;
        }
        if n > 0 {
            host.undo_last(&restored[..n]);
        }
        if !failed
            && !(self.notice.shown(t) && matches!(self.notice.kind, ToastKind::SaveFailed(_)))
        {
            self.notify(ToastKind::Undone, UNDONE_SECONDS, t, host);
        }
    }

    fn later(&mut self, t: f64) {
        let pending = self.pending_restart();
        self.restart.later(pending, &self.settings);
        self.clamp_focus(t, false);
    }

    fn apply(&mut self, action: Action, t: f64, host: &mut dyn OverlayHost) {
        match action {
            Action::ToggleSheet => {
                if self.sheet_open {
                    self.close_sheet(t);
                } else {
                    self.open_from_menu(t, host);
                }
            }
            Action::CycleHud => {
                let requested = HudMode::from_value(self.settings.get(SettingId::PerfHud));
                self.edit(SettingId::PerfHud, requested.next().value(), t, host);
            }
            Action::Device(_) => {}
            Action::FullMenu => self.full_menu(t, host),
            _ if !self.sheet_open => {}
            Action::Hover { x, y } => {
                self.focus_visible = false;
                self.hover_at(x, y);
            }
            Action::Click { .. } => self.focus_visible = false,
            _ => {
                self.hover = None;
                self.focus_visible = true;
            }
        }
        match action {
            Action::ToggleSheet
            | Action::CycleHud
            | Action::Device(_)
            | Action::Hover { .. }
            | Action::FullMenu => {}
            _ if !self.sheet_open => {}
            Action::Nav(dir) => self.nav(dir, t, host),
            Action::Scroll(notches) => self.scroll(notches, t),
            Action::Activate => match self.focused() {
                Some(id) => self.step(id, 1, true, t, host),
                None if self.bundle_focused() => {
                    self.request_bug_bundle(t, host);
                }
                None if self.full_menu_focused() => self.full_menu(t, host),
                None if self.restart_banner_visible() => self.later(t),
                None => {}
            },
            Action::Back => self.close_sheet(t),
            Action::PrevTab => self.set_tab(self.tab.step(-1), t),
            Action::NextTab => self.set_tab(self.tab.step(1), t),
            Action::FixOrUndo => {
                if !self.conflicts().is_empty() {
                    self.auto_fix(t, host);
                } else if self.undo_available() {
                    self.undo_fix(t, host);
                }
            }
            Action::ToggleMode => {
                let next = match self.view_mode {
                    ViewMode::Simple => ViewMode::Advanced,
                    ViewMode::Advanced => ViewMode::Simple,
                };
                self.set_view_mode(next, t);
            }
            Action::Click { x, y, displayed } => self.click(x, y, displayed, t, host),
        }
    }

    fn nav(&mut self, dir: Dir, t: f64, host: &mut dyn OverlayHost) {
        let slots = self.focus_slots();
        match dir {
            Dir::Up if slots > 0 => self.set_focus((self.focus + slots - 1) % slots, t, false),
            Dir::Down if slots > 0 => self.set_focus((self.focus + 1) % slots, t, false),
            Dir::Right if self.full_menu_focused() => self.set_focus(self.bundle_slot(), t, false),
            Dir::Left if self.bundle_focused() => self.set_focus(self.full_menu_slot(), t, false),
            Dir::Left | Dir::Right => {
                if let Some(id) = self.focused() {
                    let delta = if dir == Dir::Left { -1 } else { 1 };
                    self.step(id, delta, id.spec().control != Control::Slider, t, host);
                }
            }
            _ => {}
        }
    }

    fn hit(&self, x: f32, y: f32, displayed: Stamp) -> Option<larp_ui::hits::Hit> {
        let shown = self.presented.filter(|p| p.stamp == displayed)?;
        self.hits
            .iter()
            .zip(self.hit_layout)
            .find(|(m, layout)| m.stamp() == displayed && *layout == self.layout)
            .and_then(|(m, _)| m.test(x, y, displayed, shown.drawn_mask))
    }

    fn hover_at(&mut self, x: f32, y: f32) {
        let row_end = node::ROW_BASE + SETTING_COUNT as u32;
        self.hover = self
            .presented
            .and_then(|p| self.hit(x, y, p.stamp))
            .filter(|hit| (node::ROW_BASE..row_end).contains(&hit.node))
            .map(|hit| SettingId::ALL[(hit.node - node::ROW_BASE) as usize])
            .and_then(|id| self.rows().as_slice().iter().position(|&r| r == id));
    }

    pub fn hovered(&self) -> Option<SettingId> {
        self.hover.and_then(|i| self.rows().as_slice().get(i).copied())
    }

    pub fn focus_ring_visible(&self) -> bool {
        self.focus_visible
    }

    pub fn fps_delta(&self) -> Option<f32> {
        let stats = self.telemetry.stats();
        self.fps_base
            .filter(|(_, at)| self.now - at >= DELTA_SETTLE_S && stats.samples > 0)
            .map(|(base, _)| stats.fps - base)
    }

    fn click(&mut self, x: f32, y: f32, displayed: Stamp, t: f64, host: &mut dyn OverlayHost) {
        if !self.sheet_open {
            return;
        }
        let Some(hit) = self.hit(x, y, displayed) else {
            return;
        };
        let row_end = node::ROW_BASE + SETTING_COUNT as u32;
        let tab_end = node::TAB_BASE + Tab::ALL.len() as u32;
        match hit.node {
            node::SCRIM => self.close_sheet(t),
            node::MODE_SIMPLE => self.set_view_mode(ViewMode::Simple, t),
            node::MODE_ADVANCED => self.set_view_mode(ViewMode::Advanced, t),
            node::FIX if !self.conflicts().is_empty() => self.auto_fix(t, host),
            node::LATER if self.restart_banner_visible() => self.later(t),
            node::UNDO if self.undo_available() => self.undo_fix(t, host),
            node::FULL_MENU => self.full_menu(t, host),
            node::BUG_BUNDLE => {
                self.request_bug_bundle(t, host);
            }
            n if (node::TAB_BASE..tab_end).contains(&n) => {
                self.set_tab(Tab::ALL[(n - node::TAB_BASE) as usize], t)
            }
            n if (node::ROW_BASE..row_end).contains(&n) => {
                let id = SettingId::ALL[(n - node::ROW_BASE) as usize];
                let Some(i) = self.rows().as_slice().iter().position(|&r| r == id) else {
                    return;
                };
                self.set_focus(i, t, false);
                match hit.part {
                    Part::StepLeft => self.step(id, -1, false, t, host),
                    Part::StepRight => self.step(id, 1, false, t, host),
                    Part::Toggle => self.step(id, 1, true, t, host),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn boot_hint_pending(&self) -> bool {
        !self.hint_shown
            && self.pause == GamePauseState::Playing
            && self.live(SettingId::BootHint) == value::ON
    }

    /// Includes timers that can be armed while there is nothing to draw.
    pub fn needs_tick(&self) -> bool {
        !self.is_idle() || self.boot_hint_pending() || self.input.pending_deadline().is_some()
    }

    pub fn is_idle(&self) -> bool {
        let t = self.now;
        !self.sheet_open
            && self.sheet.resting_at(0.0, t)
            && (self.hud_hidden || self.hud_vis.resting_at(0.0, t))
            && !self.hint.active(t)
            && !self.notice.active(t)
            && self.badge.resting_at(0.0, t)
            && self.bundle_since.is_none()
    }

    fn flash_level(&self, id: SettingId) -> f32 {
        let age = self.now - self.flash[id.index()];
        if (0.0..FLASH_CUTOFF_S).contains(&age) {
            (-age / FLASH_DECAY_S).exp() as f32
        } else {
            0.0
        }
    }

    pub fn set_hud_hidden(&mut self, hidden: bool) {
        self.hud_hidden = hidden;
    }

    pub fn view(&self) -> View {
        let t = self.now;
        let mut spark = [0.0; SPARK_FRAMES];
        let spark_n = self.telemetry.spark(&mut spark);
        let pending = self.pending_restart();
        View {
            t,
            reduce_motion: self.reduce_motion(),
            settings: self.settings,
            effective: self.effective,
            locked: self.locked,
            display: self.display,
            sheet: self.sheet.value(t),
            sheet_open: self.sheet_open,
            tab: self.tab,
            tab_pos: self.tab_pos.value(t),
            mode: self.view_mode,
            mode_pos: self.mode.value(t),
            rows: self.rows(),
            hover: self.hover,
            focus_visible: self.focus_visible,
            fps_delta: self.fps_delta(),
            focus: self.focus,
            focus_y: self.focus_y.value(t),
            flash: SettingId::ALL.map(|id| self.flash_level(id)),
            conflicts: self.conflicts(),
            pending,
            banner: self.restart_banner_visible(),
            hud_vis: if self.hud_hidden { 0.0 } else { self.hud_vis.value(t).clamp(0.0, 1.0) },
            hud_morph: self.hud_morph.value(t),
            stats: self.telemetry.stats(),
            spark,
            spark_n,
            status: self.status,
            hint: self.hint.level(t),
            notice: self.notice.level(t),
            notice_kind: self.notice.kind,
            undo_live: self.undo_available(),
            fixed: self.fixed,
            badge: self.badge.value(t).clamp(0.0, 1.0),
            device: self.device(),
        }
    }

    pub fn build(
        &mut self,
        packet: &mut FramePacket,
        text: &mut TextSystem,
        spec: OutputSpec,
        revision: u64,
    ) -> Result<u32, PacketError> {
        check_spec(spec)?;
        if self.last_spec != Some(spec) {
            self.last_spec = Some(spec);
            self.relayout();
        }
        packet.reset(spec, revision);
        let mut error = None;
        if !self.is_idle() {
            text.set_scale(ui_scale(spec.width, spec.height));
            let view = self.view();
            let mut p = Painter::new(packet, text);
            paint::overlay(&mut p, &view);
            error = p
                .error()
                .or((p.depth() != 0).then_some(PacketError::ClipDepth));
        }
        packet.finish();
        packet.set_atlas_generation(text.atlas().generation());
        if let Some(e) = error {
            return Err(e);
        }
        packet.validate(spec)?;
        let slot = self.free_hit_slot();
        let kept = &mut self.hits[slot];
        kept.reset(packet.hits().stamp());
        self.hit_layout[slot] = 0;
        for h in packet.hits().iter() {
            kept.set_slot(h.slot);
            kept.push(h.node, h.part, h.rect, h.clip)?;
        }
        self.hit_layout[slot] = self.layout;
        self.latest_hits = slot;
        self.next_hits = (slot + 1) % HIT_HISTORY;
        Ok(packet.slot_mask())
    }

    fn free_hit_slot(&self) -> usize {
        let on_screen = |i: usize| {
            self.hit_layout[i] != 0
                && self
                    .presented
                    .is_some_and(|p| p.stamp == self.hits[i].stamp())
        };
        (0..HIT_HISTORY)
            .map(|k| (self.next_hits + k) % HIT_HISTORY)
            .find(|&i| !on_screen(i))
            .unwrap_or(self.next_hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bundle::BundleNotice;
    use crate::input::{InputKind, Key, PadButton, PadFamily, Verdict};
    use crate::showcase::{RecordingHost, display_4k};
    use larp_ui::primitives::{Kind, Rect, Shape};

    const SPEC: OutputSpec = OutputSpec::new(1920, 1080, 1);
    const SPEC_4K: OutputSpec = OutputSpec::new(3840, 2160, 1);

    struct Rig {
        shell: OverlayShell,
        host: RecordingHost,
        packet: FramePacket,
        text: TextSystem,
        revision: u64,
        t: f64,
        spec: OutputSpec,
    }

    impl Rig {
        fn with_spec(boot: Settings, spec: OutputSpec) -> Self {
            Self {
                shell: OverlayShell::new(boot, display_4k(), 0.0),
                host: RecordingHost::default(),
                packet: FramePacket::with_capacity(),
                text: TextSystem::new(),
                revision: 0,
                t: 0.0,
                spec,
            }
        }

        fn new(boot: Settings) -> Self {
            Self::with_spec(boot, SPEC)
        }

        fn quiet_boot() -> Settings {
            Settings::defaults()
                .with(SettingId::BootHint, value::OFF)
                .with(SettingId::PerfHud, value::HUD_OFF)
        }

        fn quiet() -> Self {
            Self::new(Self::quiet_boot())
        }

        fn advance(&mut self, dt: f64) {
            self.t += dt;
            self.shell.tick(self.t, &mut self.host);
        }

        fn build_unpresented(&mut self) -> u32 {
            self.revision += 1;
            self.shell
                .build(&mut self.packet, &mut self.text, self.spec, self.revision)
                .expect("packet")
        }

        fn build(&mut self) -> u32 {
            let mask = self.build_unpresented();
            self.shell.presented(self.packet.stamp(), mask);
            mask
        }

        fn key(&mut self, key: Key) -> Verdict {
            let v = self.press(key, true);
            self.press(key, false);
            v
        }

        fn press(&mut self, key: Key, down: bool) -> Verdict {
            self.send(InputKind::Key { key, down }).verdict
        }

        fn pad(&mut self, button: PadButton) {
            for down in [true, false] {
                self.pad_edge(button, down);
            }
        }

        fn pad_edge(&mut self, button: PadButton, down: bool) -> Verdict {
            self.send(InputKind::Pad {
                button,
                down,
                family: PadFamily::Xbox,
            })
            .verdict
        }

        fn send(&mut self, kind: InputKind) -> Routed {
            self.shell
                .handle(InputEvent { t: self.t, kind }, &mut self.host)
        }

        fn row_hit(&self, id: SettingId, part: Part) -> Rect {
            let node = node::ROW_BASE + id.index() as u32;
            self.shell
                .hit_map()
                .iter()
                .find(|h| h.node == node && h.part == part)
                .unwrap_or_else(|| panic!("no {part:?} hit for {id:?}"))
                .rect
        }

        fn hit_center(&self, node: u32, part: Option<Part>) -> (f32, f32) {
            let h = self
                .shell
                .hit_map()
                .iter()
                .find(|h| h.node == node && part.is_none_or(|p| h.part == p))
                .unwrap_or_else(|| panic!("no hit for node {node}"));
            (h.rect.x + h.rect.w * 0.5, h.rect.y + h.rect.h * 0.5)
        }

        fn arrows(&self, id: SettingId) -> ((f32, f32), (f32, f32)) {
            let row = self.row_hit(id, Part::Label);
            let center = |shape: Shape| {
                let found: Vec<(f32, f32)> = self
                    .packet
                    .quads()
                    .iter()
                    .filter(|q| q.kind() == Kind::Solid && q.shape == shape as u8)
                    .map(|q| ((q.rect[0] + q.rect[2]) * 0.5, (q.rect[1] + q.rect[3]) * 0.5))
                    .filter(|&(x, y)| row.contains(x, y))
                    .collect();
                assert_eq!(found.len(), 1, "{id:?} {shape:?}: {found:?}");
                found[0]
            };
            (center(Shape::TriangleLeft), center(Shape::TriangleRight))
        }

        fn click(&mut self, at: (f32, f32), displayed: Stamp) -> Verdict {
            let v = self.pointer(at, displayed, true);
            self.pointer(at, displayed, false);
            v
        }

        fn pointer(&mut self, at: (f32, f32), displayed: Stamp, down: bool) -> Verdict {
            self.send(InputKind::PointerButton {
                x: at.0,
                y: at.1,
                down,
                displayed,
            })
            .verdict
        }

        fn focus(&mut self, id: SettingId) {
            let i = self
                .shell
                .rows()
                .as_slice()
                .iter()
                .position(|&r| r == id)
                .unwrap_or_else(|| panic!("{id:?} is not on {:?}", self.shell.tab()));
            self.shell.set_focus(i, self.t, true);
        }

        fn open_settled(&mut self) -> Stamp {
            self.key(Key::F10);
            self.advance(1.0);
            self.build();
            self.packet.stamp()
        }

        fn assert_closed_gate(&mut self) {
            assert!(self.shell.is_idle());
            assert_eq!(self.build(), 0);
            assert!(self.packet.quads().is_empty());
            assert!(self.packet.glass().is_empty());
            assert!(self.packet.hits().is_empty());
            assert!(self.shell.hit_map().is_empty());
        }
    }

    #[test]
    fn the_closed_gate_is_empty_before_and_after_a_full_open_close_cycle() {
        let mut r = Rig::quiet();
        r.advance(0.016);
        r.assert_closed_gate();
        r.key(Key::F10);
        r.advance(0.3);
        assert_ne!(r.build(), 0);
        assert!(!r.packet.glass().is_empty());
        r.key(Key::F9);
        r.advance(0.3);
        r.build();
        r.key(Key::Escape);
        r.key(Key::F9);
        r.key(Key::F9);
        assert_eq!(r.shell.hud_mode(), HudMode::Off);
        r.advance(0.05);
        assert!(!r.shell.is_idle());
        r.advance(3.0);
        r.assert_closed_gate();
    }

    #[test]
    fn keyboard_and_pad_wrap_focus_but_wheel_stops_at_the_edge() {
        let mut r = Rig::quiet();
        r.open_settled();
        r.shell.set_focus(0, r.t, true);
        r.shell.scroll(1, r.t);
        assert_eq!(r.shell.focus, 0);
        r.key(Key::Up);
        assert_eq!(r.shell.focus, r.shell.bundle_slot());
        r.key(Key::Down);
        assert_eq!(r.shell.focus, 0);
        r.pad(PadButton::DpadUp);
        assert_eq!(r.shell.focus, r.shell.focus_slots() - 1);
        r.pad(PadButton::DpadDown);
        assert_eq!(r.shell.focus, 0);
    }

    #[test]
    fn arrows_cycle_choices_and_stop_at_both_slider_ends() {
        for id in [SettingId::Refresh, SettingId::Sharpening] {
            let last = id.spec().options.len() as u8 - 1;
            for (start, key, wrapped) in [(0, Key::Left, last), (last, Key::Right, 0)] {
                let mut r = Rig::new(Rig::quiet_boot().with(id, start));
                r.open_settled();
                r.focus(id);
                r.key(key);
                let expected = if id.spec().control == Control::Slider { start } else { wrapped };
                assert_eq!(r.shell.settings.get(id), expected, "{id:?} {key:?}");
            }
        }
    }

    #[test]
    fn fresh_settings_show_the_compact_hud() {
        let mut r = Rig::new(Settings::defaults());
        assert_eq!(r.shell.hud_mode(), HudMode::Compact);
        assert_ne!(r.build() & larp_ui::primitives::SLOT_CORNER, 0);
    }

    #[test]
    fn the_boot_hint_shows_once_and_fades_at_four_seconds() {
        let mut r = Rig::new(Settings::defaults().with(SettingId::PerfHud, value::HUD_OFF));
        r.shell.set_pause_state(GamePauseState::Loading, 0.0);
        assert!(!r.shell.needs_tick());
        r.shell.set_pause_state(GamePauseState::Playing, 0.0);
        assert!(r.shell.is_idle() && r.shell.needs_tick());
        r.advance(0.016);
        assert!(r.shell.hint_visible());
        assert!(r.shell.needs_tick());
        assert_eq!(r.host.toasts, vec![ToastKind::BootHint]);
        r.advance(3.9);
        assert!(r.shell.hint_visible());
        assert_eq!(r.build(), larp_ui::primitives::SLOT_TOP);
        r.advance(0.2);
        assert!(!r.shell.hint_visible());
        assert_eq!(r.shell.toast_state(), ToastState::Visible);
        r.advance(2.0);
        assert_eq!(r.shell.toast_state(), ToastState::Hidden);
        r.shell.set_pause_state(GamePauseState::Loading, r.t);
        r.shell.set_pause_state(GamePauseState::Playing, r.t);
        r.advance(0.5);
        assert!(!r.shell.hint_visible());
        assert_eq!(r.host.toasts.len(), 1);
        assert!(!r.shell.needs_tick());
        r.assert_closed_gate();
    }

    #[test]
    fn a_closed_sheet_ticks_until_a_notice_finishes_fading() {
        let mut r = Rig::quiet();
        assert!(!r.shell.needs_tick());
        r.shell.notify(ToastKind::Undone, 1.0, r.t, &mut r.host);
        assert!(r.shell.needs_tick());
        r.advance(0.5);
        assert_eq!(r.shell.toast_state(), ToastState::Visible);
        r.advance(0.6);
        assert!(r.shell.needs_tick());
        r.advance(3.0);
        assert_eq!(r.shell.toast_state(), ToastState::Hidden);
        assert!(!r.shell.needs_tick());
    }

    #[test]
    fn the_native_pause_menu_takes_over_from_the_sheet_and_shows_the_badge() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        assert_eq!(r.shell.sheet_state(), SheetState::Open);
        r.shell
            .set_pause_state(GamePauseState::NativePauseMenu, r.t);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
        assert!(r.shell.badge_visible());
        r.advance(1.5);
        assert_ne!(r.build(), 0);
        assert_eq!(r.key(Key::Escape), Verdict::Pass);
        assert_eq!(r.key(Key::Enter), Verdict::Pass);
        r.key(Key::F10);
        assert_eq!(r.shell.sheet_state(), SheetState::Open);
        assert!(!r.shell.badge_visible());
        r.shell.set_pause_state(GamePauseState::Cutscene, r.t);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
        assert_eq!(r.key(Key::F10), Verdict::Pass);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
    }

    #[test]
    fn the_pause_menu_chord_hands_the_forwarded_select_release_back_to_the_game() {
        let mut r = Rig::quiet();
        r.shell
            .set_pause_state(GamePauseState::NativePauseMenu, r.t);
        assert_eq!(r.pad_edge(PadButton::Select, true), Verdict::Pass);
        r.t += 0.05;
        assert_eq!(r.pad_edge(PadButton::Start, true), Verdict::Consume);
        assert_eq!(r.shell.sheet_state(), SheetState::Open);
        r.t += 0.2;
        assert_eq!(r.pad_edge(PadButton::Select, false), Verdict::Pass);
        assert_eq!(r.pad_edge(PadButton::Start, false), Verdict::Consume);
        assert!(!r.shell.input().game_holds_anything());
    }

    #[test]
    fn f9_cycles_the_hud_through_the_single_write_path() {
        let mut r = Rig::quiet();
        let mut seen = Vec::new();
        for _ in 0..3 {
            r.key(Key::F9);
            seen.push(r.shell.hud_mode());
        }
        assert_eq!(seen, [HudMode::Compact, HudMode::Expanded, HudMode::Off]);
        let writes: Vec<_> = r
            .host
            .applied
            .iter()
            .filter(|w| w.0 == SettingId::PerfHud)
            .map(|w| w.1)
            .collect();
        assert_eq!(writes, [1, 2, 0]);
        assert_eq!(r.host.persisted.len(), 3);
    }

    #[test]
    fn auto_fix_repairs_flashes_and_undo_restores_through_the_host() {
        let boot = Rig::quiet_boot()
            .with(SettingId::RayReconstruction, value::ON)
            .with(SettingId::Upscaler, 1);
        let mut r = Rig::new(boot);
        r.key(Key::F10);
        assert_eq!(r.shell.conflicts().first(), Some(Conflict::RayReconstruction));
        r.key(Key::X);
        assert!(r.shell.conflicts().is_empty());
        assert_eq!(r.shell.settings().get(SettingId::RayReconstruction), value::OFF);
        assert!(r.shell.flash_level(SettingId::RayReconstruction) > 0.99);
        assert!(r.shell.undo_available());
        assert_eq!(r.host.toasts, vec![ToastKind::AutoFixed]);
        r.advance(0.5);
        assert!(r.shell.flash_level(SettingId::RayReconstruction) < 0.3);
        r.key(Key::X);
        assert_eq!(r.shell.conflicts().first(), Some(Conflict::RayReconstruction));
        assert_eq!(
            r.host.undone,
            vec![vec![(SettingId::RayReconstruction, value::ON)]]
        );
        assert_eq!(r.host.toasts, vec![ToastKind::AutoFixed, ToastKind::Undone]);
        assert!(!r.shell.undo_available());
    }

    #[test]
    fn auto_fix_clears_every_conflict_in_one_press() {
        let boot = Rig::quiet_boot()
            .with(SettingId::StreamlineFg, value::ON)
            .with(SettingId::RayReconstruction, value::ON)
            .with(SettingId::Upscaler, 1)
            .with(SettingId::Refresh, value::FPS_60)
            .with(SettingId::FrameGen, value::FG_3X);
        let mut r = Rig::new(boot);
        r.key(Key::F10);
        assert_eq!(r.shell.conflicts().count(), Conflict::ALL.len() as u32);
        r.key(Key::X);
        assert!(r.shell.conflicts().is_empty());
        r.key(Key::X);
        assert_eq!(r.shell.conflicts().count(), Conflict::ALL.len() as u32);
        assert_eq!(r.shell.settings(), &boot);
    }

    #[test]
    fn a_manual_edit_after_auto_fix_retires_the_undo_and_keeps_the_toast_honest() {
        let boot = Rig::quiet_boot()
            .with(SettingId::Refresh, value::FPS_60)
            .with(SettingId::FrameGen, value::FG_3X);
        let mut r = Rig::new(boot);
        r.key(Key::F10);
        r.key(Key::X);
        assert_eq!(r.shell.settings().get(SettingId::FrameGen), value::FG_2X);
        assert!(r.shell.undo_available());
        r.focus(SettingId::FrameGen);
        r.key(Key::Left);
        assert_eq!(r.shell.settings().get(SettingId::FrameGen), value::FG_OFF);
        assert!(!r.shell.undo_available());
        assert!(!r.shell.view().undo_live);
        let undone = r.host.undone.len();
        r.key(Key::X);
        assert_eq!(r.shell.settings().get(SettingId::FrameGen), value::FG_OFF);
        assert_eq!(r.host.undone.len(), undone);
        let v = r.shell.view();
        assert_eq!(v.notice_kind, ToastKind::AutoFixed);
        assert_eq!(
            v.fixed.get(0),
            Some((SettingId::FrameGen, value::FG_3X, value::FG_2X))
        );
    }

    #[test]
    fn closing_the_sheet_hides_undo_and_x_reaches_the_game() {
        let boot = Rig::quiet_boot()
            .with(SettingId::RayReconstruction, value::ON)
            .with(SettingId::Upscaler, 1);
        let mut r = Rig::new(boot);
        r.key(Key::F10);
        r.key(Key::X);
        assert!(r.shell.undo_available());
        r.key(Key::Escape);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
        assert!(!r.shell.undo_available());
        assert!(!r.shell.view().undo_live);
        assert_eq!(r.key(Key::X), Verdict::Pass);
        assert!(r.host.undone.is_empty());
        assert_eq!(r.shell.settings().get(SettingId::RayReconstruction), value::OFF);
    }

    #[test]
    fn the_restart_banner_tracks_running_values_and_respects_later() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.shell.set_tab(Tab::Display, r.t);
        r.focus(SettingId::RtQuality);
        r.key(Key::Right);
        assert_eq!(r.shell.pending_restart().count(), 1);
        assert!(r.shell.restart_banner_visible());
        r.key(Key::Left);
        assert!(r.shell.pending_restart().is_empty());
        assert!(!r.shell.restart_banner_visible());
        r.key(Key::Right);
        r.advance(0.5);
        r.build();
        let later = r.hit_center(node::LATER, None);
        let stamp = r.packet.stamp();
        r.click(later, stamp);
        assert!(!r.shell.restart_banner_visible());
        assert_eq!(r.shell.pending_restart().count(), 1);
    }

    #[test]
    fn a_host_that_cannot_apply_live_downgrades_the_badge_and_counts_as_a_restart() {
        let mut r = Rig::quiet();
        r.host.force_restart = Some(SettingId::Hdr);
        r.key(Key::F10);
        r.shell.set_tab(Tab::Display, r.t);
        r.focus(SettingId::Hdr);
        r.key(Key::Enter);
        assert_eq!(r.shell.effective(SettingId::Hdr), When::Start);
        assert!(r.shell.pending_restart().contains(SettingId::Hdr));
    }

    #[test]
    fn a_live_value_put_back_to_boot_is_pending_once_the_host_downgrades_it() {
        let boot = Rig::quiet_boot().with(SettingId::Sharpening, 1);
        let mut r = Rig::new(boot);
        r.key(Key::F10);
        r.focus(SettingId::Sharpening);
        r.key(Key::Right);
        assert_eq!(r.shell.settings().get(SettingId::Sharpening), 2);
        assert_eq!(r.shell.effective(SettingId::Sharpening), When::Now);
        assert!(r.shell.pending_restart().is_empty());
        r.host.force_restart = Some(SettingId::Sharpening);
        r.key(Key::Left);
        assert_eq!(r.shell.settings().get(SettingId::Sharpening), 1);
        assert_eq!(r.shell.effective(SettingId::Sharpening), When::Start);
        assert_eq!(r.shell.pending_restart().count(), 1);
        assert!(r.shell.pending_restart().contains(SettingId::Sharpening));
        assert!(r.shell.restart_banner_visible());
    }

    #[test]
    fn a_host_apply_error_rolls_back_persists_nothing_and_says_so() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.focus(SettingId::Sharpening);
        let before = *r.shell.settings();
        r.host.fail_apply = Some(SettingId::Sharpening);
        r.key(Key::Right);
        assert_eq!(r.shell.settings(), &before);
        assert!(r.host.applied.is_empty());
        assert!(r.host.persisted.is_empty());
        assert!(r.shell.pending_restart().is_empty());
        assert_eq!(
            r.host.toasts,
            vec![ToastKind::ApplyFailed(SettingId::Sharpening)]
        );
        assert_eq!(
            r.shell.view().notice_kind,
            ToastKind::ApplyFailed(SettingId::Sharpening)
        );
    }

    #[test]
    fn a_failed_auto_fix_keeps_the_conflict_and_offers_no_undo() {
        let boot = Rig::quiet_boot()
            .with(SettingId::RayReconstruction, value::ON)
            .with(SettingId::Upscaler, 1);
        let mut r = Rig::new(boot);
        r.host.fail_apply = Some(SettingId::RayReconstruction);
        r.key(Key::F10);
        r.key(Key::X);
        assert_eq!(r.shell.conflicts().first(), Some(Conflict::RayReconstruction));
        assert!(!r.shell.undo_available());
        assert!(r.host.persisted.is_empty());
        assert_eq!(
            r.host.toasts,
            vec![ToastKind::ApplyFailed(SettingId::RayReconstruction)]
        );
    }

    #[test]
    fn a_persist_error_keeps_the_live_value_and_never_claims_it_was_saved() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.focus(SettingId::Sharpening);
        r.host.fail_persist = Some(SettingId::Sharpening);
        r.key(Key::Right);
        assert_eq!(r.shell.settings().get(SettingId::Sharpening), 1);
        assert_eq!(r.host.applied.len(), 1);
        assert!(r.host.persisted.is_empty());
        assert_eq!(
            r.host.toasts,
            vec![ToastKind::SaveFailed(SettingId::Sharpening)]
        );
        assert_eq!(
            r.shell.view().notice_kind,
            ToastKind::SaveFailed(SettingId::Sharpening)
        );
        r.advance(0.3);
        r.build();
        assert!(r.shell.toast_state() == ToastState::Visible);
    }

    #[test]
    fn a_hud_change_the_host_defers_to_restart_has_no_live_effect() {
        let mut r = Rig::quiet();
        r.host.force_restart = Some(SettingId::PerfHud);
        r.key(Key::F9);
        assert_eq!(
            r.shell.settings().get(SettingId::PerfHud),
            value::HUD_COMPACT
        );
        assert_eq!(r.shell.hud_mode(), HudMode::Off);
        assert!(r.shell.pending_restart().contains(SettingId::PerfHud));
        r.advance(1.0);
        assert_eq!(r.shell.view().hud_vis, 0.0);
        assert!(r.shell.is_idle());
        assert_eq!(r.build(), 0);
    }

    #[test]
    fn f9_after_a_deferred_hud_change_cycles_from_the_requested_mode() {
        let mut r = Rig::quiet();
        r.host.force_restart = Some(SettingId::PerfHud);
        let mut requested = Vec::new();
        for _ in 0..3 {
            r.key(Key::F9);
            requested.push(r.shell.settings().get(SettingId::PerfHud));
            assert_eq!(r.shell.hud_mode(), HudMode::Off);
        }
        assert_eq!(
            requested,
            [value::HUD_COMPACT, value::HUD_EXPANDED, value::HUD_OFF]
        );
        let writes: Vec<_> = r
            .host
            .applied
            .iter()
            .filter(|w| w.0 == SettingId::PerfHud)
            .map(|w| w.1)
            .collect();
        assert_eq!(writes, [1, 2, 0]);
    }

    #[test]
    fn a_sheet_the_renderer_did_not_draw_never_receives_clicks() {
        use larp_ui::primitives::{SLOT_CORNER, SLOT_MIDDLE};
        let boot = Rig::quiet_boot().with(SettingId::PerfHud, value::HUD_COMPACT);
        let mut r = Rig::new(boot);
        r.key(Key::F10);
        r.advance(1.0);
        let built = r.build_unpresented();
        assert_eq!(
            built & (SLOT_MIDDLE | SLOT_CORNER),
            SLOT_MIDDLE | SLOT_CORNER
        );
        let shown = r.packet.stamp();
        let id = SettingId::Sharpening;
        let at = r.hit_center(node::ROW_BASE + id.index() as u32, Some(Part::StepRight));
        let before = *r.shell.settings();
        let focus = r.shell.focused();
        let calls = r.host.calls();
        r.shell.presented(shown, SLOT_CORNER);
        assert_eq!(r.click(at, shown), Verdict::Consume);
        assert_eq!(r.shell.settings(), &before);
        assert_eq!(r.shell.focused(), focus);
        assert_eq!(r.host.calls(), calls);
        assert!(r.shell.view().sheet_open);
        r.shell.presented(shown, SLOT_MIDDLE | SLOT_CORNER);
        r.click(at, shown);
        assert_eq!(r.shell.settings().get(id), before.get(id) + 1);
    }

    #[test]
    fn the_painted_arrows_step_and_the_label_and_value_only_focus_at_1x_and_2x() {
        #[derive(Clone, Copy, Debug)]
        enum Arrow {
            Left,
            Right,
        }
        let cases = [
            (
                SettingId::Upscaler,
                value::UPSCALER_DLSS,
                [(Arrow::Right, 1), (Arrow::Left, 0), (Arrow::Left, 0)],
            ),
            (
                SettingId::RtQuality,
                value::RT_AUTO,
                [(Arrow::Left, 2), (Arrow::Right, 3), (Arrow::Right, 3)],
            ),
        ];
        for spec in [SPEC, SPEC_4K] {
            let scale = spec.width as f32 / 1920.0;
            for (id, start, steps) in cases {
                let mut r = Rig::with_spec(Rig::quiet_boot().with(id, start), spec);
                r.open_settled();
                if !id.spec().quick {
                    r.shell.set_tab(id.spec().home, r.t);
                }
                r.focus(SettingId::Sharpening);
                r.build();
                let stamp = r.packet.stamp();
                let label = r.row_hit(id, Part::Label);
                let ((lx, cy), (rx, _)) = r.arrows(id);
                let calls = r.host.calls();
                let before = *r.shell.settings();
                r.click((label.x + 40.0 * scale, cy), stamp);
                assert_eq!(r.shell.focused(), Some(id), "{spec:?} {id:?} label");
                assert_eq!(r.shell.settings(), &before);
                assert_eq!(r.host.calls(), calls);
                r.focus(SettingId::Sharpening);
                r.build();
                let stamp = r.packet.stamp();
                r.click(((lx + rx) * 0.5, cy), stamp);
                assert_eq!(r.shell.focused(), Some(id), "{spec:?} {id:?} value");
                assert_eq!(r.shell.settings(), &before);
                assert_eq!(r.host.calls(), calls);
                for (arrow, want) in steps {
                    r.build();
                    let stamp = r.packet.stamp();
                    let (left, right) = r.arrows(id);
                    let at = match arrow {
                        Arrow::Left => left,
                        Arrow::Right => right,
                    };
                    let was = r.shell.settings().get(id);
                    let writes = r.host.applied.len();
                    r.click(at, stamp);
                    assert_eq!(
                        r.shell.settings().get(id),
                        want,
                        "{spec:?} {id:?} {arrow:?} at {at:?}"
                    );
                    assert_eq!(r.host.applied.len() - writes, usize::from(want != was));
                }
            }
        }
    }

    #[test]
    fn toggles_flip_from_their_track() {
        let mut r = Rig::quiet();
        r.shell.set_tab(Tab::Display, r.t);
        let stamp = r.open_settled();
        let on = r.shell.settings().is_on(SettingId::Hdr);
        r.click(
            r.hit_center(
                node::ROW_BASE + SettingId::Hdr.index() as u32,
                Some(Part::Toggle),
            ),
            stamp,
        );
        assert_eq!(r.shell.settings().is_on(SettingId::Hdr), !on);
    }

    #[test]
    fn clicks_resolve_only_against_the_frame_that_was_presented() {
        let mut r = Rig::quiet();
        let shown = r.open_settled();
        let id = SettingId::Sharpening;
        let at = r.hit_center(node::ROW_BASE + id.index() as u32, Some(Part::StepRight));
        let start = r.shell.settings().get(id);
        r.advance(0.016);
        r.build_unpresented();
        let queued = r.packet.stamp();
        r.click(at, queued);
        assert_eq!(r.shell.settings().get(id), start);
        r.click(at, shown);
        assert_eq!(r.shell.settings().get(id), start + 1);
        for _ in 0..HIT_HISTORY + 2 {
            r.advance(0.016);
            r.build_unpresented();
        }
        r.click(at, shown);
        assert_eq!(r.shell.settings().get(id), start + 2);
        let stale = Stamp {
            epoch: shown.epoch,
            revision: shown.revision.wrapping_sub(5),
        };
        r.click(at, stale);
        assert_eq!(r.shell.settings().get(id), start + 2);
    }

    #[test]
    fn an_old_sharpening_click_after_switching_to_controls_changes_nothing() {
        let mut r = Rig::quiet();
        let quick = r.open_settled();
        let id = SettingId::Sharpening;
        let at = r.hit_center(node::ROW_BASE + id.index() as u32, Some(Part::StepRight));
        let before = *r.shell.settings();
        r.shell.set_tab(Tab::Controls, r.t);
        let focus = r.shell.focused();
        let calls = r.host.calls();
        r.click(at, quick);
        r.build();
        r.click(at, quick);
        assert_eq!(r.shell.settings(), &before);
        assert_eq!(r.host.calls(), calls);
        assert_eq!(r.shell.tab(), Tab::Controls);
        assert_eq!(r.shell.focused(), focus);
    }

    #[test]
    fn a_row_hidden_by_the_active_tab_is_never_stepped_from_a_current_map() {
        let mut r = Rig::quiet();
        let quick = r.open_settled();
        let id = SettingId::Sharpening;
        let at = r.hit_center(node::ROW_BASE + id.index() as u32, Some(Part::StepRight));
        let before = *r.shell.settings();
        r.shell.tab = Tab::Controls;
        let calls = r.host.calls();
        r.click(at, quick);
        assert_eq!(r.shell.settings(), &before);
        assert_eq!(r.host.calls(), calls);
    }

    #[test]
    fn a_click_from_before_a_mode_switch_changes_nothing() {
        let mut r = Rig::quiet();
        r.shell.set_tab(Tab::Upscaling, r.t);
        let simple = r.open_settled();
        let id = SettingId::FrameGen;
        let at = r.hit_center(node::ROW_BASE + id.index() as u32, Some(Part::StepRight));
        let before = *r.shell.settings();
        r.key(Key::M);
        assert_eq!(r.shell.view_mode(), ViewMode::Advanced);
        let calls = r.host.calls();
        r.click(at, simple);
        assert_eq!(r.shell.settings(), &before);
        assert_eq!(r.host.calls(), calls);
    }

    #[test]
    fn a_click_from_before_a_resize_changes_nothing() {
        let mut r = Rig::quiet();
        let small = r.open_settled();
        let id = SettingId::Sharpening;
        let at = r.hit_center(node::ROW_BASE + id.index() as u32, Some(Part::StepRight));
        let before = *r.shell.settings();
        r.spec = OutputSpec::new(2560, 1440, 2);
        r.build_unpresented();
        r.click(at, small);
        assert_eq!(r.shell.settings(), &before);
        assert_eq!(r.host.calls(), 0);
    }

    #[test]
    fn a_click_on_a_closed_sheet_reaches_the_game_and_changes_nothing() {
        let mut r = Rig::quiet();
        let open = r.open_settled();
        let id = SettingId::Sharpening;
        let at = r.hit_center(node::ROW_BASE + id.index() as u32, Some(Part::StepRight));
        let before = *r.shell.settings();
        r.key(Key::Escape);
        assert_eq!(r.click(at, open), Verdict::Pass);
        assert_eq!(r.shell.settings(), &before);
        assert_eq!(r.host.calls(), 0);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
    }

    #[test]
    fn clicking_the_dimmed_game_closes_the_sheet() {
        let mut r = Rig::quiet();
        let stamp = r.open_settled();
        r.click((40.0, 500.0), stamp);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
    }

    fn held_right_then(after: impl FnOnce(&mut Rig)) -> usize {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.focus(SettingId::Sharpening);
        r.press(Key::Right, true);
        assert_eq!(r.host.applied.len(), 1);
        assert!(r.shell.input().repeating());
        after(&mut r);
        let writes = r.host.applied.len();
        for _ in 0..10 {
            r.advance(0.1);
        }
        r.host.applied.len() - writes
    }

    #[test]
    fn focus_loss_stops_a_held_repeat() {
        assert_eq!(
            held_right_then(|r| {
                r.send(InputKind::FocusLost);
            }),
            0
        );
    }

    #[test]
    fn closing_and_reopening_the_sheet_stops_a_held_repeat() {
        assert_eq!(
            held_right_then(|r| {
                r.key(Key::F10);
                r.key(Key::F10);
                assert_eq!(r.shell.sheet_state(), SheetState::Open);
            }),
            0
        );
    }

    #[test]
    fn a_tab_switch_stops_a_held_repeat() {
        assert_eq!(
            held_right_then(|r| {
                r.shell.set_tab(Tab::Quick.step(1), r.t);
                r.focus(SettingId::FrameGen);
            }),
            0
        );
    }

    #[test]
    fn a_held_repeat_keeps_going_without_an_interruption() {
        assert!(held_right_then(|_| {}) > 0);
    }

    #[test]
    fn a_pause_change_stops_a_held_repeat_even_when_the_sheet_stays_open() {
        let mut r = Rig::quiet();
        r.shell
            .set_pause_state(GamePauseState::NativePauseMenu, r.t);
        r.key(Key::F10);
        assert_eq!(r.shell.sheet_state(), SheetState::Open);
        r.focus(SettingId::Sharpening);
        r.press(Key::Right, true);
        r.shell.set_pause_state(GamePauseState::Playing, r.t);
        assert_eq!(r.shell.sheet_state(), SheetState::Open);
        let writes = r.host.applied.len();
        for _ in 0..10 {
            r.advance(0.1);
        }
        assert_eq!(r.host.applied.len(), writes);
    }

    #[test]
    fn a_controller_disconnect_stops_a_held_dpad_repeat() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.focus(SettingId::Sharpening);
        r.pad_edge(PadButton::DpadRight, true);
        r.send(InputKind::ControllerDisconnected);
        let writes = r.host.applied.len();
        for _ in 0..10 {
            r.advance(0.1);
        }
        assert_eq!(r.host.applied.len(), writes);
    }

    #[test]
    fn simple_and_advanced_keep_the_focused_setting() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.key(Key::Tab);
        assert_eq!(r.shell.tab(), Tab::Upscaling);
        r.focus(SettingId::FrameGen);
        r.pad(PadButton::Y);
        assert_eq!(r.shell.view_mode(), ViewMode::Advanced);
        assert_eq!(r.shell.focused(), Some(SettingId::FrameGen));
        r.key(Key::M);
        assert_eq!(r.shell.view_mode(), ViewMode::Simple);
        assert_eq!(r.shell.focused(), Some(SettingId::FrameGen));
    }

    #[test]
    fn reduce_motion_snaps_focus_but_keeps_the_sheet_fade() {
        let boot = Rig::quiet_boot().with(SettingId::ReduceMotion, value::ON);
        let mut r = Rig::new(boot);
        r.key(Key::F10);
        r.key(Key::Down);
        assert_eq!(r.shell.view().focus_y, ROW_H);
        r.advance(0.05);
        let v = r.shell.view();
        assert!(v.sheet > 0.0 && v.sheet < 1.0);
        assert!(v.reduce_motion);
    }

    fn frames(r: &mut Rig, ms: f32) {
        for _ in 0..SPARK_FRAMES {
            r.shell.push_frame_sample(FrameSample {
                frame_ms: ms,
                gpu_ms: Some(ms * 0.8),
                cpu_ms: 0.0,
            });
        }
    }

    #[test]
    fn hovering_a_row_marks_it_at_once_and_leaving_the_rows_clears_it() {
        let mut r = Rig::quiet();
        r.open_settled();
        let id = SettingId::Upscaler;
        let index = r.shell.rows().as_slice().iter().position(|&x| x == id).expect("on the tab");
        let (x, y) = r.hit_center(node::ROW_BASE + id.index() as u32, Some(Part::Label));
        r.send(InputKind::PointerMove { x, y });
        assert_eq!(r.shell.hovered(), Some(id));
        assert_eq!(r.shell.view().hover, Some(index), "no fade-in: the very next view has it");
        r.send(InputKind::PointerMove { x: 40.0, y: 500.0 });
        assert_eq!(r.shell.hovered(), None);
    }

    #[test]
    fn pointer_motion_hides_the_ring_and_keys_or_pads_take_the_hover_away() {
        let mut r = Rig::quiet();
        r.open_settled();
        let (x, y) = r.hit_center(node::ROW_BASE + SettingId::Upscaler.index() as u32, Some(Part::Label));
        r.send(InputKind::PointerMove { x, y });
        assert!(!r.shell.focus_ring_visible(), "the mouse is now in charge");
        assert_eq!(r.shell.view().hover, Some(0));
        r.key(Key::Down);
        assert!(r.shell.focus_ring_visible());
        assert_eq!(r.shell.hovered(), None);
        assert_eq!(r.shell.view().explained(), r.shell.focused());
        r.send(InputKind::PointerMove { x, y });
        assert_eq!(r.shell.hovered(), Some(SettingId::Upscaler));
        r.pad(PadButton::DpadDown);
        assert!(r.shell.focus_ring_visible());
        assert_eq!(r.shell.view().hover, None);
    }

    #[test]
    fn restart_badges_start_from_the_host_timing_not_the_catalog() {
        let mut r = Rig::quiet();
        let glyphs = SettingId::Prompts;
        r.host.timing = vec![(SettingId::Hdr, When::Start), (glyphs, When::Start)];
        assert_eq!(r.shell.effective(SettingId::Hdr), When::Reset);
        r.shell.adopt_timing(&r.host);
        assert_eq!(r.shell.effective(SettingId::Hdr), When::Start);
        assert_eq!(r.shell.effective(glyphs), When::Start);
        assert_eq!(r.shell.view().effective[glyphs.index()], When::Start);
        assert_eq!(r.shell.effective(SettingId::Sharpening), When::Now);
        r.key(Key::F10);
        r.shell.set_tab(Tab::Controls, r.t);
        r.focus(glyphs);
        r.key(Key::Right);
        assert_eq!(r.host.applied.last(), Some(&(glyphs, 1, When::Start)));
        assert!(r.shell.pending_restart().contains(glyphs));
    }

    #[test]
    fn leaving_dlss_rr_refreshes_the_ray_reconstruction_row_from_the_host() {
        let boot = Rig::quiet_boot().with(SettingId::RayReconstruction, value::ON);
        let mut r = Rig::new(boot);
        r.host.holds = vec![(SettingId::RayReconstruction, value::OFF)];
        r.key(Key::F10);
        r.shell.set_tab(Tab::Upscaling, r.t);
        r.focus(SettingId::Upscaler);
        r.key(Key::Right);
        assert_eq!(r.shell.settings().get(SettingId::Upscaler), 1);
        assert_eq!(r.shell.settings().get(SettingId::RayReconstruction), value::OFF);
        assert!(r.shell.conflicts().is_empty());
        assert!(r.shell.pending_restart().is_empty());
        assert!(r.host.applied.iter().all(|w| w.0 != SettingId::RayReconstruction));
    }

    #[test]
    fn an_unknown_saved_choice_is_kept_until_the_player_edits_that_row() {
        let boot = Rig::quiet_boot().with_unknown(SettingId::Refresh);
        let mut r = Rig::new(boot);
        r.key(Key::F10);
        r.shell.set_tab(Tab::Display, r.t);
        r.focus(SettingId::Sharpening);
        r.key(Key::Right);
        assert!(r.host.applied.iter().all(|w| w.0 != SettingId::Refresh));
        assert!(r.host.persisted.iter().all(|w| w.0 != SettingId::Refresh));
        assert_eq!(r.shell.settings().label(SettingId::Refresh), "Custom");
        r.focus(SettingId::Refresh);
        r.key(Key::Right);
        assert_eq!(r.host.persisted.last(), Some(&(SettingId::Refresh, value::FPS_UNLIMITED)));
        assert_eq!(r.shell.settings().label(SettingId::Refresh), "Unlimited");
    }

    #[test]
    fn all_settings_closes_the_quick_box_and_hands_off_by_click_pad_and_shift_f10() {
        let mut r = Rig::quiet();
        let stamp = r.open_settled();
        let at = r.hit_center(node::FULL_MENU, Some(Part::Button));
        r.click(at, stamp);
        assert_eq!(r.host.full_menus, 1);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);

        r.open_settled();
        for _ in 0..r.shell.rows().len() {
            r.pad(PadButton::DpadDown);
        }
        assert!(r.shell.full_menu_focused());
        r.pad(PadButton::A);
        assert_eq!(r.host.full_menus, 2);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);

        r.open_settled();
        assert_eq!(r.key(Key::ShiftF10), Verdict::Consume);
        assert_eq!(r.host.full_menus, 3);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);

        assert_eq!(r.key(Key::ShiftF10), Verdict::Consume);
        assert_eq!(r.host.full_menus, 4);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);

        r.host.refuse_full_menu = true;
        r.open_settled();
        r.key(Key::ShiftF10);
        assert_eq!(r.shell.sheet_state(), SheetState::Open, "a refused hand-off keeps the box");
        assert!(r.host.applied.is_empty() && r.host.persisted.is_empty());
    }

    #[test]
    fn choosing_the_classic_menu_style_saves_it_and_hands_off_at_once() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.shell.set_tab(Tab::Controls, r.t);
        r.focus(SettingId::MenuStyle);
        r.key(Key::Right);
        assert_eq!(r.host.persisted, vec![(SettingId::MenuStyle, value::STYLE_CLASSIC)]);
        assert_eq!(r.host.full_menus, 1);
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
        r.key(Key::F10);
        r.shell.set_tab(Tab::Controls, r.t);
        r.focus(SettingId::MenuStyle);
        r.key(Key::Left);
        assert_eq!(r.host.persisted.last(), Some(&(SettingId::MenuStyle, value::STYLE_QUICK)));
        assert_eq!(r.host.full_menus, 1);
        assert_eq!(r.shell.sheet_state(), SheetState::Open);
    }

    #[test]
    fn the_full_menu_hand_off_hides_the_box_at_once() {
        let mut r = Rig::quiet();
        r.open_settled();
        assert_eq!(r.key(Key::ShiftF10), Verdict::Consume);
        assert_eq!(r.host.full_menus, 1);
        assert_eq!(r.shell.view().sheet, 0.0, "no closing slide over the full menu");
        let stamp = r.open_settled();
        let at = r.hit_center(node::FULL_MENU, Some(Part::Button));
        r.click(at, stamp);
        assert_eq!(r.host.full_menus, 2);
        assert_eq!(r.shell.view().sheet, 0.0);
    }

    #[test]
    fn coming_back_from_the_full_menu_reads_the_host_again_and_keeps_restarts_pending() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.shell.set_tab(Tab::Display, r.t);
        r.focus(SettingId::RtQuality);
        r.key(Key::Right);
        assert!(r.shell.pending_restart().contains(SettingId::RtQuality));
        r.shell.set_tab(Tab::Controls, r.t);
        r.focus(SettingId::MenuStyle);
        r.key(Key::Right);
        assert_eq!(r.host.full_menus, 1);

        r.host.held = Some(
            r.shell
                .settings()
                .with(SettingId::MenuStyle, value::STYLE_QUICK)
                .with(SettingId::Refresh, value::FPS_30)
                .with_unknown(SettingId::UpscaleQuality),
        );
        r.key(Key::F10);
        assert_eq!(r.shell.sheet_state(), SheetState::Open);
        let s = *r.shell.settings();
        assert_eq!(s.known(SettingId::MenuStyle), Some(value::STYLE_QUICK));
        assert_eq!(s.known(SettingId::Refresh), Some(value::FPS_30));
        assert_eq!(s.label(SettingId::UpscaleQuality), "Custom");
        let pending = r.shell.pending_restart();
        assert!(pending.contains(SettingId::RtQuality), "a restart chosen before the visit stays pending");
        assert!(!pending.contains(SettingId::Refresh) && !pending.contains(SettingId::UpscaleQuality));

        r.shell.set_tab(Tab::Controls, r.t);
        r.focus(SettingId::MenuStyle);
        r.key(Key::Right);
        assert_eq!(r.host.persisted.last(), Some(&(SettingId::MenuStyle, value::STYLE_CLASSIC)));
        assert_eq!(r.host.full_menus, 2);
    }

    #[test]
    fn a_row_fixed_at_launch_is_drawn_locked_and_never_changes() {
        let id = SettingId::StreamlineFg;
        let actionable = |r: &Rig| {
            let row = node::ROW_BASE + id.index() as u32;
            r.shell
                .hit_map()
                .iter()
                .any(|h| h.node == row && matches!(h.part, Part::Toggle | Part::StepLeft | Part::StepRight))
        };
        let mut free = Rig::quiet();
        free.open_settled();
        free.shell.set_tab(Tab::Upscaling, free.t);
        free.build();
        assert!(actionable(&free));

        let mut r = Rig::quiet();
        r.host.fixed = vec![id];
        r.open_settled();
        r.shell.set_tab(Tab::Upscaling, r.t);
        r.build();
        let stamp = r.packet.stamp();
        assert!(!actionable(&r));
        let before = *r.shell.settings();
        r.focus(id);
        for key in [Key::Enter, Key::Right, Key::Left] {
            r.key(key);
        }
        let row = r.row_hit(id, Part::Label);
        r.click((row.x + row.w * 0.5, row.y + row.h * 0.5), stamp);
        assert_eq!(*r.shell.settings(), before);
        assert!(r.host.applied.is_empty() && r.host.persisted.is_empty());
    }

    #[test]
    fn close_and_release_input_leave_nothing_held_for_the_overlay() {
        let mut r = Rig::quiet();
        r.open_settled();
        assert_eq!(r.press(Key::Down, true), Verdict::Consume);
        assert_eq!(r.pad_edge(PadButton::DpadDown, true), Verdict::Consume);
        r.shell.close(r.t);
        let replays = r.shell.release_input();
        assert!(replays.is_empty());
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
        assert_eq!(r.shell.input().key_owner(Key::Down), None);
        assert_eq!(r.shell.input().pad_owner(PadButton::DpadDown), None);
        assert!(!r.shell.input().repeating());
        assert_eq!(r.press(Key::Down, false), Verdict::Pass);
        assert_eq!(r.pad_edge(PadButton::DpadDown, false), Verdict::Pass);
    }

    #[test]
    fn the_focus_ring_shows_for_keys_and_pads_and_hides_after_a_click() {
        let mut r = Rig::quiet();
        let stamp = r.open_settled();
        assert!(r.shell.focus_ring_visible(), "opened from the keyboard");
        let at = r.hit_center(node::ROW_BASE + SettingId::Sharpening.index() as u32, Some(Part::StepRight));
        r.click(at, stamp);
        assert!(!r.shell.focus_ring_visible(), "a mouse click hides the ring");
        r.key(Key::Down);
        assert!(r.shell.focus_ring_visible());
        r.click(at, r.packet.stamp());
        r.pad(PadButton::DpadDown);
        assert!(r.shell.focus_ring_visible());
        r.click(at, r.packet.stamp());
        r.key(Key::Tab);
        assert!(r.shell.focus_ring_visible(), "a tab switch by key shows it on the new tab");
    }

    #[test]
    fn a_live_change_shows_the_frame_rate_it_gained_or_lost_once_it_settles() {
        let mut r = Rig::quiet();
        frames(&mut r, 1000.0 / 60.0);
        r.open_settled();
        r.focus(SettingId::Sharpening);
        r.key(Key::Right);
        assert_eq!(r.shell.fps_delta(), None, "nothing until the new frames have settled");
        frames(&mut r, 1000.0 / 80.0);
        r.advance(DELTA_SETTLE_S + 0.1);
        let gained = r.shell.fps_delta().expect("a delta once settled");
        assert!((gained - 20.0).abs() < 0.5, "{gained}");
        assert_eq!(r.shell.view().fps_delta, Some(gained));

        r.key(Key::Right);
        frames(&mut r, 1000.0 / 75.0);
        r.advance(DELTA_SETTLE_S + 0.1);
        let lost = r.shell.fps_delta().expect("a new baseline at each live change");
        assert!((lost + 5.0).abs() < 0.5, "{lost}");

        r.key(Key::F10);
        assert_eq!(r.shell.fps_delta(), None, "closing forgets the baseline");
    }

    #[test]
    fn a_restart_only_change_takes_no_frame_rate_baseline() {
        let mut r = Rig::quiet();
        frames(&mut r, 1000.0 / 60.0);
        r.open_settled();
        r.shell.set_tab(Tab::Display, r.t);
        r.focus(SettingId::RtQuality);
        r.key(Key::Right);
        assert_eq!(r.shell.effective(SettingId::RtQuality), When::Start);
        frames(&mut r, 1000.0 / 90.0);
        r.advance(DELTA_SETTLE_S + 0.1);
        assert_eq!(r.shell.fps_delta(), None);
    }

    #[test]
    fn the_open_settings_leave_most_of_the_game_undimmed() {
        let mut r = Rig::quiet();
        r.open_settled();
        let left = SPEC.width as f32 * 0.68;
        for q in r.packet.quads() {
            assert!(q.rect[0] >= left, "a quad reaches into the game at {:?}", q.rect);
        }
        for g in r.packet.glass() {
            assert!(g.rect[0] as f32 >= left, "glass reaches into the game at {:?}", g.rect);
        }
    }

    #[test]
    fn an_oversized_spark_count_is_clamped_before_slicing() {
        let mut text = TextSystem::new();
        let mut packet = FramePacket::with_capacity();
        let expanded = crate::showcase::states(SPEC_4K).unwrap().remove(2).1;
        let mut v = expanded.view();
        v.spark_n = usize::MAX;
        text.set_scale(ui_scale(SPEC_4K.width, SPEC_4K.height));
        packet.reset(SPEC_4K, 1);
        let mut p = Painter::new(&mut packet, &mut text);
        paint::overlay(&mut p, &v);
        assert!(p.error().is_none());
    }

    #[test]
    fn out_of_range_viewports_are_rejected_before_any_cast() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        r.advance(1.0);
        for (w, h) in [
            (0, 1080),
            (1920, 0),
            (MAX_OUTPUT_DIM + 1, 1080),
            (1920, MAX_OUTPUT_DIM + 1),
            (u32::MAX, u32::MAX),
            (1 << 31, 1 << 31),
        ] {
            let spec = OutputSpec::new(w, h, 9);
            let got = r.shell.build(&mut r.packet, &mut r.text, spec, 1);
            let want = if w == 0 || h == 0 {
                PacketError::ZeroOutput
            } else {
                PacketError::OutputTooLarge {
                    width: w,
                    height: h,
                }
            };
            assert_eq!(got, Err(want), "{w}x{h}");
        }
        let edge = OutputSpec::new(MAX_OUTPUT_DIM, 1, 10);
        assert!(r.shell.build(&mut r.packet, &mut r.text, edge, 2).is_ok());
    }

    #[test]
    fn every_overlay_state_builds_inside_packet_limits_at_4k() {
        let spec = SPEC_4K;
        let mut text = TextSystem::new();
        let mut packet = FramePacket::with_capacity();
        for (name, mut shell) in crate::showcase::states(spec).unwrap() {
            let mask = shell
                .build(&mut packet, &mut text, spec, 1)
                .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_ne!(mask, 0, "{name}");
            let counts = packet.validate(spec).unwrap();
            assert!(counts.glass <= larp_ui::primitives::MAX_GLASS, "{name}");
            let replacement = text.atlas().replacement_uv();
            for q in packet.quads() {
                if q.kind() == larp_ui::primitives::Kind::Glyph {
                    assert_ne!(
                        q.uv, replacement,
                        "{name}: a glyph is missing from the font"
                    );
                }
            }
            for g in packet.glass() {
                let r = Rect::new(
                    g.rect[0] as f32,
                    g.rect[1] as f32,
                    (g.rect[2] - g.rect[0]) as f32,
                    (g.rect[3] - g.rect[1]) as f32,
                );
                assert!(r.w > 0.0 && r.h > 0.0 && r.right() <= 3840.0 && r.bottom() <= 2160.0);
            }
        }
    }

    fn row_label(r: &Rig, id: SettingId) -> Option<larp_ui::hits::Hit> {
        let node = node::ROW_BASE + id.index() as u32;
        r.shell
            .hit_map()
            .iter()
            .find(|h| h.node == node && h.part == Part::Label)
            .copied()
    }

    fn shows_whole(h: &larp_ui::hits::Hit) -> bool {
        h.rect.y >= h.clip.y && h.rect.bottom() <= h.clip.bottom()
    }

    #[test]
    fn the_bundle_button_asks_the_host_once_and_its_toast_runs_its_course() {
        let mut r = Rig::quiet();
        let stamp = r.open_settled();
        let at = r.hit_center(node::BUG_BUNDLE, Some(Part::Button));
        r.click(at, stamp);
        assert_eq!(r.host.bundles, 1);
        assert_eq!(r.host.toasts.last(), Some(&ToastKind::BundleCapturing));
        assert_eq!(r.shell.view().notice_kind, ToastKind::BundleCapturing);
        r.advance(1.0);
        assert_eq!(r.shell.view().notice_kind, ToastKind::BundleCapturing);

        let saved = BundleNotice::saved("bug-repro-20261215-192500.zip");
        r.host.bundle_done = Some(saved);
        r.advance(0.05);
        assert_eq!(r.shell.view().notice_kind, ToastKind::Bundle(saved));
        assert_eq!(r.host.toasts.last(), Some(&ToastKind::Bundle(saved)));
        r.key(Key::F10);
        r.advance(bundle::TOAST_S - 1.0);
        assert!(!r.shell.is_idle());
        r.advance(3.0);
        r.assert_closed_gate();
        assert_eq!(r.host.bundles, 1);
    }

    #[test]
    fn a_short_notice_over_capturing_keeps_the_bundle_polled_after_the_sheet_closes() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        assert!(r.shell.request_bug_bundle(r.t, &mut r.host));
        r.focus(SettingId::Sharpening);
        r.host.fail_apply = Some(SettingId::Sharpening);
        r.key(Key::Right);
        assert_eq!(r.shell.view().notice_kind, ToastKind::ApplyFailed(SettingId::Sharpening));
        r.key(Key::F10);
        r.advance(FAILED_SECONDS + 2.0);
        assert_eq!(r.shell.view().notice, 0.0);
        assert!(!r.shell.is_idle(), "the bundle is still waited on");
        let saved = BundleNotice::saved("bug-repro-20261215-192500.zip");
        r.host.bundle_done = Some(saved);
        r.advance(0.05);
        assert_eq!(r.shell.view().notice_kind, ToastKind::Bundle(saved));
        r.advance(bundle::TOAST_S + 1.0);
        r.assert_closed_gate();
    }

    #[test]
    fn giving_up_on_a_bundle_takes_down_only_its_own_notice() {
        let mut r = Rig::quiet();
        r.key(Key::F10);
        assert!(r.shell.request_bug_bundle(r.t, &mut r.host));
        r.focus(SettingId::Sharpening);
        r.advance(bundle::GIVE_UP_S - 1.0);
        r.host.fail_apply = Some(SettingId::Sharpening);
        r.key(Key::Right);
        r.advance(1.5);
        assert_eq!(r.shell.view().notice_kind, ToastKind::ApplyFailed(SettingId::Sharpening));
        assert!(r.shell.view().notice > 0.0, "the failure toast runs its course");

        let mut r = Rig::quiet();
        assert!(r.shell.request_bug_bundle(r.t, &mut r.host));
        r.advance(bundle::GIVE_UP_S + 0.5);
        r.advance(1.0);
        assert_eq!(r.shell.view().notice, 0.0);
        r.assert_closed_gate();
    }

    #[test]
    fn reopening_the_sheet_moves_focus_off_the_bundle_button() {
        let mut r = Rig::quiet();
        r.open_settled();
        let rows = r.shell.rows().as_slice().to_vec();
        for _ in 0..rows.len() {
            r.key(Key::Down);
        }
        r.key(Key::Right);
        assert!(r.shell.bundle_focused());
        r.key(Key::F10);
        r.advance(1.0);
        r.open_settled();
        assert!(!r.shell.bundle_focused());
        assert_eq!(r.shell.focused(), rows.first().copied());
        r.key(Key::Enter);
        assert_eq!(r.host.bundles, 0, "a reopen and Enter never starts a bundle");
    }

    #[test]
    fn the_full_menu_and_bundle_buttons_sit_side_by_side_for_keys_and_pads() {
        let mut r = Rig::quiet();
        r.open_settled();
        let rows = r.shell.rows().as_slice().to_vec();
        for _ in 0..rows.len() {
            r.key(Key::Down);
        }
        assert!(r.shell.full_menu_focused());
        r.key(Key::Right);
        assert!(r.shell.bundle_focused() && !r.shell.full_menu_focused());
        r.key(Key::Right);
        assert!(r.shell.bundle_focused());
        r.key(Key::Enter);
        assert_eq!(r.host.bundles, 1);
        r.advance(bundle::COOLDOWN_S);
        r.pad(PadButton::A);
        assert_eq!(r.host.bundles, 2);
        r.key(Key::Left);
        assert!(r.shell.full_menu_focused());
        assert_eq!(r.host.full_menus, 0);
        r.key(Key::Up);
        assert_eq!(r.shell.focused(), rows.last().copied());
    }

    #[test]
    fn a_bundle_asked_for_in_play_toasts_and_then_leaves_the_closed_gate_empty() {
        let mut r = Rig::quiet();
        r.advance(0.016);
        r.assert_closed_gate();
        assert!(r.shell.request_bug_bundle(r.t, &mut r.host));
        assert_eq!(r.shell.sheet_state(), SheetState::Closed);
        r.advance(0.3);
        assert_ne!(r.build(), 0);
        assert!(r.packet.hits().is_empty() && r.shell.hit_map().is_empty());
        r.host.bundle_done = Some(BundleNotice::failed());
        r.advance(0.05);
        assert_eq!(r.shell.view().notice_kind, ToastKind::Bundle(BundleNotice::failed()));
        r.advance(bundle::TOAST_S + 1.0);
        r.assert_closed_gate();
    }

    #[test]
    fn a_refused_or_silent_bundle_never_leaves_a_toast_hanging() {
        let mut r = Rig::quiet();
        r.advance(0.016);
        r.host.refuse_bundle = true;
        assert!(!r.shell.request_bug_bundle(r.t, &mut r.host));
        assert!(r.host.toasts.is_empty());
        r.assert_closed_gate();

        r.host.refuse_bundle = false;
        assert!(r.shell.request_bug_bundle(r.t, &mut r.host));
        r.advance(bundle::GIVE_UP_S - 1.0);
        assert!(!r.shell.is_idle());
        r.advance(2.0);
        r.advance(2.0);
        r.assert_closed_gate();
        r.host.bundle_done = Some(BundleNotice::saved("late.zip"));
        r.advance(0.1);
        r.assert_closed_gate();
    }

    #[test]
    fn the_wheel_moves_focus_through_the_rows_and_stops_at_either_end() {
        let mut r = Rig::quiet();
        r.open_settled();
        let rows = r.shell.rows().as_slice().to_vec();
        r.send(InputKind::Wheel { notches: -3 });
        assert_eq!(r.shell.focused(), Some(rows[3]));
        r.send(InputKind::Wheel { notches: -100 });
        assert_eq!(r.shell.focused(), rows.last().copied());
        r.send(InputKind::Wheel { notches: 2 });
        assert_eq!(r.shell.focused(), Some(rows[rows.len() - 3]));
        r.send(InputKind::Wheel { notches: 100 });
        assert_eq!(r.shell.focused(), Some(rows[0]));
    }

    #[test]
    fn every_quick_row_shows_whole_with_its_blurb_at_1080p_1440p_and_4k() {
        for spec in [SPEC, OutputSpec::new(2560, 1440, 1), SPEC_4K] {
            let mut r = Rig::with_spec(Rig::quiet_boot(), spec);
            r.open_settled();
            let rows = r.shell.rows().as_slice().to_vec();
            assert_eq!(rows.len(), 10);
            for &focus in &rows {
                r.focus(focus);
                r.advance(1.0);
                r.build();
                assert_eq!(r.shell.view().explained(), Some(focus), "{spec:?}");
                for &id in &rows {
                    assert!(row_label(&r, id).is_some_and(|h| shows_whole(&h)), "{spec:?} focus {focus:?}: {id:?} is cut off");
                }
            }
        }
    }

    #[test]
    fn rows_that_overflow_scroll_to_keep_the_focused_one_whole() {
        let boot = Rig::quiet_boot()
            .with(SettingId::RayReconstruction, value::ON)
            .with(SettingId::Upscaler, 1);
        let mut r = Rig::new(boot);
        r.open_settled();
        assert!(!r.shell.conflicts().is_empty());
        let rows = r.shell.rows().as_slice().to_vec();
        let (first, last) = (rows[0], rows[rows.len() - 1]);
        r.focus(last);
        r.advance(1.0);
        r.build();
        assert!(row_label(&r, last).is_some_and(|h| shows_whole(&h)));
        assert!(
            row_label(&r, first).is_none_or(|h| !shows_whole(&h)),
            "ten rows, the blurb and the conflict card overflow at 1080p"
        );
        let (cut, h) = rows
            .iter()
            .find_map(|&id| row_label(&r, id).filter(|h| !shows_whole(h)).map(|h| (id, h)))
            .expect("a row half scrolled out");
        let stamp = r.packet.stamp();
        let above = (h.rect.x + 8.0, (h.rect.y + h.clip.y) * 0.5);
        assert!(h.rect.contains(above.0, above.1) && !h.clip.contains(above.0, above.1));
        let hit = r.shell.hit_map().test(above.0, above.1, stamp, u32::MAX);
        assert!(hit.is_none_or(|x| x.node != h.node), "{cut:?} takes a click outside its view");
        r.focus(first);
        r.advance(1.0);
        r.build();
        assert!(row_label(&r, first).is_some_and(|h| shows_whole(&h)));
        assert!(row_label(&r, last).is_none_or(|h| !shows_whole(&h)));
    }
}
