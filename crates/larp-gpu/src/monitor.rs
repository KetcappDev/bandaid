//! The monitor the game is shown on (`LARP_MONITOR`, the launcher's
//! *Monitor*): Windows' device name of a display (`\\.\DISPLAY2`), or its
//! number in Windows' order (1, 2, ...); unset or `primary`: the primary
//! monitor. The window opens in its middle (borderless then covers it), and
//! the frame cap's `auto` takes its refresh.

use std::sync::OnceLock;

use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW};
use windows::core::BOOL;

/// A monitor: its device name and its area on the desktop.
#[derive(Clone, Debug)]
pub(crate) struct Monitor {
    pub(crate) device: String,
    pub(crate) area: RECT,
    pub(crate) primary: bool,
}

/// Every monitor, in Windows' order.
fn all() -> Vec<Monitor> {
    unsafe extern "system" fn each(monitor: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
        // SAFETY: `list` is the Vec passed below, alive for the call.
        let list = unsafe { &mut *(list.0 as *mut Vec<Monitor>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        // SAFETY: a structure of the size it names.
        if unsafe { GetMonitorInfoW(monitor, std::ptr::from_mut(&mut info).cast::<MONITORINFO>()) }.as_bool() {
            let len = info.szDevice.iter().position(|&c| c == 0).unwrap_or(info.szDevice.len());
            list.push(Monitor {
                device: String::from_utf16_lossy(&info.szDevice[..len]),
                area: info.monitorInfo.rcMonitor,
                primary: info.monitorInfo.dwFlags & 1 != 0,
            });
        }
        BOOL(1)
    }
    let mut list: Vec<Monitor> = Vec::new();
    // SAFETY: the callback writes only into `list`, which outlives the call.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(std::ptr::from_mut(&mut list) as isize));
    }
    list
}

/// The monitor asked for ([`LARP_MONITOR`]); `None`: the primary one (or
/// one asked for that is not there, said once).
pub(crate) fn chosen() -> Option<&'static Monitor> {
    static CHOSEN: OnceLock<Option<Monitor>> = OnceLock::new();
    CHOSEN
        .get_or_init(|| {
            let asked = std::env::var("LARP_MONITOR").unwrap_or_default();
            let asked = asked.trim();
            if asked.is_empty() || asked.eq_ignore_ascii_case("primary") {
                return None;
            }
            let monitors = all();
            let found = match asked.parse::<usize>() {
                Ok(n) if n >= 1 => monitors.get(n - 1).cloned(),
                _ => monitors.iter().find(|m| m.device.eq_ignore_ascii_case(asked)).cloned(),
            };
            match &found {
                Some(m) => tracing::info!(
                    asked,
                    device = %m.device,
                    area = format_args!("{}x{} at {},{}", m.area.right - m.area.left, m.area.bottom - m.area.top, m.area.left, m.area.top),
                    primary = m.primary,
                    "monitor: the game is shown on this one (LARP_MONITOR)"
                ),
                None => tracing::warn!(
                    asked,
                    there = ?monitors.iter().map(|m| m.device.as_str()).collect::<Vec<_>>(),
                    "monitor: no such monitor (LARP_MONITOR); the primary one is used"
                ),
            }
            found
        })
        .as_ref()
}

/// The GDI device of the monitor the game shows on (`\\.\DISPLAY1`): the one asked for, else the primary.
pub(crate) fn device_for_hdr() -> String {
    if let Some(m) = chosen() {
        return m.device.clone();
    }
    all().into_iter().find(|m| m.primary).map(|m| m.device).unwrap_or_default()
}
