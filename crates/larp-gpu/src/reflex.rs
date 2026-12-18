//! Reflex (NVIDIA's low latency mode): the driver holds the title's update
//! thread at the start of a game tick until the card can take the frame that
//! tick makes, so the frame's input is read as late as it can be and no
//! frame waits in the queue behind another.
//!
//! The driver needs two things from an application: a call in which it may
//! sleep, just before a frame's simulation reads its input, and markers that
//! say where a frame's simulation, its submission and its present begin and
//! end, each with the frame's number. The title has neither (a console has
//! no such driver), so the layer gives both from what it knows of the
//! title's frame:
//!
//! - The sleep and the simulation's markers stand around the title's
//!   in-game tick (`larp_game::hooks::Hooks::ingame_tick`), on its update
//!   thread: the tick runs the job graph that reads the pads, updates the
//!   game, then waits for the render thread and builds the frame's draws.
//! - The submission begins where the title's submit thread begins a frame
//!   (the origin event, [`crate::frame`]) and ends at its present; the
//!   present's markers stand around the layer's present of it. With frame
//!   generation that is where the frame is handed over: the driver puts the
//!   number on the swap chain's next present, whichever picture that shows.
//!
//! A frame's number is given at its tick and has to stand on its present,
//! which another thread makes a tick or two later. It goes there with the
//! frame, by the three places where the title hands a frame on:
//!
//! - The update thread flips the frame heaps once in the tick, when the
//!   render thread has finished the frame before and before it is let into
//!   this one ([`frame_built`]): the tick's number waits there for the
//!   render thread. A number still waiting from an earlier flip is of a
//!   frame the render thread never began.
//! - The render thread begins a frame by posting its token item to the
//!   submit thread ([`frame_posted`], `Hooks::post_frame_token`): the
//!   number joins a queue in the items' order, or with no number waiting
//!   (a frame no tick built: the loading screen) a new one does.
//! - The submit thread runs that item as the origin event and takes the
//!   queue's oldest number; the present that follows carries it.
//!
//! A tick that builds no frame (a change of the game's state) marks a
//! simulation whose number no present takes.
//!
//! The calls are NVAPI's (`nvapi64.dll`): the driver's own on Windows, and
//! under Proton dxvk-nvapi's, which hands them to vkd3d-proton's low latency
//! device (`VK_NV_low_latency2`). dxvk-nvapi numbers the frames anew in the
//! order it first sees each; vkd3d-proton takes the number 0 as none,
//! expects the presents' numbers to rise, and gives each submission the
//! lowest number of a simulation start above the last present's end. Numbers
//! from one counter, first marked at their ticks and presented in the ticks'
//! order, meet all of it; where frames of ticks and frames of none mix (into
//! and out of the loading screen) a present can come out of order, and
//! vkd3d-proton then leaves it without a number.
//!
//! The mode is asked for ([`set`]: off, on, or on with boost, which also
//! holds the card at its highest clock whatever the load) by the layer's
//! settings, at the start and from its menu while the title runs. What is
//! asked for is given to the driver by the title's thread that next comes
//! to a tick, an origin event or a present, so NVAPI is first called where
//! the host device is sure to be there, and is not loaded at all while the
//! mode stays off.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::{AcqRel, Acquire, Relaxed, Release}};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows::core::Interface;

/// NVAPI's functions, by their numbers for `nvapi_QueryInterface`.
const INITIALIZE: u32 = 0x0150_E828;
const SET_SLEEP_MODE: u32 = 0xAC1C_A9E0;
const SLEEP: u32 = 0x852C_D1D2;
const SET_LATENCY_MARKER: u32 = 0xD998_4C05;

/// `NV_SET_SLEEP_MODE_PARAMS_V1`.
#[repr(C)]
struct SleepMode {
    version: u32,
    low_latency: u8,
    boost: u8,
    /// The shortest frame the driver's sleep allows, 0 for no limit.
    minimum_interval_us: u32,
    use_markers: u8,
    use_min_queue_time: u8,
    reserved: [u8; 30],
}

/// `NV_LATENCY_MARKER_PARAMS_V1`.
#[repr(C)]
struct Marker {
    version: u32,
    frame: u64,
    kind: u32,
    reserved0: u64,
    reserved: [u8; 56],
}

const _: () = assert!(size_of::<SleepMode>() == 44 && size_of::<Marker>() == 88);

/// A structure's version word: its size, and version 1 above it.
const fn version<T>() -> u32 {
    size_of::<T>() as u32 | 1 << 16
}

/// `NV_LATENCY_MARKER_TYPE`.
#[derive(Clone, Copy)]
#[repr(u32)]
enum Kind {
    SimulationStart = 0,
    SimulationEnd = 1,
    SubmitStart = 2,
    SubmitEnd = 3,
    PresentStart = 4,
    PresentEnd = 5,
}

struct Api {
    /// Through Streamline (`crate::slfg`, whose frame generation needs its
    /// Reflex): the NVAPI fields are not used.
    streamline: bool,
    /// The host device (it lives as long as the process), as NVAPI takes it.
    device: usize,
    set_sleep_mode: unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32,
    sleep: unsafe extern "C" fn(*mut c_void) -> i32,
    marker: unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32,
}

/// What the driver's low latency mode is asked to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Mode {
    Off = 0,
    On = 1,
    /// On, and the card held at its highest clock.
    Boost = 2,
}

/// NVAPI's calls, or why there are none; looked for when the mode is first
/// asked to be on.
static API: OnceLock<Result<Api, String>> = OnceLock::new();
/// The mode asked for, the one last given to the driver (`NONE` before the
/// first), and whether the driver has the mode on.
static WANTED: AtomicU8 = AtomicU8::new(Mode::On as u8);
static GIVEN: AtomicU64 = AtomicU64::new(NONE);
static ACTIVE: AtomicBool = AtomicBool::new(false);
const NONE: u64 = u64::MAX;
static LIMITER_REFUSED: AtomicBool = AtomicBool::new(false);
static SLEEP_REFUSED: AtomicBool = AtomicBool::new(false);
static SLEEP_REFUSALS: AtomicU32 = AtomicU32::new(0);
static RESET: AtomicBool = AtomicBool::new(false);
static TICKS: AtomicU64 = AtomicU64::new(0);
static APPLIED: AtomicU64 = AtomicU64::new(0);

const BACKEND_UNLOADED: u8 = 0;
const BACKEND_NVAPI: u8 = 1;
const BACKEND_SKODAR: u8 = 2;
const BACKEND_STREAMLINE: u8 = 3;
const EPOCH_MASK: u64 = (1 << 24) - 1;
const SLEEP_REFUSALS_TO_LATCH: u32 = 3;
const CLEAR_RETRIES: u8 = 3;
const CLEAR_RETRY_TICKS: u64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Setting {
    mode: u8,
    backend: u8,
    interval_us: u32,
}

impl Setting {
    const fn key(self) -> u64 {
        (self.mode as u64 & 0xF) | (self.backend as u64 & 0xF) << 4 | (self.interval_us as u64) << 8
    }

    const fn on(self) -> bool {
        self.mode != Mode::Off as u8
    }

    const fn cleared(self) -> Self {
        Self { interval_us: 0, ..self }
    }

    fn same(self, other: Self, rebind: bool) -> bool {
        self.mode == other.mode && self.interval_us == other.interval_us && (!rebind || self.backend == other.backend)
    }
}

const fn key_mode(key: u64) -> u8 {
    (key & 0xF) as u8
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Driver {
    accepted: Option<Setting>,
    attempted: Option<Setting>,
    stuck: Option<Setting>,
    retries: u8,
    retry_at: u64,
    limiter_refused: bool,
    refused: bool,
}

impl Driver {
    const fn new() -> Self {
        Self { accepted: None, attempted: None, stuck: None, retries: 0, retry_at: 0, limiter_refused: false, refused: false }
    }

    fn active(&self) -> bool {
        self.accepted.is_some_and(Setting::on)
    }

    fn held_interval_us(&self) -> u32 {
        let accepted = self.accepted.map_or(0, |a| a.interval_us);
        self.stuck.map_or(accepted, |s| s.interval_us.max(accepted))
    }

    fn held(&self) -> (u8, u32) {
        (self.accepted.map_or(BACKEND_UNLOADED, |a| a.backend), self.held_interval_us())
    }

    fn give(&mut self, want: Setting, rebind: bool, tick: u64, send: &mut dyn FnMut(Setting) -> i32) -> bool {
        let before = *self;
        if self.retry_stuck(tick, send) && self.attempted != self.accepted {
            self.attempted = None;
        }
        if self.attempted.is_none_or(|a| !a.same(want, rebind)) {
            let released = !rebind || self.release_old_provider(want, tick, send);
            let landing = if released { want } else { want.cleared() };
            if self.attempted.is_none_or(|a| !a.same(landing, rebind)) {
                self.attempted = Some(landing);
                self.apply(landing, tick, send);
            }
        }
        (self.accepted, self.stuck, self.limiter_refused) != (before.accepted, before.stuck, before.limiter_refused)
    }

    fn reset(&mut self, tick: u64, send: &mut dyn FnMut(Setting) -> i32) {
        if let Some(held) = self.accepted.filter(|a| a.interval_us != 0) {
            self.clear(held, tick, send);
        }
        self.attempted = None;
        self.limiter_refused = false;
    }

    fn retry_stuck(&mut self, tick: u64, send: &mut dyn FnMut(Setting) -> i32) -> bool {
        let Some(stuck) = self.stuck else { return false };
        if self.retries >= CLEAR_RETRIES || tick < self.retry_at {
            return false;
        }
        self.retries += 1;
        self.clear(stuck, tick, send)
    }

    fn clear(&mut self, held: Setting, tick: u64, send: &mut dyn FnMut(Setting) -> i32) -> bool {
        let zero = self.attempted.filter(|a| a.backend == held.backend && a.interval_us == 0).unwrap_or(held.cleared());
        if send(zero) == 0 {
            if self.accepted.is_some_and(|a| a.backend == held.backend) {
                self.accepted = Some(zero);
            }
            self.stuck = None;
            self.retries = 0;
            true
        } else {
            if self.stuck.is_none() {
                self.retries = 0;
            }
            self.stuck = Some(held);
            self.retry_at = tick + CLEAR_RETRY_TICKS;
            false
        }
    }

    fn release_old_provider(&mut self, want: Setting, tick: u64, send: &mut dyn FnMut(Setting) -> i32) -> bool {
        match self.accepted {
            Some(old)
                if old.backend != want.backend
                    && old.backend != BACKEND_UNLOADED
                    && old.interval_us != 0
                    && self.stuck.is_none_or(|s| s.backend != old.backend) =>
            {
                self.clear(old, tick, send)
            }
            _ => self.stuck.is_none_or(|s| s.backend == want.backend),
        }
    }

    fn accept(&mut self, setting: Setting) {
        if self.stuck.is_some_and(|s| s.backend == setting.backend) {
            self.stuck = None;
            self.retries = 0;
        }
        self.accepted = Some(setting);
    }

    fn apply(&mut self, want: Setting, tick: u64, send: &mut dyn FnMut(Setting) -> i32) {
        self.refused = false;
        if send(want) == 0 {
            self.limiter_refused &= want.interval_us == 0;
            self.accept(want);
            return;
        }
        if want.interval_us != 0 {
            self.limiter_refused = true;
            if send(want.cleared()) == 0 {
                self.accept(want.cleared());
                return;
            }
        }
        self.refused = true;
        if let Some(held) = self.accepted.filter(|a| a.backend == want.backend && a.interval_us != 0 && a.interval_us != want.interval_us) {
            self.stuck = Some(held);
            self.retries = 0;
            self.retry_at = tick + CLEAR_RETRY_TICKS;
        }
    }
}

static DRIVER: Mutex<Driver> = Mutex::new(Driver::new());

fn backend() -> u8 {
    #[cfg(test)]
    if let Some(live) = testing::LIVE_BACKEND.get() {
        return live;
    }
    let loaded = match API.get() {
        Some(Ok(api)) => Some(api.streamline),
        _ => None,
    };
    backend_from(loaded, crate::slfg::reflex_ready(), crate::skodar::reflex_ready(), crate::pacing::active())
}

fn backend_from(loaded: Option<bool>, sl_ready: bool, skodar_ready: bool, paced: bool) -> u8 {
    match loaded {
        Some(true) if skodar_ready => BACKEND_SKODAR,
        Some(true) => BACKEND_STREAMLINE,
        Some(false) if paced && (sl_ready || skodar_ready) => BACKEND_UNLOADED,
        Some(false) => BACKEND_NVAPI,
        None => BACKEND_UNLOADED,
    }
}

fn routed(published: u8, live: u8) -> Option<u8> {
    (published == live && published != BACKEND_UNLOADED).then_some(published)
}

fn call_backend() -> Option<u8> {
    let live = backend();
    if !crate::pacing::active() {
        return Some(live);
    }
    let published = applied().setting.backend;
    let route = routed(published, live);
    BACKEND_MISMATCH.store(route.is_none(), Relaxed);
    route
}

static BACKEND_MISMATCH: AtomicBool = AtomicBool::new(false);

fn backend_name(backend: u8) -> &'static str {
    match backend {
        BACKEND_NVAPI => "nvapi",
        BACKEND_SKODAR => "skodar_sl",
        BACKEND_STREAMLINE => "streamline",
        _ => "unloaded",
    }
}

