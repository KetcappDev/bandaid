//! F5 marks a moment in the log: "I just saw it" (a pedestrian flashing into the T pose for a fraction of a frame).
//! The line carries the frame's number, the time, the last frames' times between presents, and the slow list calls
//! and long frames so far, so marks can be counted per run.
//! Read as F8 and F9 are: while the game's window has the focus, not taken from the title.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

static HELD: AtomicBool = AtomicBool::new(false);
static READ: AtomicU64 = AtomicU64::new(0);
static MARKS: AtomicU32 = AtomicU32::new(0);
/// The last frames' times between presents (µs), newest last.
static RECENT: Mutex<[u32; 16]> = Mutex::new([0; 16]);
static LAST: Mutex<Option<Instant>> = Mutex::new(None);

fn clock_ms() -> u64 {
    static FIRST: OnceLock<Instant> = OnceLock::new();
    FIRST.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1
}

/// At each of the title's frames (`super::sampler::frame`): keeps the frame's time and reads F5 (every 20 ms at most).
pub(super) fn frame() {
    let now = Instant::now();
    if let Ok(mut last) = LAST.lock() {
        if let Some(before) = last.replace(now) {
            let us = (now - before).as_micros().min(u128::from(u32::MAX)) as u32;
            if let Ok(mut r) = RECENT.lock() {
                r.rotate_left(1);
                r[15] = us;
            }
        }
    }
    let ms = clock_ms();
    if ms.saturating_sub(READ.load(Ordering::Relaxed)) < 20 {
        return;
    }
    READ.store(ms, Ordering::Relaxed);
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    let mut pid = 0u32;
    // SAFETY: plain queries of the foreground window and the key's state.
    let ours = unsafe {
        let window = GetForegroundWindow();
        !window.is_invalid() && GetWindowThreadProcessId(window, Some(&mut pid)) != 0 && pid == std::process::id()
    };
    // SAFETY: as above. VK_F5 = 0x74.
    let held = ours && unsafe { GetAsyncKeyState(0x74) } as u16 & 0x8000 != 0;
    if HELD.swap(held, Ordering::Relaxed) == held || !held {
        return;
    }
    let n = MARKS.fetch_add(1, Ordering::Relaxed) + 1;
    let recent: Vec<String> =
        RECENT.lock().map(|r| r.iter().map(|&us| format!("{:.0}", f64::from(us) / 1000.0)).collect()).unwrap_or_default();
    tracing::warn!(
        mark = n,
        frame = crate::frame::current(),
        last_16_frames_ms = recent.join(" "),
        slow_list_calls_so_far = crate::list::SLOW_NOTES[0].load(Ordering::Relaxed),
        "user mark (F5): the user saw it just now"
    );
}
