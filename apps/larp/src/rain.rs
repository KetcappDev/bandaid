//! Rain that rains: on 1.0.2.1 the rainy weather types point at dry precipitation presets, so
//! rain clouds roll in and nothing falls. From KetcappDev's Larp Universal Rain Fix
//! (github.com/KetcappDev/Larp-Universal-Rain-Fix, MIT), as Forklift runs it.
//!
//! Each weather type (0x38 bytes, the table's pointer at title+0xab45eb8, its count at
//! title+0xab45e80) names its kind at +0x30 (a pointer to the kind's hash) and its
//! precipitation preset at +0x28, whose f32 at +0x18 is how much it rains. The base types 7, 8,
//! 10, 11 and 12 hold their kind's rainy preset; the regional copies (17 on) of rain, heavy rain,
//! shower, drizzle, thunderstorm and tropical storm point at dry ones. This points each dry rainy
//! type at its base type's preset (45 types). The hurricane's regional preset rains already.
//!
//! Thunder and thunder and lightning (8 types) bring the storm's clouds and lightning but no rain:
//! their presets are dry (base type 9, thunder's own, too) and their rain particles, the hash at
//! +0x0C, are the set every dry kind has (0x03ab85b6). A rainy preset alone leaves them dry; with
//! the thunderstorm's preset (base 10) and the thunderstorm's particles (0x753496ae) they rain
//! hard under their own lightning (+0x1C, left alone), as seen in game. Nothing else changes: the
//! season, the day's plan and any weather a script holds stay the game's (and this fork's own
//! weather fix's).
//!
//! The table is filled once the title has loaded its weather, and again by a new session, so a
//! thread looks once a second; a type that already rains is left alone, so it is idempotent.
//! Memory is copied through `ReadProcessMemory`: a pointer not yet set makes a read fail, never
//! fault. `LARP_RAIN_FIX=0` leaves it out.

const TYPES_COUNT: usize = 0xab4_5e80;
const TYPES: usize = 0xab4_5eb8;
const TYPE_SIZE: u64 = 0x38;
const FIRST_REGIONAL: u64 = 17;
/// A type's rain particles (a hash): none, as every dry kind has, and the thunderstorm's.
const NO_PARTICLES: u32 = 0x03ab_85b6;
const STORM_PARTICLES: u32 = 0x7534_96ae;

/// A rainy kind's base type, whose preset rains like it.
fn rainy_base(kind: u32) -> Option<u64> {
    Some(match kind {
        0x54a6_9840 => 8,  // rain
        0x7d71_0bf6 => 10, // heavy rain
        0xe726_79d5 => 12, // shower
        0x995c_7f44 => 7,  // drizzle
        0x7c1c_4a13 => 10, // thunderstorm
        0x6515_d1fa => 11, // tropical storm
        0xb677_829f => 10, // thunder
        0x606d_fa69 => 10, // thunder and lightning
        _ => return None,
    })
}

/// The rain particles a type of `kind` with `now` gets: the thunderstorm's for a thunder kind
/// without any, else none to write.
fn particles(kind: u32, now: u32) -> Option<u32> {
    (matches!(kind, 0xb677_829f | 0x606d_fa69) && now == NO_PARTICLES).then_some(STORM_PARTICLES)
}

fn read<const N: usize>(at: u64) -> Option<[u8; N]> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if at < 0x1_0000 || (at >> 47) != 0 {
        return None;
    }
    let mut buf = [0u8; N];
    let mut done = 0usize;
    // SAFETY: a copy of this process's memory into our buffer; a missing page fails the call.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            at as *const _,
            buf.as_mut_ptr().cast(),
            N,
            &mut done,
        )
    };
    (ok != 0 && done == N).then_some(buf)
}
fn u64_at(at: u64) -> Option<u64> {
    read::<8>(at).map(u64::from_le_bytes)
}
fn u32_at(at: u64) -> Option<u32> {
    read::<4>(at).map(u32::from_le_bytes)
}
fn rain_of(preset: u64) -> f32 {
    read::<4>(preset.wrapping_add(0x18)).map_or(-1.0, f32::from_le_bytes)
}

/// The game's weather types as seen through `kind` and `preset` (each by type index), and the
/// writes that give every dry rainy type its base type's preset: (type index, new preset).
/// `None` when a base type's own preset does not rain (not this build's layout: change nothing).
fn plan(
    n: u64,
    kind: impl Fn(u64) -> Option<u32>,
    preset: impl Fn(u64) -> u64,
    rain: impl Fn(u64) -> f32,
) -> Option<Vec<(u64, u64)>> {
    let mut out = vec![];
    for i in FIRST_REGIONAL..n.min(1024) {
        let Some(base) = kind(i).and_then(rainy_base) else {
            continue;
        };
        if rain(preset(i)) > 0.0 {
            continue;
        }
        let want = preset(base);
        if rain(want) <= 0.0 {
            return None;
        }
        out.push((i, want));
    }
    Some(out)
}