fn wanted_setting(mode: u8, interval_us: u32) -> Setting {
    Setting { mode, backend: backend(), interval_us: if mode == Mode::Off as u8 { 0 } else { interval_us } }
}

fn given_mode() -> Option<u8> {
    let given = GIVEN.load(Relaxed);
    (given != NONE).then(|| key_mode(given))
}

/// Asks for `mode`, from any thread at any time.
pub fn set(mode: Mode) {
    WANTED.store(mode as u8, Relaxed);
}

/// For the settings menu: how the mode stands now.
pub fn status() -> String {
    let wanted = wanted_now();
    if given_mode() != Some(wanted) {
        return larp_core::i18n::text("status.reflex_next_frame").to_owned();
    }
    match API.get() {
        Some(Err(why)) if wanted != Mode::Off as u8 => larp_core::i18n::format("status.not_there", &[why]),
        _ if wanted != Mode::Off as u8 && !ACTIVE.load(Relaxed) => {
            larp_core::i18n::text("status.reflex_refused").to_owned()
        }
        _ => String::new(),
    }
}

/// Opt-in override (`LARP_REFLEX_WITH_XEFG=1`) to keep raw NVAPI Reflex active
/// alongside Intel XeSS Frame Generation's XeLL pacer.
fn reflex_with_xefg() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("LARP_REFLEX_WITH_XEFG").ok().as_deref().map(str::trim),
            Some("1" | "on" | "ON" | "true" | "TRUE" | "yes" | "YES")
        )
    })
}

/// The mode asked for:
/// - While Intel XeSS FG is active (running its own XeLL pacer on a proxy swap
///   chain), pause raw NVAPI Reflex so the two sleepers do not fight over
///   mismatched DXGI present counts (`LARP_REFLEX_WITH_XEFG=1` overrides).
/// - At least on while Streamline generates frames, which needs Reflex.
fn wanted_now() -> u8 {
    let wanted = WANTED.load(Relaxed);
    if crate::xefg::on() && !reflex_with_xefg() {
        if wanted != Mode::Off as u8 {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::info!(
                    "Reflex: paused while XeSS frame generation uses Intel XeLL (set LARP_REFLEX_WITH_XEFG=1 to force both)"
                );
            }
        }
        return Mode::Off as u8;
    }
    if wanted == Mode::Off as u8 && (crate::slfg::live() || (crate::dlssfg::skodar_asked() && crate::skodar::ready())) && crate::dlssfg::asked_count() != 0 { Mode::On as u8 } else { wanted }
}

fn api() -> Option<&'static Api> {
    if crate::pacing::active() {
        return applied_api();
    }
    let wanted = wanted_now();
    if given_mode() != Some(wanted) {
        give(wanted, 0, false);
    }
    if ACTIVE.load(Relaxed) { API.get()?.as_ref().ok() } else { None }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Applied {
    setting: Setting,
    epoch: u64,
}

impl Applied {
    const fn pack(self) -> u64 {
        self.setting.key() | (self.epoch & EPOCH_MASK) << 40
    }

    const fn unpack(v: u64) -> Self {
        Self {
            setting: Setting { mode: (v & 0xF) as u8, backend: (v >> 4 & 0xF) as u8, interval_us: (v >> 8) as u32 },
            epoch: v >> 40,
        }
    }
}

fn applied() -> Applied {
    Applied::unpack(APPLIED.load(Acquire))
}

fn applied_api() -> Option<&'static Api> {
    if applied().setting.on() { API.get()?.as_ref().ok() } else { None }
}

fn publish_applied(epoch: u64) {
    let accepted = DRIVER.lock().unwrap_or_else(PoisonError::into_inner).accepted;
    let setting = accepted.unwrap_or(Setting { mode: Mode::Off as u8, backend: BACKEND_UNLOADED, interval_us: 0 });
    APPLIED.store(Applied { setting, epoch }.pack(), Release);
}

/// Gives the mode asked for to the driver: one thread at a time.
#[cold]
fn give(mode: u8, interval_us: u32, rebind: bool) -> bool {
    let mut driver = DRIVER.lock().unwrap_or_else(PoisonError::into_inner);
    let api = if mode != Mode::Off as u8 { Some(API.get_or_init(load)) } else { API.get() };
    let want = wanted_setting(mode, interval_us);
    let before = *driver;
    let changed = driver.give(want, rebind, TICKS.load(Relaxed), &mut |s| send_to(api, s));
    publish_driver(&driver, &before, want, api);
    changed
}

fn reset_driver() {
    let mut driver = DRIVER.lock().unwrap_or_else(PoisonError::into_inner);
    let api = API.get();
    let before = *driver;
    driver.reset(TICKS.load(Relaxed), &mut |s| send_to(api, s));
    let want = driver.accepted.unwrap_or(Setting { mode: Mode::Off as u8, backend: BACKEND_UNLOADED, interval_us: 0 });
    publish_driver(&driver, &before, want, api);
    revoke_driver_credit();
    SLEEP_REFUSED.store(false, Relaxed);
    SLEEP_REFUSALS.store(0, Relaxed);
}

#[inline(never)]
pub(crate) fn provider_reset() {
    if crate::pacing::active() {
        RESET.store(true, Relaxed);
        revoke_driver_credit();
    }
}

fn publish_driver(driver: &Driver, before: &Driver, want: Setting, api: Option<&Result<Api, String>>) {
    if driver.held() != before.held() {
        revoke_driver_credit();
    }
    LIMITER_REFUSED.store(driver.limiter_refused, Relaxed);
    ACTIVE.store(driver.active(), Relaxed);
    GIVEN.store(driver.attempted.map_or(NONE, Setting::key), Relaxed);
    if driver.attempted != before.attempted {
        match api {
            Some(Err(why)) if want.on() => tracing::info!("Reflex: not available: {why}"),
            Some(Ok(_)) if driver.refused => tracing::warn!(
                "Reflex: NvAPI_D3D_SetSleepMode refused the low latency mode (status -3: the driver has none)"
            ),
            Some(Ok(_)) if driver.active() => tracing::info!(
                boost = want.mode == Mode::Boost as u8,
                "Reflex: low latency mode on; the update thread sleeps before each game tick for as long as the driver says"
            ),
            Some(Ok(_)) => tracing::info!("Reflex: low latency mode off"),
            _ => {}
        }
    }
    if driver.limiter_refused && !before.limiter_refused {
        tracing::warn!(
            interval_us = want.interval_us,
            "fg_cap: the driver refused the Reflex frame limit; the mode is given without it and the frame clock paces the cap"
        );
    }
    match (before.stuck, driver.stuck) {
        (None, Some(stuck)) => tracing::warn!(
            interval_us = stuck.interval_us,
            backend = backend_name(stuck.backend),
            retries = CLEAR_RETRIES,
            "fg_cap degraded: the driver refused to clear its Reflex frame limit; the Reflex sleep is skipped while it is held, the frame clock paces the cap and the clear is retried"
        ),
        (Some(stuck), None) => tracing::info!(backend = backend_name(stuck.backend), "fg_cap: the Reflex frame limit is cleared"),
        _ => {}
    }
}

fn sleep_mode(on: bool, boost: bool, interval_us: u32) -> SleepMode {
    SleepMode {
        version: version::<SleepMode>(),
        low_latency: u8::from(on),
        boost: u8::from(boost),
        minimum_interval_us: interval_us,
        use_markers: 1,
        use_min_queue_time: 0,
        reserved: [0; 30],
    }
}

const fn streamline_mode(on: bool, boost: bool) -> u32 {
    on as u32 + boost as u32
}

type SetSleepMode = unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32;

fn nvapi_set(set: SetSleepMode, device: usize, s: Setting) -> i32 {
    let mut mode = sleep_mode(s.on(), s.mode == Mode::Boost as u8, s.interval_us);
    // SAFETY: the host device and a structure of the version it names. The
    // mode is the device's: a swap chain made later takes it.
    unsafe { set(device as *mut c_void, &mut mode) }
}

fn send_to(api: Option<&Result<Api, String>>, s: Setting) -> i32 {
    match api {
        Some(Ok(api)) => send(api, s),
        _ => {
            if s.on() {
                -1
            } else {
                0
            }
        }
    }
}

fn send(api: &Api, s: Setting) -> i32 {
    route(s, api.streamline, crate::skodar::reflex_mode, crate::slfg::reflex_set, |s| nvapi_set(api.set_sleep_mode, api.device, s))
}

fn route(
    s: Setting,
    streamline: bool,
    skodar: fn(u32, u32) -> i32,
    sl: fn(u32, u32) -> i32,
    nvapi: impl FnOnce(Setting) -> i32,
) -> i32 {
    let mode = streamline_mode(s.on(), s.mode == Mode::Boost as u8);
    match s.backend {
        BACKEND_SKODAR if streamline => skodar(mode, s.interval_us),
        BACKEND_STREAMLINE if streamline => sl(mode, s.interval_us),
        BACKEND_NVAPI if !streamline => nvapi(s),
        _ if s.on() => -1,
        _ => 0,
    }
}

struct Limiter {
    mode: u8,
    sleeps: bool,
    title_pacer_idle: bool,
    refused: bool,
    api_failed: bool,
    given: Option<u8>,
    active: bool,
}

fn can_limit(l: Limiter) -> bool {
    l.mode != Mode::Off as u8
        && l.sleeps
        && l.title_pacer_idle
        && !l.refused
        && !l.api_failed
        && !(l.given == Some(l.mode) && !l.active)
}

fn reflex_can_limit(mode: u8) -> bool {
    can_limit(Limiter {
        mode,
        sleeps: sleep_enabled() && !SLEEP_REFUSED.load(Relaxed),
        title_pacer_idle: crate::frame::pacing_mode() == crate::frame::PacingMode::Cap,
        refused: LIMITER_REFUSED.load(Relaxed),
        api_failed: matches!(API.get(), Some(Err(_))),
        given: given_mode(),
        active: ACTIVE.load(Relaxed),
    })
}

