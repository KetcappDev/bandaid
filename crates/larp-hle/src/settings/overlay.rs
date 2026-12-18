use larp_game::settings::When;
use larp_ingame_ui::settings::value;
use larp_ingame_ui::{BundleNotice, DisplayInfo, HostError, OverlayHost, SettingId, Settings, ToastKind, When as Takes};

use super::{Opt, Pick, State, extra, menu, state};

enum Link {
    Opt { key: &'static str, picks: &'static [&'static str] },
    Kept { key: &'static str, var: Option<&'static str>, values: &'static [&'static str], takes: Takes },
    Upscaler,
    RayReconstruction,
    MenuStyle,
    Unbacked,
}

const UPSCALERS: [&str; 4] = ["dlss", "fsr", "xess", "off"];
const DLSS: &str = "dlss";
const DLSS_RR: &str = "dlss-rr";
const UPSCALER: &str = "upscaler";

fn link(id: SettingId) -> Link {
    match id {
        SettingId::Upscaler => Link::Upscaler,
        SettingId::RayReconstruction => Link::RayReconstruction,
        SettingId::DlssPreset => Link::Unbacked,
        SettingId::RrMode => Link::Opt {
            key: "rr_mode",
            picks: &["", "native", "quality", "balanced", "performance", "ultra performance"],
        },
        SettingId::UpscaleQuality => {
            Link::Opt { key: "upscaler_mode", picks: &["performance", "balanced", "quality", "native"] }
        }
        SettingId::FrameGen => {
            Link::Opt { key: "frame_generation", picks: &["off", "2x", "3x", "4x", "5x", "6x"] }
        }
        SettingId::StreamlineFg => Link::Kept {
            key: "fg_backend",
            var: Some("LARP_FG_BACKEND"),
            values: &["", "streamline"],
            takes: Takes::Start,
        },
        SettingId::Reflex => Link::Opt { key: "reflex", picks: &["off", "on", "boost"] },
        SettingId::Refresh => Link::Opt { key: "frame_rate", picks: &["unlimited", "30", "60", "120"] },
        SettingId::TextureDetail => {
            Link::Opt { key: "texture_detail", picks: &["full", "1 level down", "2 levels down"] }
        }
        SettingId::MotionBlur => Link::Opt { key: "motion_blur", picks: &["off", "on"] },
        SettingId::HdrPeak => Link::Opt { key: "hdr_peak_nits", picks: &["400", "600", "800", "1000", "1400"] },
        SettingId::Sharpening => Link::Opt {
            key: "upscaler_sharpening",
            picks: &["off", "0.1", "0.2", "0.3", "0.4", "0.5", "0.6", "0.7", "0.8", "0.9", "1"],
        },
        SettingId::RtQuality => {
            Link::Kept { key: "rt_ultra", var: Some("LARP_RT_ULTRA"), values: &["", "crisp", "max", "auto"], takes: Takes::Start }
        }
        SettingId::Hdr => Link::Kept { key: "hdr", var: Some("LARP_HDR"), values: &["", "1"], takes: Takes::Start },
        SettingId::Prompts => Link::Kept {
            key: "prompts",
            var: Some("LARP_PROMPTS"),
            values: &["", "xbox", "playstation", "keys"],
            takes: Takes::Start,
        },
        SettingId::PerfHud => {
            Link::Kept { key: "overlay_hud", var: None, values: &["off", "compact", "expanded"], takes: Takes::Now }
        }
        SettingId::ReduceMotion => {
            Link::Kept { key: "overlay_reduce_motion", var: None, values: &["", "1"], takes: Takes::Now }
        }
        SettingId::BootHint => Link::Kept { key: "overlay_hint", var: None, values: &["0", ""], takes: Takes::Now },
        SettingId::MenuStyle => Link::MenuStyle,
    }
}

fn takes(when: When) -> Takes {
    match when {
        When::Now => Takes::Now,
        When::Reset => Takes::Reset,
        When::Start(_) => Takes::Start,
    }
}

fn opt(s: &State, key: &str) -> Result<usize, HostError> {
    s.opts.iter().position(|o| o.def.key == key).ok_or(HostError::Unavailable)
}

fn pick_of(s: &State, o: usize, text: Option<&str>) -> Result<Pick, HostError> {
    match text {
        None => Ok(None),
        Some(t) => s.opts[o].def.choices.iter().position(|c| c.text == t).map(Some).ok_or(HostError::Unavailable),
    }
}

fn wanted_text(s: &State, o: usize) -> Option<&'static str> {
    let opt = &s.opts[o];
    opt.wanted.map(|i| opt.def.choices[i].text)
}

