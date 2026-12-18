//! `LARP_AUDIO_DEVICE_MS=<ms>` (at most 200; off unless set): a shared-mode
//! WASAPI stream the title asks with a shorter buffer is asked this long, so
//! a frame that runs late leaves more queued sound before the device runs
//! dry (a crackle). Adds up to `(this - title_buffer)` ms of latency when
//! the title keeps its buffer full. Only the `IAudioClient::Initialize` hook is involved.
//!
//! The title reaches WASAPI through the host's COM (`ole32` passes through),
//! so there is no wrapper of ours on its path. A thread of ours creates an
//! audio client once (never started), pins the module holding the class's
//! method table, and points its `Initialize` slot at ours; every client in
//! the process then calls through ours, which forwards to the original with
//! the raised duration (falling back to the title's duration if refused).

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const CLSID_MM_DEVICE_ENUMERATOR: Guid =
    Guid { d1: 0xBCDE_0395, d2: 0xE52F, d3: 0x467C, d4: [0x8E, 0x3D, 0xC4, 0x57, 0x92, 0x91, 0x69, 0x2E] };
const IID_MM_DEVICE_ENUMERATOR: Guid =
    Guid { d1: 0xA956_64D2, d2: 0x9614, d3: 0x4F35, d4: [0xA7, 0x46, 0xDE, 0x8D, 0xB6, 0x36, 0x17, 0xE6] };
const IID_AUDIO_CLIENT: Guid =
    Guid { d1: 0x1CB9_AD4C, d2: 0xDBFA, d3: 0x4C32, d4: [0xB1, 0x78, 0xC2, 0xF5, 0x68, 0xA7, 0x03, 0xB2] };

type Obj = *mut c_void;
type ReleaseFn = unsafe extern "system" fn(Obj) -> u32;
type GetDefaultFn = unsafe extern "system" fn(Obj, u32, u32, *mut Obj) -> i32;
type ActivateFn = unsafe extern "system" fn(Obj, *const Guid, u32, *const c_void, *mut Obj) -> i32;
type InitFn = unsafe extern "system" fn(Obj, u32, u32, i64, i64, *const c_void, *const Guid) -> i32;

// Method table slots (IUnknown 0-2, then the interface's methods in order).
const RELEASE: usize = 2;
const INITIALIZE: usize = 3;

/// Maximum shared-mode WASAPI buffer floor (`LARP_AUDIO_DEVICE_MS`).
const MAX_DEVICE_MS: i64 = 200;
/// 100 ns REFERENCE_TIME units per millisecond.
const HNS_PER_MS: i64 = 10_000;

/// The original `IAudioClient::Initialize`.
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

/// Parses `LARP_AUDIO_DEVICE_MS` into milliseconds in `0..=200` (`0`: off).
/// Accepts numeric values (`40`, `80`, `120`, ...) as well as launcher presets
/// (`default`/`off` => 0, `low` => 40, `medium` => 80, `high` => 120).
fn parse_device_ms(value: Option<&str>) -> i64 {
    let Some(raw) = value.map(str::trim).filter(|s| !s.is_empty()) else {
        return 0;
    };
    if raw.eq_ignore_ascii_case("default") || raw.eq_ignore_ascii_case("off") {
        return 0;
    }
    if raw.eq_ignore_ascii_case("low") {
        return 40;
    }
    if raw.eq_ignore_ascii_case("medium") {
        return 80;
    }
    if raw.eq_ignore_ascii_case("high") {
        return 120;
    }
    raw.parse::<i64>().unwrap_or(0).clamp(0, MAX_DEVICE_MS)
}

/// `LARP_AUDIO_DEVICE_MS`, in 100 ns units (`0`: off).
fn raise_to() -> i64 {
    static AT: OnceLock<i64> = OnceLock::new();
    *AT.get_or_init(|| parse_device_ms(std::env::var("LARP_AUDIO_DEVICE_MS").ok().as_deref()) * HNS_PER_MS)
}

/// The buffer duration to ask: `raise` for a shared-mode stream (`mode == 0`)
/// asked shorter, else the title's own duration.
fn asked(mode: u32, duration: i64, raise: i64) -> i64 {
    if mode == 0 && raise > duration { raise } else { duration }
}