fn generator_name() -> &'static str {
    if crate::xefg::on() {
        "xefg"
    } else if crate::dlssfg::skodar_asked() {
        "skodar"
    } else if crate::slfg::live() {
        "dlss_sl"
    } else if crate::dlssfg::running().is_some() {
        "other"
    } else {
        "none"
    }
}

fn generated_counts() -> crate::pacing::FgCounts {
    if (crate::dlssfg::skodar_asked() && crate::skodar::ready()) || crate::slfg::live() {
        let fg = crate::pacing::fg();
        let requested = if crate::dlssfg::asked_count() == 0 { 0 } else { fg.requested };
        crate::pacing::FgCounts { requested, ..fg }
    } else {
        let generated = crate::dlssfg::generated_each();
        crate::pacing::FgCounts { requested: generated, accepted: generated, dynamic: false }
    }
}

fn observed(mode: u8) -> crate::pacing::Observed {
    let fg = generated_counts();
    crate::pacing::Observed {
        refresh: crate::pacing::refresh(),
        requested_generated: fg.requested,
        confirmed_generated: fg.accepted,
        vendor_pacer: crate::xefg::on(),
        dynamic_target: fg.dynamic,
        reflex_can_limit: reflex_can_limit(mode),
        title_interval_ns: u64::try_from(crate::frame::title_schedule().as_nanos()).unwrap_or(u64::MAX),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pace {
    sleep: bool,
    clock: Option<Duration>,
    armed: u32,
    slept: u32,
}

fn pace(plan: &crate::pacing::CapPlan, held_us: u32, stuck: bool, sleeps: bool, title: Duration) -> Pace {
    use crate::pacing::Owner;
    let driver_paces = sleeps && !stuck && held_us != 0 && held_us == plan.reflex_interval_us();
    let sleep = sleeps && (held_us == 0 || driver_paces);
    let clock = match (plan.owner, plan.resolved) {
        (Owner::Reflex | Owner::FallbackClock, Ok(r)) if !driver_paces => Some(Duration::from_nanos(r.fallback_ns)),
        _ => None,
    };
    let ns = |d: Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
    let by_driver = if driver_paces { u64::from(held_us) * 1000 } else { 0 };
    let enforced = ns(title).max(clock.map_or(0, ns));
    let armed = crate::pacing::armed_generated(plan, enforced);
    Pace { sleep, clock, armed, slept: crate::pacing::armed_generated(plan, enforced.max(by_driver)) }
}

static DRIVER_SLEEPS: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SleepArm {
    backend: u8,
    limit_us: u32,
    armed: u32,
    slept: u32,
}

static SLEEP_ARM: Mutex<SleepArm> = Mutex::new(SleepArm { backend: BACKEND_UNLOADED, limit_us: 0, armed: 0, slept: 0 });
static SLEEP_LANDED: Mutex<Option<(u8, u32)>> = Mutex::new(None);
static SLEEP_EPOCH: AtomicU64 = AtomicU64::new(0);

fn enforce(plan: &crate::pacing::CapPlan, driver: &Driver) -> Pace {
    let sleeps = sleep_enabled() && !SLEEP_REFUSED.load(Relaxed);
    let p = pace(plan, driver.held_interval_us(), driver.stuck.is_some(), sleeps, crate::frame::title_schedule());
    crate::frame::set_pacing_override(p.clock);
    DRIVER_SLEEPS.store(p.sleep, Relaxed);
    let arm = SleepArm {
        backend: driver.accepted.map_or(BACKEND_UNLOADED, |a| a.backend),
        limit_us: if p.sleep { driver.held_interval_us() } else { 0 },
        armed: p.armed,
        slept: p.slept,
    };
    *SLEEP_ARM.lock().unwrap_or_else(PoisonError::into_inner) = arm;
    let mut proven = SLEEP_LANDED.lock().unwrap_or_else(PoisonError::into_inner);
    if *proven != Some((arm.backend, arm.limit_us)) {
        *proven = None;
    }
    crate::pacing::arm(if proven.is_some() { arm.slept } else { arm.armed });
    p
}

fn revoke_driver_credit() {
    let mut proven = SLEEP_LANDED.lock().unwrap_or_else(PoisonError::into_inner);
    SLEEP_EPOCH.fetch_add(1, AcqRel);
    *proven = None;
    crate::pacing::arm(SLEEP_ARM.lock().unwrap_or_else(PoisonError::into_inner).armed);
}

fn arm_after_sleep(paced: bool, landed: Option<(u8, u64)>) {
    let mut proven = SLEEP_LANDED.lock().unwrap_or_else(PoisonError::into_inner);
    if !paced {
        *proven = None;
        return;
    }
    let arm = *SLEEP_ARM.lock().unwrap_or_else(PoisonError::into_inner);
    let published = applied().setting;
    let focused = !crate::frame::unfocused_throttled();
    *proven = landed
        .filter(|&(_, epoch)| epoch == SLEEP_EPOCH.load(Acquire) && !RESET.load(Relaxed))
        .filter(|&(backend, _)| focused && arm.limit_us != 0 && backend == arm.backend && published.backend == backend && published.interval_us == arm.limit_us)
        .map(|(backend, _)| (backend, arm.limit_us));
    crate::pacing::arm(if proven.is_some() { arm.slept } else { arm.armed });
}

fn floor_took_over() -> bool {
    SLEEP_ARM.lock().unwrap_or_else(PoisonError::into_inner).limit_us != 0 && crate::frame::unfocused_throttled()
}

pub(crate) fn sleep_yields_to_floor() -> bool {
    crate::pacing::active() && floor_took_over()
}

fn names() -> (&'static str, &'static str) {
    (generator_name(), backend_name(backend()))
}

fn paced_tick() -> Option<&'static Api> {
    crate::outputrate::on_tick();
    crate::pacing::transitions::say_queued();
    if RESET.swap(false, Relaxed) {
        reset_driver();
    }
    let request = crate::pacing::request();
    let mode = wanted_now();
    let (mut plan, mut changed) = crate::pacing::refresh_plan(request, observed(mode), names());
    if give(mode, plan.reflex_interval_us(), true) {
        let (again, changed_again) = crate::pacing::refresh_plan(request, observed(mode), names());
        plan = again;
        changed |= changed_again;
        give(mode, plan.reflex_interval_us(), true);
    }
    let driver = *DRIVER.lock().unwrap_or_else(PoisonError::into_inner);
    enforce(&plan, &driver);
    publish_applied(plan.epoch);
    say_mismatch(plan.epoch);
    if changed {
        crate::pacing::say_plan(request, names(), &plan);
    }
    applied_api()
}

fn load() -> Result<Api, String> {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    let host = crate::host::host().ok_or("no host device")?;
    if crate::slfg::reflex_ready() || crate::skodar::reflex_ready() {
        unsafe extern "C" fn unused_mode(_: *mut c_void, _: *mut SleepMode) -> i32 {
            -1
        }
        unsafe extern "C" fn unused_sleep(_: *mut c_void) -> i32 {
            -1
        }
        unsafe extern "C" fn unused_marker(_: *mut c_void, _: *mut Marker) -> i32 {
            -1
        }
        tracing::info!("Reflex: through Streamline (its frame generation needs Streamline's Reflex and PCL markers)");
        return Ok(Api { streamline: true, device: 0, set_sleep_mode: unused_mode, sleep: unused_sleep, marker: unused_marker });
    }
    let name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
    // SAFETY: a terminated name.
    let module = unsafe { LoadLibraryW(name.as_ptr()) };
    if module.is_null() {
        return Err("no nvapi64.dll: the card's driver is not NVIDIA's".into());
    }
    // SAFETY: a loaded module and a terminated name.
    let query = unsafe { GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast()) }
        .ok_or("nvapi64.dll has no nvapi_QueryInterface")?;
    // SAFETY: NVAPI's one export, which takes a function's number and
    // returns the function or null.
    let query: unsafe extern "C" fn(u32) -> *mut c_void = unsafe { std::mem::transmute(query) };
    let find = |id: u32, name: &str| {
        // SAFETY: as above.
        let f = unsafe { query(id) };
        if f.is_null() { Err(format!("NVAPI has no {name}")) } else { Ok(f) }
    };
    // SAFETY: each is NVAPI's function of that number, with its signature
    // from NVAPI's header.
    let (initialize, set_sleep_mode, sleep, marker) = unsafe {
        (
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(find(INITIALIZE, "NvAPI_Initialize")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32>(find(
                SET_SLEEP_MODE,
                "NvAPI_D3D_SetSleepMode",
            )?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> i32>(find(SLEEP, "NvAPI_D3D_Sleep")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32>(find(
                SET_LATENCY_MARKER,
                "NvAPI_D3D_SetLatencyMarker",
            )?),
        )
    };
    // SAFETY: NVAPI's initialisation, which takes nothing.
    let status = unsafe { initialize() };
    if status != 0 {
        return Err(format!("NvAPI_Initialize: status {status}"));
    }
    Ok(Api { streamline: false, device: host.device.as_raw() as usize, set_sleep_mode, sleep, marker })
}

/// The counter the frames' numbers come from (the first is 1).
static LAST: AtomicU64 = AtomicU64::new(0);

fn number() -> u64 {
    LAST.fetch_add(1, Relaxed) + 1
}

/// The frame of the tick being run (only the update thread ticks), and the
/// last one whose heaps flipped.
static TICK: AtomicU64 = AtomicU64::new(0);
static FLIPPED: AtomicU64 = AtomicU64::new(0);

/// The frame the update thread has built and the render thread has not
/// begun, 0 for none.
static BUILT: AtomicU64 = AtomicU64::new(0);

/// A frame's number, and whether a tick gave it.
type Frame = (u64, bool);

/// Frames whose token item the render thread has posted and the submit
/// thread has not run, oldest first, and the frame the submit thread is in.
#[derive(Default)]
struct Submitting {
    posted: VecDeque<Frame>,
    current: Option<Frame>,
}

/// The render thread ends a frame only when the submit thread has made the
/// present before last (one present is in flight), so more posted frames
/// than this are of items that did not come to the origin event.
const POSTED: usize = 4;

fn submitting() -> std::sync::MutexGuard<'static, Submitting> {
    static SUBMITTING: OnceLock<Mutex<Submitting>> = OnceLock::new();
    SUBMITTING.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// Since the last line: sleeps, their microseconds and the longest; presents
/// that carried a tick's number and those that carried their own; built
/// frames the render thread did not begin and posted ones the submit thread
/// did not; calls NVAPI refused.
static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEPT_US: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static OF_A_TICK: AtomicU64 = AtomicU64::new(0);
static OF_THEIR_OWN: AtomicU64 = AtomicU64::new(0);
static NOT_BEGUN: AtomicU64 = AtomicU64::new(0);
static NOT_RUN: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

fn say_mismatch(epoch: u64) {
    static SAID: AtomicBool = AtomicBool::new(false);
    let mismatch = BACKEND_MISMATCH.load(Relaxed);
    if mismatch && !SAID.swap(true, Relaxed) {
        tracing::warn!(
            published = backend_name(applied().setting.backend),
            live = backend_name(backend()),
            epoch,
            "fg_cap degraded: the Reflex provider changed since the driver was given its setting; markers and the sleep wait for the rebind"
        );
    } else if !mismatch {
        SAID.store(false, Relaxed);
    }
}

fn mark(api: &Api, frame: u64, kind: Kind) {
    let Some(backend) = call_backend() else { return };
    if api.streamline {
        let status = if backend == BACKEND_SKODAR {
            crate::skodar::reflex_marker(kind as u32, frame)
        } else {
            crate::slfg::pcl_marker(frame, kind as u32)
        };
        if status != 0 {
            REFUSED.fetch_add(1, Relaxed);
        }
        return;
    }
    let mut marker = Marker { version: version::<Marker>(), frame, kind: kind as u32, reserved0: 0, reserved: [0; 56] };
    // SAFETY: the host device and a structure of the version it names.
    if unsafe { (api.marker)(api.device as *mut c_void, &mut marker) } != 0 {
        REFUSED.fetch_add(1, Relaxed);
    }
}

fn note_sleep(refused: bool) {
    if !crate::pacing::active() {
        return;
    }
    if !refused {
        SLEEP_REFUSALS.store(0, Relaxed);
        return;
    }
    if SLEEP_REFUSALS.fetch_add(1, Relaxed) + 1 == SLEEP_REFUSALS_TO_LATCH && !SLEEP_REFUSED.swap(true, Relaxed) {
        tracing::warn!(
            refusals = SLEEP_REFUSALS_TO_LATCH,
            "fg_cap degraded: the driver refused the Reflex sleep; the frame clock paces the cap"
        );
    }
}

fn parse_sleep_enabled(value: Option<&str>) -> bool {
    !value.is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
}

/// Whether [`tick_begin`] invokes the driver's pre-tick sleep (`LARP_REFLEX_SLEEP`,
/// default `1`). Setting `LARP_REFLEX_SLEEP=0` keeps Reflex initialized and all
/// Streamline PCL frame markers active (required by DLSS Frame Generation) while
/// allowing one queued frame ahead so copy-queue work can overlap with graphics
/// work instead of waiting behind the pre-tick sleep.
fn sleep_enabled() -> bool {
    #[cfg(test)]
    if let Some(on) = testing::SLEEP_ENABLED.get() {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_sleep_enabled(std::env::var("LARP_REFLEX_SLEEP").ok().as_deref());
        if !on {
            tracing::info!(
                "Reflex: pre-tick CPU sleep disabled (LARP_REFLEX_SLEEP=0); Streamline Reflex & PCL markers remain active for frame generation"
            );
        }
        on
    })
}

fn say_unpaced_boot() {
    if crate::pacing::boot_said() || given_mode().is_none() {
        return;
    }
    let request = crate::pacing::request();
    let mode = wanted_now();
    let plan = crate::pacing::plan(request, observed(mode), 0, crate::pacing::CapPolicy::default());
    crate::pacing::say_plan(request, names(), &plan);
}

/// The title's update thread is about to run a game tick: the driver's
/// sleep, then the simulation of a new frame begins.
pub fn tick_begin() {
    let api = if crate::pacing::active() {
        TICKS.fetch_add(1, Relaxed);
        paced_tick()
    } else {
        let api = api();
        say_unpaced_boot();
        api
    };
    begin_tick(api);
}

fn begin_tick(api: Option<&Api>) {
    let Some(api) = api else {
        arm_after_sleep(crate::pacing::active(), None);
        larp_core::phase::tick_begin(0);
        return;
    };
    let frame = number();
    let slept_us = sleep_before_tick(api, frame).inspect(|&us| slept(us)).unwrap_or(0);
    larp_core::phase::tick_begin(slept_us);
    TICK.store(frame, Relaxed);
    mark(api, frame, Kind::SimulationStart);
}

fn sleep_before_tick(api: &Api, frame: u64) -> Option<u64> {
    let paced = crate::pacing::active();
    let sleeps = if paced { DRIVER_SLEEPS.load(Relaxed) && !floor_took_over() } else { sleep_enabled() };
    let Some(backend) = sleeps.then(call_backend).flatten() else {
        arm_after_sleep(paced, None);
        return None;
    };
    let _zone = larp_tracy::zone!("Reflex: the driver's sleep before the game tick");
    let epoch = SLEEP_EPOCH.load(Acquire);
    let before = Instant::now();
    let status = if api.streamline {
        if backend == BACKEND_SKODAR {
            crate::skodar::reflex_sleep(frame)
        } else {
            crate::slfg::reflex_sleep(frame)
        }
    } else {
        // SAFETY: the host device.
        Some(unsafe { (api.sleep)(api.device as *mut c_void) })
    };
    let Some(status) = status else {
        arm_after_sleep(paced, None);
        return None;
    };
    let refused = status != 0;
    if refused {
        REFUSED.fetch_add(1, Relaxed);
    }
    note_sleep(refused);
    arm_after_sleep(paced, (!refused).then_some((backend, epoch)));
    Some(before.elapsed().as_micros() as u64)
}

/// Counts a sleep before a game tick of `us` microseconds, for [`line`].
fn slept(us: u64) {
    SLEEPS.fetch_add(1, Relaxed);
    SLEPT_US.fetch_add(us, Relaxed);
    LONGEST_US.fetch_max(us, Relaxed);
}

/// The game tick [`tick_begin`] opened has returned.
pub fn tick_end() {
    larp_core::phase::tick_end();
    let frame = TICK.swap(0, Relaxed);
    if frame != 0
        && let Some(api) = api()
    {
        mark(api, frame, Kind::SimulationEnd);
    }
}

/// The update thread flips the frame heaps: the tick it is in has a frame
/// for the render thread. Outside a tick (the title's start and end) and at
/// a tick's second flip, nothing.
pub fn frame_built() {
    larp_core::phase::flip();
    let frame = TICK.load(Relaxed);
    if frame != 0 && FLIPPED.swap(frame, Relaxed) != frame && BUILT.swap(frame, Relaxed) != 0 {
        NOT_BEGUN.fetch_add(1, Relaxed);
    }
}

/// The render thread posts a frame's token item, with the token the frame's
/// record has: 0 for a new frame, whose item the submit thread runs as the
/// origin event. A record that has its token is shown again with no origin
/// event; its present takes a number of its own.
pub fn frame_posted(token: u64) {
    larp_core::phase::frame_posted();
    let built = BUILT.swap(0, Relaxed);
    if token != 0 {
        NOT_BEGUN.fetch_add(u64::from(built != 0), Relaxed);
        return;
    }
    if !ACTIVE.load(Relaxed) {
        return;
    }
    let frame = if built != 0 { (built, true) } else { (number(), false) };
    let mut submitting = submitting();
    submitting.posted.push_back(frame);
    while submitting.posted.len() > POSTED {
        submitting.posted.pop_front();
        NOT_RUN.fetch_add(1, Relaxed);
    }
}

/// The title's submit thread begins a frame at the origin event: the oldest
/// posted one, or with none posted one of its own.
pub(crate) fn submit_begin() {
    larp_core::phase::submit_begin();
    let Some(api) = api() else { return };
    let frame = {
        let mut submitting = submitting();
        let frame = submitting.posted.pop_front().unwrap_or_else(|| (number(), false));
        submitting.current = Some(frame);
        frame.0
    };
    mark(api, frame, Kind::SubmitStart);
}

/// The title presents: the frame its submission ends and its present
/// begins with, for [`present_end`]; 0 without the mode.
pub(crate) fn present_begin() -> u64 {
    larp_core::phase::present_begin();
    let Some(api) = api() else { return 0 };
    let (frame, ticked) = submitting().current.take().unwrap_or_else(|| (number(), false));
    if ticked { &OF_A_TICK } else { &OF_THEIR_OWN }.fetch_add(1, Relaxed);
    mark(api, frame, Kind::SubmitEnd);
    mark(api, frame, Kind::PresentStart);
    PRESENTING.store(frame, Relaxed);
    frame
}

/// The number of the frame being presented (0: none, Reflex inactive), for
/// Streamline's tags of it (`crate::slfg`).
static PRESENTING: AtomicU64 = AtomicU64::new(0);

pub(crate) fn presenting() -> u64 {
    if ACTIVE.load(Relaxed) { PRESENTING.load(Relaxed) } else { 0 }
}

/// The present [`present_begin`] opened has been made.
pub(crate) fn present_end(frame: u64) {
    if frame != 0
        && let Some(api) = api()
    {
        mark(api, frame, Kind::PresentEnd);
    }
}

/// The log's lines of what was counted since the last, while the mode is
/// on, right after the frame line (`crate::host`'s meter): the sleeps for a
/// release build too, indented as that line's continuation, where there
/// were any (none with `LARP_REFLEX_SLEEP=0` or without a game tick).
pub(crate) fn line() {
    // Taken while the mode is off too: sleeps from before it went off are
    // not of the time since the last line once it is on again.
    let sleeps = SLEEPS.swap(0, Relaxed);
    let slept = SLEPT_US.swap(0, Relaxed);
    let longest = LONGEST_US.swap(0, Relaxed);
    if !ACTIVE.load(Relaxed) {
        return;
    }
    if sleeps != 0 {
        tracing::info!(
            "  Reflex: {} sleeps before a game tick since the last line, {:.1} ms on average, the longest {:.1} ms",
            sleeps,
            slept as f64 / 1e3 / sleeps as f64,
            longest as f64 / 1e3,
        );
    }
    tracing::debug!(
        "Reflex since the last line: {} sleeps before a game tick, {:.1} ms on average, the longest {:.1} ms; presents with a tick's frame number {} and with one of their own {}; built frames the render thread did not begin {} and posted ones the submit thread did not {}; calls refused {}",
        sleeps,
        slept as f64 / 1e3 / sleeps.max(1) as f64,
        longest as f64 / 1e3,
        OF_A_TICK.swap(0, Relaxed),
        OF_THEIR_OWN.swap(0, Relaxed),
        NOT_BEGUN.swap(0, Relaxed),
        NOT_RUN.swap(0, Relaxed),
        REFUSED.swap(0, Relaxed),
    );
}

/// For tests of [`line`] through the frame meter (`crate::host`'s
/// `meter_tests`, under their lock: the mode and the counts are
/// process-wide).
#[cfg(test)]
pub(crate) mod testing {
    use super::{ACTIVE, LONGEST_US, Relaxed, SLEEPS, SLEPT_US};

    /// The mode on, as if the driver had taken it, until dropped; then off
    /// with no sleeps counted.
    pub(crate) struct On;

    impl On {
        pub(crate) fn new() -> Self {
            ACTIVE.store(true, Relaxed);
            On
        }
    }

    impl Drop for On {
        fn drop(&mut self) {
            ACTIVE.store(false, Relaxed);
            for count in [&SLEEPS, &SLEPT_US, &LONGEST_US] {
                count.store(0, Relaxed);
            }
        }
    }

    /// A sleep before a game tick of `us` microseconds, counted as
    /// `tick_begin` counts the driver's.
    pub(crate) fn slept(us: u64) {
        super::slept(us);
    }

    pub(crate) fn tick(plan: &crate::pacing::CapPlan) {
        super::enforce(plan, &super::Driver::new());
    }

    thread_local! {
        pub(crate) static LIVE_BACKEND: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
        pub(crate) static SLEEP_ENABLED: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pacing::{CapPolicy, CapRequest, Observed, Refresh};

    fn seen(requested_generated: u32) -> Observed {
        Observed {
            refresh: Some(Refresh::hz(240)),
            requested_generated,
            confirmed_generated: requested_generated,
            vendor_pacer: false,
            dynamic_target: false,
            reflex_can_limit: true,
            title_interval_ns: 1_000_000_000 / 1000,
        }
    }

    fn on(backend: u8, interval_us: u32) -> Setting {
        Setting { mode: Mode::On as u8, backend, interval_us }
    }

    struct Script {
        answers: std::collections::VecDeque<i32>,
        sent: Vec<Setting>,
    }

    impl Script {
        fn new(answers: &[i32]) -> Self {
            Self { answers: answers.iter().copied().collect(), sent: Vec::new() }
        }

        fn send(&mut self, s: Setting) -> i32 {
            self.sent.push(s);
            self.answers.pop_front().unwrap_or(0)
        }

        fn take(&mut self) -> Vec<Setting> {
            std::mem::take(&mut self.sent)
        }
    }

    fn give(d: &mut Driver, want: Setting, rebind: bool, tick: u64, script: &mut Script) -> bool {
        d.give(want, rebind, tick, &mut |s| script.send(s))
    }

    #[test]
    fn the_given_setting_keys_mode_backend_and_interval_and_the_snapshot_round_trips() {
        for mode in [Mode::Off, Mode::On, Mode::Boost] {
            let s = Setting { mode: mode as u8, backend: BACKEND_UNLOADED, interval_us: 0 };
            assert_eq!(s.key(), mode as u64);
            assert_eq!(key_mode(Setting { backend: BACKEND_STREAMLINE, interval_us: 17_242, ..s }.key()), mode as u8);
        }
        assert_ne!(Setting { mode: Mode::Boost as u8, backend: BACKEND_SKODAR, interval_us: u32::MAX }.key(), NONE);
        let applied = Applied { setting: on(BACKEND_SKODAR, 8929), epoch: 7 };
        assert_eq!(Applied::unpack(applied.pack()), applied);
        let wrapped = Applied { setting: on(BACKEND_NVAPI, u32::MAX), epoch: EPOCH_MASK + 2 };
        assert_eq!(Applied::unpack(wrapped.pack()), Applied { epoch: 1, ..wrapped });
    }

    #[test]
    fn a_two_to_three_times_shift_with_the_same_mode_gives_the_driver_a_new_interval() {
        let two = crate::pacing::plan(CapRequest::Auto, seen(1), 1, CapPolicy::default());
        let three = crate::pacing::plan(CapRequest::Auto, seen(2), 2, CapPolicy::default());
        assert_eq!((two.effective_m, two.reflex_interval_us()), (2, 8929));
        assert_eq!((three.effective_m, three.reflex_interval_us()), (3, 13514));
        let mut d = Driver::new();
        let mut script = Script::new(&[]);
        assert!(give(&mut d, on(BACKEND_SKODAR, two.reflex_interval_us()), true, 0, &mut script));
        assert!(give(&mut d, on(BACKEND_SKODAR, three.reflex_interval_us()), true, 1, &mut script));
        assert!(!give(&mut d, on(BACKEND_SKODAR, three.reflex_interval_us()), true, 2, &mut script));
        assert_eq!(script.take(), [on(BACKEND_SKODAR, 8929), on(BACKEND_SKODAR, 13514)]);
        assert_eq!((d.held_interval_us(), d.active()), (13514, true));
    }

    #[test]
    fn a_refused_frame_limit_keeps_the_mode_without_it() {
        let mut d = Driver::new();
        let mut script = Script::new(&[-1, 0]);
        assert!(give(&mut d, on(BACKEND_NVAPI, 8929), true, 0, &mut script));
        assert_eq!(script.take(), [on(BACKEND_NVAPI, 8929), on(BACKEND_NVAPI, 0)]);
        assert_eq!((d.accepted, d.limiter_refused, d.refused, d.held_interval_us()), (Some(on(BACKEND_NVAPI, 0)), true, false, 0));
        assert!(d.active());
    }

    #[test]
    fn a_refused_mode_leaves_nothing_accepted_and_is_not_asked_again() {
        let mut d = Driver::new();
        let mut script = Script::new(&[-3, -3]);
        assert!(give(&mut d, on(BACKEND_NVAPI, 8929), true, 0, &mut script));
        assert_eq!((d.accepted, d.refused, d.active()), (None, true, false));
        assert!(!give(&mut d, on(BACKEND_NVAPI, 8929), true, 1, &mut script));
        assert_eq!(script.take().len(), 2);
    }

    #[test]
    fn a_failed_clear_keeps_the_held_interval_and_retries_a_bounded_number_of_times() {
        let mut d = Driver::new();
        let mut script = Script::new(&[0, -1]);
        give(&mut d, on(BACKEND_SKODAR, 8929), true, 0, &mut script);
        assert!(give(&mut d, on(BACKEND_SKODAR, 0), true, 1, &mut script));
        assert_eq!(script.take(), [on(BACKEND_SKODAR, 8929), on(BACKEND_SKODAR, 0)]);
        assert_eq!((d.accepted, d.stuck, d.held_interval_us()), (Some(on(BACKEND_SKODAR, 8929)), Some(on(BACKEND_SKODAR, 8929)), 8929));
        script.answers.extend([-1; 8]);
        for tick in 2..1 + CLEAR_RETRY_TICKS {
            assert!(!give(&mut d, on(BACKEND_SKODAR, 0), true, tick, &mut script));
        }
        assert!(script.take().is_empty());
        let mut tick = 1;
        for _ in 0..CLEAR_RETRIES {
            tick += CLEAR_RETRY_TICKS;
            give(&mut d, on(BACKEND_SKODAR, 0), true, tick, &mut script);
        }
        assert_eq!(script.take(), vec![on(BACKEND_SKODAR, 0); usize::from(CLEAR_RETRIES)]);
        for later in 1..=4 {
            give(&mut d, on(BACKEND_SKODAR, 0), true, tick + later * CLEAR_RETRY_TICKS, &mut script);
        }
        assert!(script.take().is_empty());
        assert_eq!(d.held_interval_us(), 8929);
    }

    #[test]
    fn a_retried_clear_lands_the_mode_asked_for_and_is_not_given_again() {
        let off = Setting { mode: Mode::Off as u8, backend: BACKEND_STREAMLINE, interval_us: 0 };
        let mut d = Driver::new();
        let mut script = Script::new(&[0, -1, 0]);
        give(&mut d, on(BACKEND_STREAMLINE, 8929), true, 0, &mut script);
        give(&mut d, off, true, 1, &mut script);
        assert_eq!((d.active(), d.held_interval_us()), (true, 8929));
        for tick in 2..1 + CLEAR_RETRY_TICKS {
            assert!(!give(&mut d, off, true, tick, &mut script));
        }
        assert!(give(&mut d, off, true, 1 + CLEAR_RETRY_TICKS, &mut script));
        assert!(!give(&mut d, off, true, 2 + CLEAR_RETRY_TICKS, &mut script));
        assert_eq!(script.take(), [on(BACKEND_STREAMLINE, 8929), off, off]);
        assert_eq!((d.accepted, d.stuck, d.held_interval_us(), d.active()), (Some(off), None, 0, false));

        let mut d = Driver::new();
        let mut script = Script::new(&[0, -1, 0]);
        give(&mut d, on(BACKEND_STREAMLINE, 8929), true, 0, &mut script);
        give(&mut d, on(BACKEND_STREAMLINE, 0), true, 1, &mut script);
        assert!(give(&mut d, on(BACKEND_STREAMLINE, 0), true, 1 + CLEAR_RETRY_TICKS, &mut script));
        assert_eq!(script.take(), [on(BACKEND_STREAMLINE, 8929), on(BACKEND_STREAMLINE, 0), on(BACKEND_STREAMLINE, 0)]);
        assert_eq!((d.accepted, d.stuck, d.held_interval_us(), d.active()), (Some(on(BACKEND_STREAMLINE, 0)), None, 0, true));
    }

    #[test]
    fn a_provider_reset_clears_the_limit_and_gives_the_setting_again() {
        let mut d = Driver::new();
        let mut script = Script::new(&[]);
        give(&mut d, on(BACKEND_SKODAR, 8929), true, 0, &mut script);
        d.reset(1, &mut |s| script.send(s));
        assert_eq!((d.attempted, d.held_interval_us()), (None, 0));
        assert!(give(&mut d, on(BACKEND_SKODAR, 8929), true, 2, &mut script));
        assert_eq!(script.take(), [on(BACKEND_SKODAR, 8929), on(BACKEND_SKODAR, 0), on(BACKEND_SKODAR, 8929)]);
    }

    #[test]
    fn a_new_provider_first_clears_the_old_ones_limit_and_keeps_it_held_when_it_cannot() {
        let mut d = Driver::new();
        let mut script = Script::new(&[0, 0, 0]);
        give(&mut d, on(BACKEND_STREAMLINE, 8929), true, 0, &mut script);
        assert!(!give(&mut d, on(BACKEND_SKODAR, 8929), false, 1, &mut script));
        assert_eq!(script.take(), [on(BACKEND_STREAMLINE, 8929)]);
        give(&mut d, on(BACKEND_SKODAR, 8929), true, 2, &mut script);
        assert_eq!(script.take(), [on(BACKEND_STREAMLINE, 0), on(BACKEND_SKODAR, 8929)]);
        assert_eq!((d.accepted, d.stuck), (Some(on(BACKEND_SKODAR, 8929)), None));

        let mut d = Driver::new();
        let mut script = Script::new(&[0, -1, 0]);
        give(&mut d, on(BACKEND_STREAMLINE, 13514), true, 0, &mut script);
        give(&mut d, on(BACKEND_SKODAR, 8929), true, 1, &mut script);
        assert_eq!(script.take(), [on(BACKEND_STREAMLINE, 13514), on(BACKEND_STREAMLINE, 0), on(BACKEND_SKODAR, 0)]);
        assert_eq!((d.accepted, d.stuck, d.held_interval_us()), (Some(on(BACKEND_SKODAR, 0)), Some(on(BACKEND_STREAMLINE, 13514)), 13514));
        for tick in 2..1 + CLEAR_RETRY_TICKS {
            give(&mut d, on(BACKEND_SKODAR, 8929), true, tick, &mut script);
        }
        assert!(script.take().is_empty());
        give(&mut d, on(BACKEND_SKODAR, 8929), true, 1 + CLEAR_RETRY_TICKS, &mut script);
        assert_eq!(script.take(), [on(BACKEND_STREAMLINE, 0), on(BACKEND_SKODAR, 8929)]);
        assert_eq!((d.accepted, d.stuck, d.held_interval_us()), (Some(on(BACKEND_SKODAR, 8929)), None, 8929));
    }

    #[test]
    fn three_refused_sleeps_in_a_row_hand_the_cap_to_the_clock() {
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::force(Some(CapRequest::Auto));
        SLEEP_REFUSED.store(false, Relaxed);
        SLEEP_REFUSALS.store(0, Relaxed);
        note_sleep(true);
        note_sleep(true);
        note_sleep(false);
        note_sleep(true);
        note_sleep(true);
        assert!(!SLEEP_REFUSED.load(Relaxed));
        note_sleep(true);
        assert!(SLEEP_REFUSED.load(Relaxed));
        let sleeps = sleep_enabled() && !SLEEP_REFUSED.load(Relaxed);
        let ok = Limiter { mode: Mode::On as u8, sleeps, title_pacer_idle: true, refused: false, api_failed: false, given: None, active: false };
        assert!(!can_limit(ok));
        SLEEP_REFUSED.store(false, Relaxed);
        SLEEP_REFUSALS.store(0, Relaxed);
        crate::pacing::testing::force(None);
    }

    thread_local! {
        static SL_LIMIT: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
        static SKODAR_LIMIT: std::cell::Cell<Option<(u32, u32)>> = const { std::cell::Cell::new(None) };
        static NV_LIMIT: std::cell::Cell<Option<(u8, u32)>> = const { std::cell::Cell::new(None) };
    }

    unsafe extern "C" fn sl_capture(options: *const crate::slfg::abi::ReflexOptions) -> i32 {
        let options = unsafe { &*options };
        SL_LIMIT.set(Some((options.mode, options.frame_limit_us)));
        0
    }

    unsafe extern "C" fn skodar_capture(options: *const crate::slfg::abi::ReflexOptions) -> i32 {
        let options = unsafe { &*options };
        SKODAR_LIMIT.set(Some((options.mode, options.frame_limit_us)));
        0
    }

    unsafe extern "C" fn nv_capture(_: *mut c_void, mode: *mut SleepMode) -> i32 {
        let mode = unsafe { &*mode };
        NV_LIMIT.set(Some((mode.low_latency, mode.minimum_interval_us)));
        0
    }

    unsafe extern "C" fn no_sleep(_: *mut c_void) -> i32 {
        0
    }

    unsafe extern "C" fn no_marker(_: *mut c_void, _: *mut Marker) -> i32 {
        0
    }

    fn reach(s: Setting, streamline: bool) -> i32 {
        crate::slfg::testing::REFLEX_SET.set(Some(sl_capture));
        crate::skodar::testing::REFLEX_SET.set(Some(skodar_capture));
        send(&Api { streamline, device: 0, set_sleep_mode: nv_capture, sleep: no_sleep, marker: no_marker }, s)
    }

    #[test]
    fn cap_reaches_sleep() {
        let two = crate::pacing::plan(CapRequest::Auto, seen(1), 1, CapPolicy::default());
        let three = crate::pacing::plan(CapRequest::Auto, seen(2), 2, CapPolicy::default());
        assert_eq!((two.owner, two.reflex_interval_us(), three.reflex_interval_us()), (crate::pacing::Owner::Reflex, 8929, 13514));
        let reached = |backend: u8| match backend {
            BACKEND_SKODAR => SKODAR_LIMIT.get(),
            BACKEND_STREAMLINE => SL_LIMIT.get(),
            _ => NV_LIMIT.get().map(|(mode, interval_us)| (u32::from(mode), interval_us)),
        };
        let backends = [BACKEND_SKODAR, BACKEND_STREAMLINE, BACKEND_NVAPI];
        for backend in backends {
            let streamline = backend != BACKEND_NVAPI;
            SKODAR_LIMIT.set(None);
            SL_LIMIT.set(None);
            NV_LIMIT.set(None);
            let mut d = Driver::new();
            let off = Setting { mode: Mode::Off as u8, backend, interval_us: 0 };
            let steps = [(on(backend, two.reflex_interval_us()), (1, 8929)), (on(backend, three.reflex_interval_us()), (1, 13514)), (on(backend, 0), (1, 0)), (off, (0, 0))];
            for (tick, (want, limit)) in (0u64..).zip(steps) {
                d.give(want, true, tick, &mut |s| reach(s, streamline));
                assert_eq!((reached(backend), d.held_interval_us()), (Some(limit), limit.1), "backend {backend} step {tick}");
            }
            let others: Vec<_> = backends.into_iter().filter(|&b| b != backend).map(reached).collect();
            assert_eq!(others, [None, None], "backend {backend}");
        }
        assert_eq!(reach(on(BACKEND_NVAPI, 8929), true), -1);
        assert_eq!(reach(on(BACKEND_SKODAR, 8929), false), -1);
        assert_eq!(reach(on(BACKEND_UNLOADED, 8929), false), -1);
        assert_eq!(reach(Setting { mode: Mode::Off as u8, backend: BACKEND_UNLOADED, interval_us: 0 }, true), 0);

        let _clock = crate::frame::tests::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::frame::tests::calm_schedule();
        let title_ns = u64::try_from(crate::frame::title_schedule().as_nanos()).unwrap_or(u64::MAX);
        let fallback = crate::pacing::plan(
            CapRequest::ShownMilliHz(10_000),
            Observed { reflex_can_limit: false, title_interval_ns: title_ns, ..seen(0) },
            2,
            CapPolicy::default(),
        );
        assert_eq!(fallback.owner, crate::pacing::Owner::FallbackClock);
        let interval = fallback.clock_override().expect("the clock paces the cap");
        let p = pace(&fallback, 0, false, true, crate::frame::title_schedule());
        assert_eq!((p.sleep, p.clock), (true, Some(interval)));
        crate::frame::set_pacing_override(p.clock);
        assert_eq!(crate::frame::clock_interval(), interval.max(crate::frame::title_schedule()));
        assert_eq!(crate::frame::clock_interval(), interval);
        crate::frame::tests::calm_schedule();
    }

    #[test]
    fn the_driver_structures_carry_the_frame_limit() {
        let mode = sleep_mode(true, true, 14_493);
        assert_eq!((mode.low_latency, mode.boost, mode.minimum_interval_us, mode.use_markers), (1, 1, 14_493, 1));
        assert_eq!(sleep_mode(false, false, 0).minimum_interval_us, 0);
        assert_eq!(mode.version, size_of::<SleepMode>() as u32 | 1 << 16);
        assert_eq!([streamline_mode(false, false), streamline_mode(true, false), streamline_mode(true, true)], [0, 1, 2]);
    }

    #[test]
    fn reflex_limits_only_when_on_sleeping_alone_and_accepted() {
        let on = Mode::On as u8;
        let ok = Limiter { mode: on, sleeps: true, title_pacer_idle: true, refused: false, api_failed: false, given: None, active: false };
        assert!(can_limit(Limiter { ..ok }));
        assert!(can_limit(Limiter { given: Some(on), active: true, ..ok }));
        assert!(can_limit(Limiter { given: Some(Mode::Off as u8), ..ok }));
        assert!(!can_limit(Limiter { mode: Mode::Off as u8, ..ok }));
        assert!(!can_limit(Limiter { sleeps: false, ..ok }));
        assert!(!can_limit(Limiter { title_pacer_idle: false, ..ok }));
        assert!(!can_limit(Limiter { refused: true, ..ok }));
        assert!(!can_limit(Limiter { api_failed: true, ..ok }));
        assert!(!can_limit(Limiter { given: Some(on), active: false, ..ok }));
    }

    #[test]
    fn a_refused_three_times_limit_arms_the_upshift_only_at_the_tick_that_lands_the_clock() {
        use crate::pacing::{Owner, gate_upshift};
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _clock = crate::frame::tests::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::reset();
        testing::SLEEP_ENABLED.set(Some(true));
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::frame::tests::calm_schedule();
        crate::frame::apply_startup_fps(Some(1000));
        fresh_sleep_arm();
        let title = Duration::from_millis(1);
        let two = crate::pacing::plan(CapRequest::Auto, seen(1), 1, CapPolicy::default());
        let mut d = Driver::new();
        let mut script = Script::new(&[0, -1, -1]);
        give(&mut d, on(BACKEND_SKODAR, 8929), true, 0, &mut script);
        assert_eq!(enforce(&two, &d), Pace { sleep: true, clock: None, armed: 0, slept: 1 });

        give(&mut d, on(BACKEND_SKODAR, 13514), true, 1, &mut script);
        assert_eq!(script.take(), [on(BACKEND_SKODAR, 8929), on(BACKEND_SKODAR, 13514), on(BACKEND_SKODAR, 0)]);
        assert_eq!((d.held_interval_us(), d.stuck, d.limiter_refused), (8929, Some(on(BACKEND_SKODAR, 8929)), true));
        let presents: Vec<u32> = (0..5).map(|_| gate_upshift(1, 2)).collect();
        assert_eq!(presents, [1; 5]);

        let three = crate::pacing::plan(CapRequest::Auto, Observed { reflex_can_limit: false, ..seen(2) }, 2, CapPolicy::default());
        assert_eq!(three.owner, Owner::FallbackClock);
        let base_three = Duration::from_nanos(three.resolved.unwrap().fallback_ns);
        assert_eq!(enforce(&three, &d), Pace { sleep: false, clock: Some(base_three), armed: 2, slept: 2 });
        assert!(!DRIVER_SLEEPS.load(Relaxed));
        assert_eq!(gate_upshift(1, 2), 2);

        let reflex_three = crate::pacing::plan(CapRequest::Auto, seen(2), 3, CapPolicy::default());
        assert_eq!(pace(&reflex_three, 13514, false, true, title), Pace { sleep: true, clock: None, armed: 0, slept: 2 });
        assert_eq!(pace(&reflex_three, 0, false, true, title), Pace { sleep: true, clock: Some(base_three), armed: 2, slept: 2 });
        assert_eq!(pace(&reflex_three, 13514, false, false, title), Pace { sleep: false, clock: Some(base_three), armed: 2, slept: 2 });
        assert_eq!(pace(&reflex_three, 8929, true, true, title), Pace { sleep: false, clock: Some(base_three), armed: 2, slept: 2 });
        crate::frame::tests::calm_schedule();
        fresh_sleep_arm();
        testing::SLEEP_ENABLED.set(None);
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
    }

    #[test]
    fn focus_loss_hands_the_cap_to_the_title_floor_and_never_sleeps_on_a_stale_driver_limit() {
        use crate::frame::PacingMode;
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _clock = crate::frame::tests::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::reset();
        testing::SLEEP_ENABLED.set(Some(true));
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::frame::tests::calm_schedule();
        fresh_sleep_arm();
        crate::frame::apply_unfocused_fps(Some(20));
        crate::frame::set_window_focused(false);
        let floor = Duration::from_millis(50);
        assert_eq!(crate::frame::title_schedule(), floor);
        let title_ns = u64::try_from(floor.as_nanos()).unwrap();
        let mut driver_sleeps = Vec::new();
        let mut title_waits = Vec::new();
        for mode in [PacingMode::Smooth, PacingMode::Static] {
            crate::frame::set_pacing(mode, None);
            let plan = crate::pacing::plan(
                CapRequest::Auto,
                Observed { title_interval_ns: title_ns, reflex_can_limit: false, ..seen(1) },
                1,
                CapPolicy::default(),
            );
            assert_eq!((plan.owner, plan.reflex_interval_us()), (crate::pacing::Owner::Title, 0));
            assert_eq!(pace(&plan, 0, false, true, Duration::from_millis(1)).armed, 0);
            let mut d = Driver::new();
            let mut script = Script::new(&[0, -1, 0]);
            give(&mut d, on(BACKEND_NVAPI, 8929), true, 0, &mut script);
            give(&mut d, on(BACKEND_NVAPI, plan.reflex_interval_us()), true, 1, &mut script);
            assert_eq!((d.held_interval_us(), d.stuck.is_some()), (8929, true));
            assert_eq!(enforce(&plan, &d), Pace { sleep: false, clock: None, armed: 1, slept: 1 });
            driver_sleeps.push((tick_sleeps(&d), d.held_interval_us()));
            title_waits.push(crate::frame::tests::title_wait());

            give(&mut d, on(BACKEND_NVAPI, 0), true, 1 + CLEAR_RETRY_TICKS, &mut script);
            assert_eq!((d.held_interval_us(), d.stuck), (0, None));
            assert_eq!(enforce(&plan, &d), Pace { sleep: true, clock: None, armed: 1, slept: 1 });
            driver_sleeps.push((tick_sleeps(&d), d.held_interval_us()));
            title_waits.push(crate::frame::tests::title_wait());
        }
        assert_eq!(driver_sleeps, [(false, 8929), (true, 0), (false, 8929), (true, 0)]);
        assert!(!driver_sleeps.iter().any(|&(sleep, held)| sleep && held != 0));
        assert_eq!(title_waits.len(), 4);
        assert!(title_waits.iter().all(|&(wait, unfocused)| unfocused && wait > floor / 2 && wait <= floor), "{title_waits:?}");
        crate::frame::set_pacing(PacingMode::Cap, None);
        crate::frame::tests::calm_schedule();
        fresh_sleep_arm();
        unroute();
        testing::SLEEP_ENABLED.set(None);
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
    }

    thread_local! {
        static SLEEP_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        static MARKS: std::cell::RefCell<Vec<(u64, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    unsafe extern "C" fn counted_sleep(_: *mut c_void) -> i32 {
        SLEEP_CALLS.set(SLEEP_CALLS.get() + 1);
        0
    }

    unsafe extern "C" fn refused_sleep(_: *mut c_void) -> i32 {
        SLEEP_CALLS.set(SLEEP_CALLS.get() + 1);
        -1
    }

    unsafe extern "C" fn counted_marker(_: *mut c_void, marker: *mut Marker) -> i32 {
        let marker = unsafe { &*marker };
        MARKS.with_borrow_mut(|m| m.push((marker.frame, marker.kind)));
        0
    }

    const NVAPI_COUNTED: Api = Api { streamline: false, device: 0, set_sleep_mode: nv_capture, sleep: counted_sleep, marker: counted_marker };
    const NVAPI_REFUSING: Api = Api { sleep: refused_sleep, ..NVAPI_COUNTED };

    fn fresh_sleep_arm() {
        *SLEEP_ARM.lock().unwrap_or_else(PoisonError::into_inner) = SleepArm { backend: BACKEND_UNLOADED, limit_us: 0, armed: 0, slept: 0 };
        *SLEEP_LANDED.lock().unwrap_or_else(PoisonError::into_inner) = None;
        RESET.store(false, Relaxed);
        SLEEP_REFUSED.store(false, Relaxed);
        SLEEP_REFUSALS.store(0, Relaxed);
    }

    fn route_as(published: Setting, live: u8) {
        APPLIED.store(Applied { setting: published, epoch: 1 }.pack(), Release);
        testing::LIVE_BACKEND.set(Some(live));
    }

    fn unroute() {
        APPLIED.store(0, Release);
        testing::LIVE_BACKEND.set(None);
        BACKEND_MISMATCH.store(false, Relaxed);
    }

    fn tick_sleeps(d: &Driver) -> bool {
        route_as(d.accepted.expect("the driver took a setting"), BACKEND_NVAPI);
        let before = SLEEP_CALLS.get();
        sleep_before_tick(&NVAPI_COUNTED, 7);
        SLEEP_CALLS.get() != before
    }

    #[test]
    fn an_accepted_limit_arms_the_upshift_only_after_its_sleep_lands() {
        use crate::pacing::gate_upshift;
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _clock = crate::frame::tests::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::reset();
        fresh_sleep_arm();
        testing::SLEEP_ENABLED.set(Some(true));
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::frame::tests::calm_schedule();
        crate::frame::apply_startup_fps(Some(1000));
        let three = crate::pacing::plan(CapRequest::Auto, seen(2), 1, CapPolicy::default());
        let base_three = Duration::from_nanos(three.resolved.unwrap().fallback_ns);
        let mut d = Driver::new();
        give(&mut d, on(BACKEND_NVAPI, three.reflex_interval_us()), true, 0, &mut Script::new(&[0]));
        assert_eq!((d.held_interval_us(), d.stuck), (13514, None));
        route_as(d.accepted.unwrap(), BACKEND_NVAPI);
        crate::pacing::arm(1);
        SLEEP_CALLS.set(0);
        let mut seen_steps = Vec::new();
        let mut step = |what: &'static str| seen_steps.push((what, gate_upshift(1, 2)));
        assert_eq!(enforce(&three, &d), Pace { sleep: true, clock: None, armed: 0, slept: 2 });
        step("enforced");
        sleep_before_tick(&NVAPI_REFUSING, 21);
        step("refused");
        assert_eq!(enforce(&three, &d).clock, None);
        step("enforced");
        sleep_before_tick(&NVAPI_COUNTED, 22);
        step("landed");
        enforce(&three, &d);
        step("enforced");
        for frame in 23..25 {
            sleep_before_tick(&NVAPI_REFUSING, frame);
            step("refused");
            enforce(&three, &d);
            step("enforced");
        }
        sleep_before_tick(&NVAPI_REFUSING, 25);
        step("refused");
        assert!(SLEEP_REFUSED.load(Relaxed));
        let fallback = enforce(&three, &d);
        step("fallback");
        let calls = SLEEP_CALLS.get();
        crate::frame::tests::calm_schedule();
        fresh_sleep_arm();
        unroute();
        testing::SLEEP_ENABLED.set(None);
        crate::pacing::testing::force(None);
        crate::pacing::testing::drain_records();
        crate::pacing::testing::reset();
        assert_eq!(fallback, Pace { sleep: false, clock: Some(base_three), armed: 2, slept: 2 });
        assert_eq!(
            seen_steps,
            [
                ("enforced", 1),
                ("refused", 1),
                ("enforced", 1),
                ("landed", 2),
                ("enforced", 2),
                ("refused", 1),
                ("enforced", 1),
                ("refused", 1),
                ("enforced", 1),
                ("refused", 1),
                ("fallback", 2),
            ]
        );
        assert_eq!(calls, 5);
    }

    #[test]
    fn focus_lost_after_the_sleep_decision_skips_the_limited_sleep_and_its_arming() {
        use crate::pacing::gate_upshift;
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _clock = crate::frame::tests::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::reset();
        fresh_sleep_arm();
        testing::SLEEP_ENABLED.set(Some(true));
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::frame::tests::calm_schedule();
        crate::frame::apply_startup_fps(Some(1000));
        crate::frame::apply_unfocused_fps(Some(20));
        let floor = Duration::from_millis(50);
        let two = crate::pacing::plan(CapRequest::Auto, seen(1), 1, CapPolicy::default());
        let mut d = Driver::new();
        give(&mut d, on(BACKEND_NVAPI, two.reflex_interval_us()), true, 0, &mut Script::new(&[0]));
        assert_eq!(d.held_interval_us(), 8929);
        let mut ticks = Vec::new();
        let mut title = None;
        for focused_at_sleep in [false, true] {
            crate::frame::set_window_focused(true);
            assert_eq!(enforce(&two, &d), Pace { sleep: true, clock: None, armed: 0, slept: 1 });
            assert!(DRIVER_SLEEPS.load(Relaxed));
            crate::frame::set_window_focused(focused_at_sleep);
            let slept = tick_sleeps(&d);
            ticks.push((slept, gate_upshift(0, 1)));
            if !focused_at_sleep {
                title = Some(crate::frame::tests::title_wait());
            }
        }
        crate::frame::tests::calm_schedule();
        fresh_sleep_arm();
        unroute();
        testing::SLEEP_ENABLED.set(None);
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        assert_eq!(ticks, [(false, 0), (true, 1)]);
        let Some((wait, unfocused)) = title else { panic!("no title wait") };
        assert!(unfocused && wait > floor / 2 && wait <= floor, "{title:?}");
    }

    fn off(backend: u8) -> Setting {
        Setting { mode: Mode::Off as u8, backend, interval_us: 0 }
    }

    fn with_landed_three<T>(body: impl FnOnce(&crate::pacing::CapPlan, &mut Driver) -> T) -> T {
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _clock = crate::frame::tests::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::reset();
        fresh_sleep_arm();
        testing::SLEEP_ENABLED.set(Some(true));
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::frame::tests::calm_schedule();
        crate::frame::apply_startup_fps(Some(1000));
        let three = crate::pacing::plan(CapRequest::Auto, seen(2), 1, CapPolicy::default());
        let mut d = Driver::new();
        give(&mut d, on(BACKEND_NVAPI, three.reflex_interval_us()), true, 0, &mut Script::new(&[0]));
        crate::pacing::arm(1);
        enforce(&three, &d);
        route_as(d.accepted.expect("the driver took the limit"), BACKEND_NVAPI);
        sleep_before_tick(&NVAPI_COUNTED, 30);
        let landed = (d.held(), crate::pacing::gate_upshift(1, 2));
        let out = body(&three, &mut d);
        crate::frame::tests::calm_schedule();
        fresh_sleep_arm();
        unroute();
        testing::SLEEP_ENABLED.set(None);
        crate::pacing::testing::force(None);
        crate::pacing::testing::drain_records();
        crate::pacing::testing::reset();
        assert_eq!(landed, ((BACKEND_NVAPI, 13514), 2));
        out
    }

    fn with_global_driver<T>(driver: Driver, body: impl FnOnce() -> T) -> T {
        let saved = (*DRIVER.lock().unwrap_or_else(PoisonError::into_inner), GIVEN.load(Relaxed), ACTIVE.load(Relaxed), LIMITER_REFUSED.load(Relaxed));
        *DRIVER.lock().unwrap_or_else(PoisonError::into_inner) = driver;
        let out = body();
        *DRIVER.lock().unwrap_or_else(PoisonError::into_inner) = saved.0;
        GIVEN.store(saved.1, Relaxed);
        ACTIVE.store(saved.2, Relaxed);
        LIMITER_REFUSED.store(saved.3, Relaxed);
        out
    }

    #[test]
    fn an_off_tick_between_two_enforces_of_the_same_limit_drops_the_landed_proof() {
        use crate::pacing::gate_upshift;
        let (held, steps) = with_landed_three(|three, d| {
            let mut script = Script::new(&[0, 0]);
            give(d, off(BACKEND_NVAPI), true, 1, &mut script);
            let released = d.held();
            enforce(&crate::pacing::plan(CapRequest::Auto, seen(0), 1, CapPolicy::default()), d);
            give(d, on(BACKEND_NVAPI, three.reflex_interval_us()), true, 2, &mut script);
            route_as(d.accepted.expect("the limit is back"), BACKEND_NVAPI);
            let mut steps = Vec::new();
            enforce(three, d);
            steps.push(("enforced", gate_upshift(1, 2)));
            sleep_before_tick(&NVAPI_REFUSING, 31);
            steps.push(("refused", gate_upshift(1, 2)));
            enforce(three, d);
            steps.push(("enforced", gate_upshift(1, 2)));
            sleep_before_tick(&NVAPI_COUNTED, 32);
            steps.push(("landed", gate_upshift(1, 2)));
            ([released, d.held()], steps)
        });
        assert_eq!(held, [(BACKEND_NVAPI, 0), (BACKEND_NVAPI, 13514)]);
        assert_eq!(steps, [("enforced", 1), ("refused", 1), ("enforced", 1), ("landed", 2)]);
    }

    #[test]
    fn a_tick_without_the_driver_drops_the_landed_proof() {
        let gates = with_landed_three(|three, d| {
            begin_tick(None);
            let skipped = crate::pacing::gate_upshift(1, 2);
            enforce(three, d);
            [skipped, crate::pacing::gate_upshift(1, 2)]
        });
        assert_eq!(gates, [1, 1]);
    }

    #[test]
    fn a_driver_reset_drops_the_landed_proof() {
        let gates = with_landed_three(|three, d| {
            with_global_driver(Driver::new(), || {
                reset_driver();
                let revoked = crate::pacing::gate_upshift(0, 2);
                enforce(three, d);
                [revoked, crate::pacing::gate_upshift(0, 2)]
            })
        });
        assert_eq!(gates, [0, 0]);
    }

    #[test]
    fn a_release_given_between_the_sleep_and_the_next_enforce_drops_the_landed_proof() {
        let (released, gates) = with_landed_three(|three, d| {
            with_global_driver(*d, || {
                super::give(Mode::Off as u8, 0, true);
                let released = DRIVER.lock().unwrap_or_else(PoisonError::into_inner).held();
                let revoked = crate::pacing::gate_upshift(0, 2);
                enforce(three, d);
                (released, [revoked, crate::pacing::gate_upshift(0, 2)])
            })
        });
        assert_eq!((released, gates), ((BACKEND_NVAPI, 0), [0, 0]));
    }

    #[test]
    fn a_provider_reset_request_revokes_the_landed_upshift_until_the_driver_resets() {
        let (requested, gates) = with_landed_three(|_, _| {
            provider_reset();
            let revoked = crate::pacing::gate_upshift(0, 2);
            sleep_before_tick(&NVAPI_COUNTED, 34);
            (RESET.load(Relaxed), [revoked, crate::pacing::gate_upshift(0, 2)])
        });
        assert_eq!((requested, gates), (true, [0, 0]));
    }

    unsafe extern "C" fn resetting_sleep(_: *mut c_void) -> i32 {
        reset_driver();
        0
    }

    unsafe extern "C" fn reset_requesting_sleep(_: *mut c_void) -> i32 {
        provider_reset();
        0
    }

    #[test]
    fn a_reset_while_the_sleep_is_in_flight_leaves_the_upshift_unproven() {
        let sleeps: [unsafe extern "C" fn(*mut c_void) -> i32; 3] = [resetting_sleep, reset_requesting_sleep, counted_sleep];
        let seen = sleeps.map(|sleep| {
            with_landed_three(|three, d| {
                with_global_driver(Driver::new(), || {
                    enforce(three, d);
                    sleep_before_tick(&Api { sleep, ..NVAPI_COUNTED }, 33);
                    (SLEEP_LANDED.lock().unwrap_or_else(PoisonError::into_inner).is_some(), crate::pacing::gate_upshift(0, 2))
                })
            })
        });
        assert_eq!(seen, [(false, 0), (false, 0), (true, 2)]);
    }

    thread_local! {
        static SL_SLEEPS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    unsafe extern "C" fn counted_sl_sleep(_: *const c_void) -> i32 {
        SL_SLEEPS.set(SL_SLEEPS.get() + 1);
        0
    }

    fn focused_token(_: u64) -> Option<*mut c_void> {
        Some(std::ptr::NonNull::dangling().as_ptr())
    }

    fn unfocusing_token(frame: u64) -> Option<*mut c_void> {
        crate::frame::set_window_focused(false);
        focused_token(frame)
    }

    unsafe extern "C" fn unfocusing_sleep(_: *mut c_void) -> i32 {
        crate::frame::set_window_focused(false);
        0
    }

    const STREAMLINE_COUNTED: Api = Api { streamline: true, ..NVAPI_COUNTED };

    fn with_floor_two<T>(backend: u8, body: impl FnOnce(&crate::pacing::CapPlan, &Driver) -> T) -> T {
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let _clock = crate::frame::tests::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::reset();
        fresh_sleep_arm();
        testing::SLEEP_ENABLED.set(Some(true));
        crate::pacing::testing::force(Some(CapRequest::Auto));
        crate::frame::tests::calm_schedule();
        crate::frame::apply_startup_fps(Some(1000));
        crate::frame::apply_unfocused_fps(Some(20));
        let two = crate::pacing::plan(CapRequest::Auto, seen(1), 1, CapPolicy::default());
        let mut d = Driver::new();
        give(&mut d, on(backend, two.reflex_interval_us()), true, 0, &mut Script::new(&[0]));
        route_as(d.accepted.expect("the driver took the limit"), backend);
        let out = body(&two, &d);
        crate::frame::set_window_focused(true);
        crate::frame::tests::calm_schedule();
        fresh_sleep_arm();
        unroute();
        testing::SLEEP_ENABLED.set(None);
        crate::pacing::testing::force(None);
        crate::pacing::testing::drain_records();
        crate::pacing::testing::reset();
        out
    }

    fn hook_streamline_sleep(backend: u8, parts: Option<crate::slfg::testing::SleepParts>) {
        if backend == BACKEND_SKODAR {
            crate::skodar::testing::REFLEX_SLEEP.set(parts);
        } else {
            crate::slfg::testing::REFLEX_SLEEP.set(parts);
        }
    }

    fn sleeps_given_the_token(backend: u8, token: fn(u64) -> Option<*mut c_void>) -> (u32, u32, u32, bool) {
        with_floor_two(backend, |two, d| {
            hook_streamline_sleep(backend, Some((counted_sl_sleep, token)));
            SL_SLEEPS.set(0);
            for frame in 40..43 {
                crate::frame::set_window_focused(true);
                enforce(two, d);
                sleep_before_tick(&STREAMLINE_COUNTED, frame);
            }
            hook_streamline_sleep(backend, None);
            (SL_SLEEPS.get(), crate::pacing::gate_upshift(0, 1), SLEEP_REFUSALS.load(Relaxed), SLEEP_REFUSED.load(Relaxed))
        })
    }

    #[test]
    fn focus_lost_while_the_streamline_token_is_taken_skips_the_sleep_without_a_refusal() {
        let tokens: [fn(u64) -> Option<*mut c_void>; 2] = [unfocusing_token, focused_token];
        let seen = [BACKEND_SKODAR, BACKEND_STREAMLINE].map(|backend| tokens.map(|token| sleeps_given_the_token(backend, token)));
        assert_eq!(seen, [[(0, 0, 0, false), (3, 1, 0, false)]; 2]);
    }

    fn proof_after_a_token_tick(backend: u8, token: fn(u64) -> Option<*mut c_void>) -> (u32, u32) {
        with_floor_two(backend, |two, d| {
            hook_streamline_sleep(backend, Some((counted_sl_sleep, focused_token)));
            crate::frame::set_window_focused(true);
            enforce(two, d);
            sleep_before_tick(&STREAMLINE_COUNTED, 60);
            let landed = crate::pacing::gate_upshift(0, 1);
            hook_streamline_sleep(backend, Some((counted_sl_sleep, token)));
            sleep_before_tick(&STREAMLINE_COUNTED, 61);
            hook_streamline_sleep(backend, None);
            crate::frame::set_window_focused(true);
            enforce(two, d);
            (landed, crate::pacing::gate_upshift(0, 1))
        })
    }

    #[test]
    fn a_sleep_skipped_at_the_token_drops_the_landed_proof() {
        let tokens: [fn(u64) -> Option<*mut c_void>; 2] = [unfocusing_token, focused_token];
        let seen = [BACKEND_SKODAR, BACKEND_STREAMLINE].map(|backend| tokens.map(|token| proof_after_a_token_tick(backend, token)));
        assert_eq!(seen, [[(1, 0), (1, 1)]; 2]);
    }

    #[test]
    fn focus_lost_during_the_sleep_leaves_the_upshift_unproven() {
        let sleeps: [unsafe extern "C" fn(*mut c_void) -> i32; 2] = [unfocusing_sleep, counted_sleep];
        let seen = sleeps.map(|sleep| {
            with_floor_two(BACKEND_NVAPI, |two, d| {
                crate::frame::set_window_focused(true);
                enforce(two, d);
                sleep_before_tick(&Api { sleep, ..NVAPI_COUNTED }, 50);
                (SLEEP_LANDED.lock().unwrap_or_else(PoisonError::into_inner).is_some(), crate::pacing::gate_upshift(0, 1))
            })
        });
        assert_eq!(seen, [(false, 0), (true, 1)]);
    }

    #[test]
    fn the_tick_sleeps_and_marks_only_through_the_published_backend() {
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::reset();
        fresh_sleep_arm();
        crate::pacing::testing::force(Some(CapRequest::Auto));
        let nvapi = on(BACKEND_NVAPI, 8929);
        let mut seen = Vec::new();
        for (published, live, sleeps) in [
            (nvapi, BACKEND_NVAPI, true),
            (nvapi, BACKEND_NVAPI, false),
            (nvapi, BACKEND_UNLOADED, true),
            (nvapi, BACKEND_SKODAR, true),
            (on(BACKEND_UNLOADED, 0), BACKEND_UNLOADED, true),
        ] {
            route_as(published, live);
            DRIVER_SLEEPS.store(sleeps, Relaxed);
            SLEEP_CALLS.set(0);
            MARKS.with_borrow_mut(Vec::clear);
            sleep_before_tick(&NVAPI_COUNTED, 11);
            mark(&NVAPI_COUNTED, 11, Kind::SimulationStart);
            seen.push((SLEEP_CALLS.get(), MARKS.with_borrow(Vec::len), BACKEND_MISMATCH.load(Relaxed)));
        }
        crate::pacing::testing::force(Some(CapRequest::Off));
        route_as(nvapi, BACKEND_NVAPI);
        DRIVER_SLEEPS.store(false, Relaxed);
        let unpaced = [true, false].map(|on| {
            testing::SLEEP_ENABLED.set(Some(on));
            SLEEP_CALLS.set(0);
            sleep_before_tick(&NVAPI_COUNTED, 12);
            SLEEP_CALLS.get()
        });
        testing::SLEEP_ENABLED.set(None);
        unroute();
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        assert_eq!(
            seen,
            [(1, 1, false), (0, 1, false), (0, 0, true), (0, 0, true), (0, 0, true)]
        );
        assert_eq!(unpaced, [1, 0]);
    }

    #[test]
    fn the_boot_line_is_said_once_with_the_cap_off() {
        let _one = crate::pacing::testing::TEST_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        crate::pacing::testing::reset();
        crate::pacing::testing::force(Some(CapRequest::Off));
        let given = GIVEN.swap(NONE, Relaxed);
        say_unpaced_boot();
        let before_given = crate::pacing::boot_said();
        GIVEN.store(on(BACKEND_NVAPI, 0).key(), Relaxed);
        say_unpaced_boot();
        let said = crate::pacing::boot_said();
        GIVEN.store(given, Relaxed);
        crate::pacing::testing::force(None);
        crate::pacing::testing::reset();
        assert_eq!((before_given, said), (false, true));
    }

    #[test]
    fn markers_and_the_sleep_follow_the_published_backend_and_wait_out_a_provider_change() {
        assert_eq!(backend_from(Some(true), true, true, true), BACKEND_SKODAR);
        assert_eq!(backend_from(Some(true), true, false, true), BACKEND_STREAMLINE);
        assert_eq!(backend_from(Some(false), false, false, true), BACKEND_NVAPI);
        assert_eq!(backend_from(Some(false), true, false, true), BACKEND_UNLOADED);
        assert_eq!(backend_from(Some(false), false, true, true), BACKEND_UNLOADED);
        assert_eq!(backend_from(Some(false), true, true, false), BACKEND_NVAPI);
        assert_eq!(backend_from(None, true, true, true), BACKEND_UNLOADED);
        assert_eq!(routed(BACKEND_STREAMLINE, BACKEND_STREAMLINE), Some(BACKEND_STREAMLINE));
        assert_eq!(routed(BACKEND_SKODAR, BACKEND_SKODAR), Some(BACKEND_SKODAR));
        assert_eq!(routed(BACKEND_STREAMLINE, BACKEND_SKODAR), None);
        assert_eq!(routed(BACKEND_NVAPI, BACKEND_UNLOADED), None);
        assert_eq!(routed(BACKEND_UNLOADED, BACKEND_UNLOADED), None);

        let mut d = Driver::new();
        let mut sent = Vec::new();
        for (tick, want) in [(0, on(BACKEND_NVAPI, 8929)), (1, on(BACKEND_UNLOADED, 8929))] {
            d.give(want, true, tick, &mut |s| {
                sent.push(s);
                route(s, false, |_, _| -1, |_, _| -1, |_| 0)
            });
        }
        assert_eq!(sent, [on(BACKEND_NVAPI, 8929), on(BACKEND_NVAPI, 0), on(BACKEND_UNLOADED, 8929), on(BACKEND_UNLOADED, 0)]);
        assert_eq!((d.accepted, d.refused, d.held_interval_us()), (Some(on(BACKEND_NVAPI, 0)), true, 0));
        assert_eq!(routed(d.accepted.unwrap().backend, BACKEND_UNLOADED), None);
    }

    #[test]
    fn reflex_sleep_defaults_on_and_honors_disable_values() {
        assert!(parse_sleep_enabled(None));
        assert!(parse_sleep_enabled(Some("")));
        assert!(parse_sleep_enabled(Some("1")));
        assert!(parse_sleep_enabled(Some("true")));
        assert!(!parse_sleep_enabled(Some("0")));
        assert!(!parse_sleep_enabled(Some("off")));
        assert!(!parse_sleep_enabled(Some("FALSE")));
        assert!(!parse_sleep_enabled(Some(" no ")));
    }
}