fn chosen(o: &Opt) -> Option<&str> {
    match &o.env {
        Some((text, number)) => o.def.choices.iter().find(|c| c.value == *number).map_or(Some(text.trim()), |c| Some(c.text)),
        None => o.wanted.map(|i| o.def.choices[i].text),
    }
}

fn effective(o: &Opt) -> Option<&str> {
    chosen(o)
        .or_else(|| o.title.and_then(|v| o.def.choices.iter().find(|c| c.value == v)).map(|c| c.text))
        .or_else(|| o.def.target.layer_default())
}

fn set_pick(s: &mut State, o: usize, text: Option<&str>) -> Result<Takes, HostError> {
    if s.opts[o].env.is_some() {
        return Err(HostError::Rejected);
    }
    let pick = pick_of(s, o, text)?;
    if s.opts[o].wanted == pick {
        return Ok(takes(s.opts[o].when(s.live)));
    }
    Ok(takes(menu::apply_pick(s, o, pick)))
}

fn upscaler_text(s: &State, v: u8) -> Result<&'static str, HostError> {
    let o = opt(s, UPSCALER)?;
    let rr = wanted_text(s, o) == Some(DLSS_RR);
    match UPSCALERS.get(usize::from(v)) {
        Some(&DLSS) if rr => Ok(DLSS_RR),
        Some(t) => Ok(*t),
        None => Err(HostError::Rejected),
    }
}

fn rr_text(s: &State, v: u8) -> Result<Option<&'static str>, HostError> {
    let o = opt(s, UPSCALER)?;
    let now = wanted_text(s, o);
    let dlss = matches!(now, Some(DLSS | DLSS_RR));
    match (v, now) {
        (value::OFF, Some(DLSS_RR)) => Ok(Some(DLSS)),
        (value::OFF, _) => Ok(None),
        (value::ON, None) => Ok(Some(DLSS_RR)),
        (value::ON, _) if dlss => Ok(Some(DLSS_RR)),
        _ => Err(HostError::Rejected),
    }
}

fn apply(s: &mut State, id: SettingId, v: u8) -> Result<Takes, HostError> {
    match link(id) {
        Link::Unbacked => Err(HostError::Unavailable),
        Link::Opt { key, picks } => {
            let o = opt(s, key)?;
            let text = *picks.get(usize::from(v)).ok_or(HostError::Rejected)?;
            set_pick(s, o, Some(text).filter(|t| !t.is_empty()))
        }
        Link::Upscaler => {
            let o = opt(s, UPSCALER)?;
            let text = upscaler_text(s, v)?;
            set_pick(s, o, Some(text))
        }
        Link::RayReconstruction => {
            let o = opt(s, UPSCALER)?;
            match rr_text(s, v)? {
                Some(text) => set_pick(s, o, Some(text)),
                None if s.opts[o].env.is_some() => Err(HostError::Rejected),
                None => Ok(takes(s.opts[o].when(s.live))),
            }
        }
        Link::Kept { var, values, takes, .. } => {
            if var.is_some_and(extra::fixed_by_user) {
                return Err(HostError::Rejected);
            }
            values.get(usize::from(v)).map(|_| takes).ok_or(HostError::Rejected)
        }
        Link::MenuStyle => match v {
            _ if larp_gpu::overlay::ingame::legacy_forced() => Err(HostError::Rejected),
            value::STYLE_QUICK | value::STYLE_CLASSIC => Ok(Takes::Now),
            _ => Err(HostError::Rejected),
        },
    }
}

fn persist(s: &mut State, id: SettingId, v: u8) -> Result<(), HostError> {
    let o = match link(id) {
        Link::Unbacked => return Err(HostError::Unavailable),
        Link::Kept { key, values, .. } => {
            let kept = values.get(usize::from(v)).ok_or(HostError::Rejected)?;
            return menu::write_value(s, key, (!kept.is_empty()).then_some(*kept)).map_err(|_| HostError::Io);
        }
        Link::MenuStyle => {
            return super::write_overlay_style(s, v == value::STYLE_CLASSIC).map_err(|_| HostError::Io);
        }
        Link::Opt { key, .. } => opt(s, key)?,
        Link::Upscaler | Link::RayReconstruction => opt(s, UPSCALER)?,
    };
    menu::persist_pick(s, o).map_err(|_| HostError::Io)
}

