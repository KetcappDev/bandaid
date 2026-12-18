use crate::bundle::BundleNotice;
use crate::settings::{SettingId, Settings, When};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GamePauseState {
    Playing,
    NativePauseMenu,
    Cutscene,
    Frontend,
    Loading,
}

impl GamePauseState {
    pub fn allows_sheet(self) -> bool {
        self != GamePauseState::Cutscene
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayInfo {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u16,
    pub vrr: bool,
    pub hdr: bool,
    pub peak_nits: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToastKind {
    BootHint,
    AutoFixed,
    Undone,
    ApplyFailed(SettingId),
    SaveFailed(SettingId),
    BundleCapturing,
    Bundle(BundleNotice),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostError {
    Rejected,
    Unavailable,
    Io,
}

pub trait OverlayHost {
    fn apply_live_setting(
        &mut self,
        id: SettingId,
        value: u8,
        when: When,
    ) -> Result<When, HostError>;
    fn persist_setting(&mut self, id: SettingId, value: u8) -> Result<(), HostError>;
    fn undo_last(&mut self, restored: &[(SettingId, u8)]);
    fn current_display_info(&self) -> DisplayInfo;
    fn trigger_toast(&mut self, kind: ToastKind);

    /// When a change to `id` takes effect in this host.
    fn timing(&self, id: SettingId) -> When {
        id.spec().when
    }

    /// The value the host now holds for `id`, read back after a linked setting changed it.
    fn current(&self, _id: SettingId) -> Option<u8> {
        None
    }

    /// Asks the host to open its full settings menu; returns whether it will.
    fn open_full_menu(&mut self) -> bool {
        false
    }

    /// Every value the host now holds, read again each time the sheet opens; `None` keeps the sheet's own.
    fn snapshot(&self) -> Option<Settings> {
        None
    }

    /// Whether `id` is fixed for this run outside the sheet, so the sheet shows it locked.
    fn fixed(&self, _id: SettingId) -> bool {
        false
    }

    /// Asks the host for a bug bundle: the next frame's picture, the logs, settings and save, zipped.
    fn request_bug_bundle(&mut self) -> Result<(), HostError> {
        Err(HostError::Unavailable)
    }

    /// How the bundle last asked for ended, once it has; `None` while it is still being made.
    fn poll_bundle_toast(&mut self) -> Option<BundleNotice> {
        None
    }
}