unsafe extern "system" fn h_initialize(
    this: Obj,
    mode: u32,
    flags: u32,
    duration: i64,
    period: i64,
    format: *const c_void,
    session: *const Guid,
) -> i32 {
    // SAFETY: the original method pointer stored with Release before patching the vtable.
    let f = unsafe { std::mem::transmute::<usize, InitFn>(ORIGINAL.load(Ordering::Acquire)) };
    let target = asked(mode, duration, raise_to());
    // SAFETY: the title's arguments, with only the shared-mode buffer duration raised.
    let mut hr = unsafe { f(this, mode, flags, target, period, format, session) };
    let refused = hr < 0 && target != duration;
    if refused {
        // SAFETY: fallback to the exact arguments asked by the title.
        hr = unsafe { f(this, mode, flags, duration, period, format, session) };
    }
    static SAID: AtomicU32 = AtomicU32::new(0);
    if target != duration && SAID.fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::info!(
            hr = format_args!("{hr:#x}"),
            title_ms = duration as f64 / 1e4,
            asked_ms = target as f64 / 1e4,
            refused,
            "audio device (LARP_AUDIO_DEVICE_MS): a shared-mode stream's buffer asked longer than the title asked"
        );
    }
    hr
}

/// Points `table[slot]` at `ours`, keeping the original.
fn patch(table: *mut usize, slot: usize, ours: usize) -> bool {
    use windows_sys::Win32::System::Memory::{PAGE_PROTECTION_FLAGS, PAGE_READWRITE, VirtualProtect};
    // SAFETY: a method table entry of a class in a pinned module; made
    // writable for the single pointer word, then restored.
    unsafe {
        let entry = table.add(slot);
        let mut old: PAGE_PROTECTION_FLAGS = 0;
        if VirtualProtect(entry.cast(), size_of::<usize>(), PAGE_READWRITE, &mut old) == 0 {
            return false;
        }
        ORIGINAL.store(entry.read_volatile(), Ordering::Release);
        entry.write_volatile(ours);
        let mut back: PAGE_PROTECTION_FLAGS = 0;
        VirtualProtect(entry.cast(), size_of::<usize>(), old, &mut back);
    }
    true
}

/// Keeps the module holding `address` loaded for the rest of the run.
fn pin(address: usize) -> bool {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    };
    let mut module = std::ptr::null_mut();
    // SAFETY: an address inside a loaded module.
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            address as *const u16,
            &mut module,
        ) != 0
    }
}

fn ole(name: &[u8]) -> usize {
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
    let dll: Vec<u16> = "ole32.dll".encode_utf16().chain([0]).collect();
    // SAFETY: a system DLL loaded from System32; NUL-terminated names.
    unsafe {
        let module = LoadLibraryExW(dll.as_ptr(), std::ptr::null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() {
            return 0;
        }
        GetProcAddress(module, name.as_ptr()).map_or(0, |f| f as usize)
    }
}

/// With `LARP_AUDIO_DEVICE_MS` set: puts the hook in on a thread of ours
/// (its own COM apartment); once.
pub(super) fn install() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if raise_to() == 0 {
        return;
    }
    ONCE.call_once(|| {
        let spawned = std::thread::Builder::new().name("larp audio device hook".into()).spawn(|| match probe() {
            Ok(()) => tracing::info!(
                ms = raise_to() / HNS_PER_MS,
                "audio device (LARP_AUDIO_DEVICE_MS): shared-mode WASAPI streams asked shorter get this buffer"
            ),
            Err(why) => tracing::warn!("audio device (LARP_AUDIO_DEVICE_MS): not in place: {why}"),
        });
        if let Err(e) = spawned {
            tracing::warn!(%e, "audio device (LARP_AUDIO_DEVICE_MS): not in place: no thread");
        }
    });
}