fn shown(s: &State, id: SettingId) -> Option<u8> {
    let index = |i: usize| u8::try_from(i).ok();
    match link(id) {
        Link::Unbacked => None,
        Link::Opt { key, picks } => {
            let o = &s.opts[opt(s, key).ok()?];
            let text = effective(o).unwrap_or("");
            let unset = chosen(o).is_none() && o.title.is_none();
            picks
                .iter()
                .position(|p| p.eq_ignore_ascii_case(text))
                .or_else(|| picks.iter().position(|p| p.is_empty()).filter(|_| unset))
                .and_then(index)
        }
        Link::Upscaler => {
            let o = opt(s, UPSCALER).ok()?;
            match wanted_text(s, o).filter(|_| s.opts[o].wanted != s.opts[o].running) {
                Some(pending) => upscaler_row(pending),
                None => upscaler_index(larp_gpu::dlss::effective_upscaler()),
            }
        }
        Link::RayReconstruction => {
            let text = chosen(&s.opts[opt(s, UPSCALER).ok()?]);
            Some(u8::from(text.is_some_and(|t| t.eq_ignore_ascii_case(DLSS_RR))))
        }
        Link::MenuStyle => Some(u8::from(super::overlay_style_classic(s))),
        Link::Kept { key, var, values, .. } => {
            let env = var.filter(|v| extra::fixed_by_user(v)).map(|var| std::env::var(var).ok());
            let kept = kept_text(key, env, menu::value(s, key));
            // Inherit the former F9 counter until the user chooses a HUD mode.
            // An explicit off must survive the next settings snapshot.
            if id == SettingId::PerfHud && kept.is_none() {
                let legacy = std::env::var("LARP_PERF_OVERLAY").ok().or_else(|| menu::value(s, "perf_overlay"));
                return Some(inherited_hud(legacy.as_deref()));
            }
            kept_index(key, values, kept.as_deref().map(str::trim).unwrap_or("")).and_then(index)
        }
    }
}

fn inherited_hud(legacy: Option<&str>) -> u8 {
    use larp_gpu::overlay::perf::Size;
    match legacy.map(Size::from_setting) {
        Some(Size::Off) => value::HUD_OFF,
        None | Some(Size::Small) => value::HUD_COMPACT,
        Some(Size::Medium) => value::HUD_EXPANDED,
    }
}

fn upscaler_index(upscaler: u32) -> Option<u8> {
    use larp_gpu::dlss;
    let text = match upscaler {
        dlss::DLSS | dlss::DLSS_RR => DLSS,
        dlss::FSR => "fsr",
        dlss::XESS => "xess",
        dlss::OWN => "off",
        _ => return None,
    };
    upscaler_row(text)
}

fn upscaler_row(text: &str) -> Option<u8> {
    let text = if text == DLSS_RR { DLSS } else { text };
    UPSCALERS.iter().position(|u| *u == text).and_then(|i| u8::try_from(i).ok())
}

fn kept_text(key: &str, env: Option<Option<String>>, saved: Option<String>) -> Option<String> {
    match env {
        Some(env) => env.map(|v| env_alias(key, v.trim()).to_owned()),
        None => saved,
    }
}

fn env_alias<'a>(key: &str, kept: &'a str) -> &'a str {
    if key == "fg_backend" && kept.eq_ignore_ascii_case("sl") { "streamline" } else { kept }
}

fn fixed(s: &State, id: SettingId) -> bool {
    let by_env = |key: &str| opt(s, key).is_ok_and(|o| s.opts[o].env.is_some());
    match link(id) {
        Link::Unbacked => false,
        Link::Kept { var, .. } => var.is_some_and(extra::fixed_by_user),
        Link::Opt { key, .. } => by_env(key),
        Link::Upscaler | Link::RayReconstruction => by_env(UPSCALER),
        Link::MenuStyle => larp_gpu::overlay::ingame::legacy_forced(),
    }
}

fn hinted(settings: Settings) -> Settings {
    if larp_gpu::overlay::ingame::hint_disabled(std::env::vars()) {
        settings.with(SettingId::BootHint, value::OFF)
    } else {
        settings
    }
}

fn kept_index(key: &str, values: &[&str], kept: &str) -> Option<usize> {
    values.iter().position(|v| v.eq_ignore_ascii_case(kept)).or_else(|| {
        let start = extra::STARTS.iter().find(|st| st.key == key)?;
        let default = start.values.first()?.0;
        if default.eq_ignore_ascii_case(kept) { values.iter().position(|v| v.is_empty()) } else { None }
    })
}