/// One pass over the loaded table: how many types it changed, or `None` (a layout it doesn't know).
fn repair(base: usize) -> Option<usize> {
    let n = u32_at((base + TYPES_COUNT) as u64)? as i32;
    let t = u64_at((base + TYPES) as u64).filter(|t| *t != 0)?;
    if n <= FIRST_REGIONAL as i32 {
        return Some(0);
    }
    let slot = |i: u64| t + i * TYPE_SIZE;
    let writes = plan(
        n as u64,
        |i| u32_at(u64_at(slot(i) + 0x30)?),
        |i| u64_at(slot(i) + 0x28).unwrap_or(0),
        rain_of,
    )?;
    for (i, preset) in &writes {
        let at = slot(*i) + 0x28;
        // SAFETY: an aligned pointer field of a live weather type, read just above; the game reads
        // it whole (one aligned 8-byte store), and the preset it now names is one of its own.
        unsafe { std::ptr::write_volatile(at as *mut u64, *preset) };
    }
    let mut changed = writes.len();
    for i in FIRST_REGIONAL..(n as u64).min(1024) {
        let (Some(kind), Some(now)) = (
            u64_at(slot(i) + 0x30).and_then(u32_at),
            u32_at(slot(i) + 0x0C),
        ) else {
            continue;
        };
        if let Some(want) = particles(kind, now) {
            // SAFETY: an aligned 4-byte hash of a live weather type, read just above.
            unsafe { std::ptr::write_volatile((slot(i) + 0x0C) as *mut u32, want) };
            changed += 1;
        }
    }
    Some(changed)
}

/// Starts the rain fix for the title image at `base` (build 1.0.2.1; the caller has checked).
pub fn install(base: usize) {
    if matches!(
        std::env::var("LARP_RAIN_FIX").as_deref().map(str::trim),
        Ok("0" | "off" | "false")
    ) {
        tracing::info!("rain fix: left out (LARP_RAIN_FIX=0)");
        return;
    }
    let started = std::thread::Builder::new().name("larp-rain-fix".into()).spawn(move || {
        // A half-loaded table looks like another layout for a moment: warn only if it stays so.
        let mut odd = 0;
        loop {
            match repair(base) {
                Some(n) => {
                    odd = 0;
                    if n > 0 {
                        tracing::info!("rain fix: {n} rainy weather types given their rain");
                    }
                }
                None => {
                    odd += 1;
                    if odd == 30 {
                        tracing::warn!("rain fix: a base rainy preset does not rain, not this build's layout; nothing changed");
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    });
    if let Err(e) = started {
        tracing::warn!("rain fix: not started: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dry_rainy_types_take_their_base_preset_and_nothing_else_changes() {
        // Types 0..20: base 8 (rain) rains at preset 800; 17 is a dry regional rain, 18 a dry
        // clear (left alone), 19 a regional rain that already rains (left alone).
        let kind = |i: u64| {
            Some(match i {
                8 | 17 | 19 => 0x54a6_9840,
                18 => 0x36a8_3d84,
                _ => 0,
            })
        };
        let preset = |i: u64| i * 100;
        let rain = |p: u64| match p {
            800 | 1900 => 0.6,
            _ => 0.0,
        };
        assert_eq!(plan(20, kind, preset, rain), Some(vec![(17, 800)]));
        // Once written it rains, so a second pass changes nothing.
        let after = |p: u64| if p == 1700 { 0.6 } else { rain(p) };
        assert_eq!(
            plan(20, kind, |i| if i == 17 { 800 } else { preset(i) }, after),
            Some(vec![])
        );
    }

    #[test]
    fn thunder_rains_like_the_thunderstorm_and_the_hurricane_is_left_alone() {
        assert_eq!(rainy_base(0xb677_829f), Some(10));
        assert_eq!(rainy_base(0x606d_fa69), Some(10));
        assert_eq!(rainy_base(0x320d_0951), None); // hurricane: rains already
        assert_eq!(particles(0xb677_829f, NO_PARTICLES), Some(STORM_PARTICLES));
        assert_eq!(particles(0x606d_fa69, NO_PARTICLES), Some(STORM_PARTICLES));
        // A thunder type with particles of its own (a shower's), and any other kind, keep theirs.
        assert_eq!(particles(0xb677_829f, 0x2f81_3006), None);
        assert_eq!(particles(0x54a6_9840, NO_PARTICLES), None);
    }

    #[test]
    fn a_dry_base_preset_means_another_layout_and_changes_nothing() {
        assert_eq!(
            plan(
                20,
                |i| (i == 17).then_some(0x54a6_9840),
                |i| i * 100,
                |_| 0.0
            ),
            None
        );
    }

    #[test]
    fn unreadable_memory_is_not_a_fault() {
        assert_eq!(read::<8>(0x10), None);
        assert_eq!(repair(0), None);
    }
}