/// Makes a client of our own to find the class's method table, then hooks it.
fn probe() -> Result<(), String> {
    type CoInit = unsafe extern "system" fn(*const c_void, u32) -> i32;
    type CoCreate = unsafe extern "system" fn(*const Guid, Obj, u32, *const Guid, *mut Obj) -> i32;
    type CoUninit = unsafe extern "system" fn();
    const CLSCTX_ALL: u32 = 0x17;
    let (init, create, uninit) = (ole(b"CoInitializeEx\0"), ole(b"CoCreateInstance\0"), ole(b"CoUninitialize\0"));
    if init == 0 || create == 0 || uninit == 0 {
        return Err("ole32's COM entry points not found".into());
    }
    let method = |obj: Obj, slot: usize| -> usize {
        // SAFETY: a live COM object whose first word is its method table.
        unsafe { *(*(obj as *const *const usize)).add(slot) }
    };
    // SAFETY: the exports have these signatures; every object made here is
    // released before anything is pointed at ours.
    unsafe {
        let init: CoInit = std::mem::transmute(init);
        let create: CoCreate = std::mem::transmute(create);
        let uninit: CoUninit = std::mem::transmute(uninit);
        let com = init(std::ptr::null(), 0);
        let release = |o: Obj| {
            if !o.is_null() {
                std::mem::transmute::<usize, ReleaseFn>(method(o, RELEASE))(o);
            }
        };
        let mut enumerator: Obj = std::ptr::null_mut();
        let mut device: Obj = std::ptr::null_mut();
        let mut client: Obj = std::ptr::null_mut();
        let result = (|| {
            let hr = create(
                &CLSID_MM_DEVICE_ENUMERATOR,
                std::ptr::null_mut(),
                CLSCTX_ALL,
                &IID_MM_DEVICE_ENUMERATOR,
                &mut enumerator,
            );
            if hr < 0 {
                return Err(format!("no device enumerator ({hr:#x})"));
            }
            let hr = std::mem::transmute::<usize, GetDefaultFn>(method(enumerator, 4))(enumerator, 0, 0, &mut device);
            if hr < 0 {
                return Err(format!("no default render device ({hr:#x})"));
            }
            let hr = std::mem::transmute::<usize, ActivateFn>(method(device, 3))(
                device,
                &IID_AUDIO_CLIENT,
                CLSCTX_ALL,
                std::ptr::null(),
                &mut client,
            );
            if hr < 0 {
                return Err(format!("no audio client ({hr:#x})"));
            }
            Ok(*(client as *const *mut usize))
        })();
        release(client);
        release(device);
        release(enumerator);
        if com >= 0 {
            uninit();
        }
        let table = result?;
        if !pin(table as usize) {
            return Err("the module holding the method table could not be pinned".into());
        }
        if !patch(table, INITIALIZE, h_initialize as InitFn as usize) {
            return Err("the method table entry could not be made writable".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ms_parses_numeric_aliases_and_clamps() {
        assert_eq!(parse_device_ms(None), 0);
        assert_eq!(parse_device_ms(Some("")), 0);
        assert_eq!(parse_device_ms(Some("default")), 0);
        assert_eq!(parse_device_ms(Some("OFF")), 0);
        assert_eq!(parse_device_ms(Some("0")), 0);
        assert_eq!(parse_device_ms(Some("-25")), 0);
        assert_eq!(parse_device_ms(Some(" 40 ")), 40);
        assert_eq!(parse_device_ms(Some("80")), 80);
        assert_eq!(parse_device_ms(Some("120")), 120);
        assert_eq!(parse_device_ms(Some("low")), 40);
        assert_eq!(parse_device_ms(Some("medium")), 80);
        assert_eq!(parse_device_ms(Some("HIGH")), 120);
        assert_eq!(parse_device_ms(Some("500")), MAX_DEVICE_MS);
        assert_eq!(parse_device_ms(Some("bogus")), 0);
    }

    #[test]
    fn only_a_shorter_shared_buffer_is_raised() {
        assert_eq!(asked(0, 20 * HNS_PER_MS, 100 * HNS_PER_MS), 100 * HNS_PER_MS);
        assert_eq!(asked(0, 150 * HNS_PER_MS, 100 * HNS_PER_MS), 150 * HNS_PER_MS);
        // Exclusive mode, or the switch off: leave as asked.
        assert_eq!(asked(1, 20 * HNS_PER_MS, 100 * HNS_PER_MS), 20 * HNS_PER_MS);
        assert_eq!(asked(0, 20 * HNS_PER_MS, 0), 20 * HNS_PER_MS);
    }
}