fn boot_from(s: &State) -> Settings {
    SettingId::ALL.into_iter().fold(Settings::defaults(), |settings, id| match shown(s, id) {
        Some(v) => settings.with(id, v),
        None if matches!(link(id), Link::Unbacked) => settings,
        None => settings.with_unknown(id),
    })
}

fn timing(s: &State, id: SettingId) -> Takes {
    match link(id) {
        Link::Unbacked => id.spec().when,
        Link::Kept { takes, .. } => takes,
        Link::MenuStyle => Takes::Now,
        Link::Opt { key, .. } => opt(s, key).map_or(id.spec().when, |o| takes(s.opts[o].when(s.live))),
        Link::Upscaler | Link::RayReconstruction => opt(s, UPSCALER).map_or(id.spec().when, |o| takes(s.opts[o].when(s.live))),
    }
}

/// The overlay's settings as the settings file, the menu's own file and the
/// environment have them; the catalog's defaults before the file is read.
pub fn overlay_boot() -> Settings {
    hinted(state().as_ref().map_or_else(Settings::defaults, boot_from))
}

/// The in-game overlay's view of the layer's settings: changes go through
/// the same paths as the menu and are kept in the same files.
pub struct OverlaySettings;

impl OverlayHost for OverlaySettings {
    fn apply_live_setting(&mut self, id: SettingId, value: u8, _when: Takes) -> Result<Takes, HostError> {
        let mut guard = state();
        let s = guard.as_mut().ok_or(HostError::Unavailable)?;
        let result = apply(s, id, value);
        if let Err(e) = result {
            tracing::warn!(?id, value, ?e, "in-game overlay: setting not applied");
        }
        result
    }

    fn persist_setting(&mut self, id: SettingId, value: u8) -> Result<(), HostError> {
        let mut guard = state();
        let s = guard.as_mut().ok_or(HostError::Unavailable)?;
        let result = persist(s, id, value);
        if let Err(e) = result {
            tracing::warn!(?id, value, ?e, "in-game overlay: setting not saved");
        }
        result
    }

    fn undo_last(&mut self, restored: &[(SettingId, u8)]) {
        println!("settings       overlay: undid {} change(s)", restored.len());
    }

    fn current_display_info(&self) -> DisplayInfo {
        let (width, height) = super::requested_resolution().unwrap_or((1920, 1080));
        let hdr = larp_gpu::hdr::hdr_active();
        let peak_nits = larp_gpu::hdr::display_info().map_or(0, |[_, max, _]| max.clamp(0.0, f32::from(u16::MAX)) as u16);
        DisplayInfo {
            width,
            height,
            refresh_hz: refresh_hz(),
            vrr: larp_gpu::overlay::ingame::variable_refresh(),
            hdr,
            peak_nits,
        }
    }

    fn trigger_toast(&mut self, kind: ToastKind) {
        tracing::debug!(?kind, "in-game overlay: toast");
    }

    fn timing(&self, id: SettingId) -> Takes {
        state().as_ref().map_or(id.spec().when, |s| timing(s, id))
    }

    fn current(&self, id: SettingId) -> Option<u8> {
        state().as_ref().and_then(|s| shown(s, id))
    }

    fn open_full_menu(&mut self) -> bool {
        menu::ask_full()
    }

    fn snapshot(&self) -> Option<Settings> {
        state().as_ref().map(boot_from).map(hinted)
    }

    fn fixed(&self, id: SettingId) -> bool {
        state().as_ref().is_some_and(|s| fixed(s, id))
    }

    fn request_bug_bundle(&mut self) -> Result<(), HostError> {
        if larp_gpu::bug_bundle::request() { Ok(()) } else { Err(HostError::Rejected) }
    }

    fn poll_bundle_toast(&mut self) -> Option<BundleNotice> {
        larp_gpu::bug_bundle::take_notice()
    }
}

fn refresh_hz() -> u16 {
    use windows_sys::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
    let mut mode = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
    let read = unsafe { EnumDisplaySettingsW(std::ptr::null(), ENUM_CURRENT_SETTINGS, &mut mode) };
    if read != 0 && mode.dmDisplayFrequency > 1 { u16::try_from(mode.dmDisplayFrequency).unwrap_or(u16::MAX) } else { 0 }
}

#[cfg(test)]
mod tests;
