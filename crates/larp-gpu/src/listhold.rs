//! `LARP_REMAKE_QUEUE`, `apps/larp`'s `remake.rs`: a thread that holds draws back has them sent before its next
//! call on a list. Every list entry calls [`held`] first.

thread_local! {
    /// `LARP_REMAKE_QUEUE`: the thread holds draws back that must be sent before its next list call.
    static HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// What sends the held draws (`name`: the list entry that came).
static BREAK: std::sync::OnceLock<fn(&'static str)> = std::sync::OnceLock::new();

/// `LARP_REMAKE_QUEUE`: the thread holds draws back (or no longer does).
pub fn hold(on: bool) {
    HELD.set(on);
}

/// `LARP_REMAKE_QUEUE`: what sends a thread's held draws.
pub fn set_break(f: fn(&'static str)) {
    let _ = BREAK.set(f);
}

/// A list entry `name` was called: draws the thread holds back are sent first.
#[inline(always)]
pub fn held(name: &'static str) {
    if HELD.get() {
        broke(name);
    }
}

#[cold]
#[inline(never)]
fn broke(name: &'static str) {
    HELD.set(false);
    if let Some(f) = BREAK.get() {
        f(name);
    }
}
