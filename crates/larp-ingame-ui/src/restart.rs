use crate::settings::{SettingId, Settings};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PendingSet(u32);

impl PendingSet {
    pub fn contains(self, id: SettingId) -> bool {
        self.0 & (1 << id.index()) != 0
    }

    pub fn count(self) -> u32 {
        self.0.count_ones()
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = SettingId> {
        SettingId::ALL
            .into_iter()
            .filter(move |&id| self.contains(id))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RestartTracker {
    applied: Settings,
    later: Option<u64>,
}

impl RestartTracker {
    pub fn new(boot: Settings) -> Self {
        Self {
            applied: boot,
            later: None,
        }
    }

    pub fn applied(&self) -> &Settings {
        &self.applied
    }

    pub fn mark_applied(&mut self, id: SettingId, value: u8) {
        self.applied.set(id, value);
    }

    /// Takes `id` as applied the way `current` holds it, a choice the sheet cannot show included.
    pub fn adopt(&mut self, id: SettingId, current: &Settings) {
        self.applied = match current.known(id) {
            Some(v) => self.applied.with(id, v),
            None => self.applied.with_unknown(id),
        };
    }

    pub fn pending(&self, current: &Settings) -> PendingSet {
        let mut mask = 0u32;
        for id in SettingId::ALL {
            if current.known(id) != self.applied.known(id) {
                mask |= 1 << id.index();
            }
        }
        PendingSet(mask)
    }

    fn signature(pending: PendingSet, current: &Settings) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325u64 ^ pending.0 as u64;
        for id in pending.iter() {
            h = (h ^ ((id.index() as u64) << 8 | current.get(id) as u64))
                .wrapping_mul(0x0100_0000_01b3);
        }
        h
    }

    pub fn later(&mut self, pending: PendingSet, current: &Settings) {
        self.later = Some(Self::signature(pending, current));
    }

    pub fn banner_visible(&self, pending: PendingSet, current: &Settings) -> bool {
        !pending.is_empty() && self.later != Some(Self::signature(pending, current))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::value;

    #[test]
    fn a_change_put_back_to_the_running_value_is_no_longer_pending() {
        let boot = Settings::defaults();
        let r = RestartTracker::new(boot);
        let mut now = boot;
        now.set(SettingId::RtQuality, value::RT_AUTO);
        let p = r.pending(&now);
        assert_eq!(p.count(), 1);
        assert!(p.contains(SettingId::RtQuality));
        now.set(SettingId::RtQuality, boot.get(SettingId::RtQuality));
        assert!(r.pending(&now).is_empty());
    }

    #[test]
    fn confirmed_live_applies_never_ask_for_a_restart() {
        let boot = Settings::defaults();
        let mut r = RestartTracker::new(boot);
        let now = boot
            .with(SettingId::Sharpening, 4)
            .with(SettingId::Upscaler, 2);
        r.mark_applied(SettingId::Sharpening, 4);
        r.mark_applied(SettingId::Upscaler, 2);
        assert!(r.pending(&now).is_empty());
    }

    #[test]
    fn returning_to_the_boot_value_after_a_live_apply_is_pending_when_it_cannot_apply_live() {
        let boot = Settings::defaults().with(SettingId::Sharpening, 1);
        let mut r = RestartTracker::new(boot);
        r.mark_applied(SettingId::Sharpening, 2);
        assert_eq!(r.applied().get(SettingId::Sharpening), 2);
        let back = boot.with(SettingId::Sharpening, 1);
        assert_eq!(r.pending(&back).count(), 1);
        assert!(r.pending(&back).contains(SettingId::Sharpening));
    }

    #[test]
    fn later_is_remembered_per_value_set() {
        let boot = Settings::defaults();
        let mut r = RestartTracker::new(boot);
        let a = boot.with(SettingId::RtQuality, value::RT_AUTO);
        let pa = r.pending(&a);
        assert!(r.banner_visible(pa, &a));
        r.later(pa, &a);
        assert!(!r.banner_visible(pa, &a));
        let b = a.with(SettingId::StreamlineFg, value::ON);
        let pb = r.pending(&b);
        assert_eq!(pb.count(), 2);
        assert!(r.banner_visible(pb, &b));
        let c = boot.with(SettingId::RtQuality, 1);
        assert!(r.banner_visible(r.pending(&c), &c));
    }
}
