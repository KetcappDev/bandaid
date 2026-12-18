use std::path::{Path, PathBuf};

use larp_game::settings::SETTINGS;
use larp_ingame_ui::settings::value;
use larp_ingame_ui::{HostError, SettingId, When as Takes};

use super::super::{Opt, State, file, menu, overlay_style_classic, saved_classic};
use super::{apply, boot_from, fixed, kept_text, persist, upscaler_index};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("larp-overlay-host-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn fresh(path: PathBuf) -> State {
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let file = file::File::parse(&text);
    let opts = SETTINGS
        .iter()
        .map(|def| {
            let wanted = file
                .entries()
                .find(|e| e.key == def.key)
                .and_then(|e| def.choices.iter().position(|c| c.text == e.value));
            Opt { def, wanted, running: wanted, queued: None, title: None, env: None }
        })
        .collect();
    State { path, file, opts, menu: menu::Menu::default(), manager: None, live: true, applied: false }
}

fn change(s: &mut State, id: SettingId, v: u8) -> Result<Takes, HostError> {
    let takes = apply(s, id, v)?;
    persist(s, id, v)?;
    Ok(takes)
}

fn kept(path: &Path, name: &str) -> String {
    std::fs::read_to_string(path.with_file_name(name)).unwrap_or_default()
}

fn wanted(s: &State, key: &str) -> Option<&'static str> {
    let o = s.opts.iter().find(|o| o.def.key == key).expect("option");
    o.wanted.map(|i| o.def.choices[i].text)
}

#[test]
fn a_change_is_applied_kept_in_the_files_and_read_back_at_the_next_start() {
    let path = scratch("round-trip").join("settings.ini");
    let mut s = fresh(path.clone());
    assert_eq!(change(&mut s, SettingId::Refresh, value::FPS_60), Ok(Takes::Now));
    assert_eq!(wanted(&s, "frame_rate"), Some("60"));
    let frame_rate = s.opts.iter().find(|o| o.def.key == "frame_rate").expect("frame_rate");
    assert!(frame_rate.queued.is_some(), "a live block option waits for the manager's update");
    assert_eq!(change(&mut s, SettingId::Hdr, value::ON), Ok(Takes::Start));
    assert_eq!(change(&mut s, SettingId::RtQuality, 1), Ok(Takes::Start));
    assert_eq!(change(&mut s, SettingId::BootHint, value::OFF), Ok(Takes::Now));
    assert_eq!(change(&mut s, SettingId::PerfHud, value::HUD_EXPANDED), Ok(Takes::Now));

    let ini = kept(&path, "settings.ini");
    assert!(ini.lines().any(|l| l.trim() == "frame_rate = 60"), "{ini}");
    let menu_file = kept(&path, "menu_style.ini");
    for line in ["hdr = 1", "rt_ultra = crisp", "overlay_hint = 0", "overlay_hud = expanded"] {
        assert!(menu_file.lines().any(|l| l.trim() == line), "{line} missing from {menu_file}");
    }

    let next = boot_from(&fresh(path));
    assert_eq!(next.get(SettingId::Refresh), value::FPS_60);
    assert_eq!(next.get(SettingId::Hdr), value::ON);
    assert_eq!(next.get(SettingId::RtQuality), 1);
    assert_eq!(next.get(SettingId::BootHint), value::OFF);
    assert_eq!(next.get(SettingId::PerfHud), value::HUD_EXPANDED);
    change(&mut s, SettingId::PerfHud, value::HUD_OFF).unwrap();
    assert!(kept(&s.path, "menu_style.ini").contains("overlay_hud = off"));
    assert_eq!(boot_from(&fresh(s.path.clone())).known(SettingId::PerfHud), Some(value::HUD_OFF));
}

#[test]
fn going_back_to_a_default_takes_the_key_out_of_the_menu_file() {
    let path = scratch("default").join("settings.ini");
    let mut s = fresh(path.clone());
    change(&mut s, SettingId::Hdr, value::ON).expect("hdr on");
    change(&mut s, SettingId::Hdr, value::OFF).expect("hdr off");
    assert!(!kept(&path, "menu_style.ini").contains("hdr"), "{}", kept(&path, "menu_style.ini"));
    assert_eq!(boot_from(&fresh(path)).get(SettingId::Hdr), value::OFF);
}

#[test]
fn ray_reconstruction_rides_on_dlss_and_is_refused_without_it() {
    let path = scratch("rr").join("settings.ini");
    let mut s = fresh(path.clone());
    change(&mut s, SettingId::Upscaler, 0).expect("dlss");
    change(&mut s, SettingId::RayReconstruction, value::ON).expect("rr on");
    assert_eq!(wanted(&s, "upscaler"), Some("dlss-rr"));
    change(&mut s, SettingId::Upscaler, 0).expect("dlss again keeps rr");
    assert_eq!(wanted(&s, "upscaler"), Some("dlss-rr"));
    let shown = boot_from(&fresh(path.clone()));
    assert_eq!(shown.get(SettingId::RayReconstruction), value::ON);

    change(&mut s, SettingId::Upscaler, 1).expect("fsr");
    assert_eq!(wanted(&s, "upscaler"), Some("fsr"));
    assert_eq!(apply(&mut s, SettingId::RayReconstruction, value::ON), Err(HostError::Rejected));
    assert_eq!(wanted(&s, "upscaler"), Some("fsr"), "a refused change leaves the option as it was");
    let shown = boot_from(&fresh(path));
    assert_eq!(shown.get(SettingId::RayReconstruction), value::OFF);
}

#[test]
fn an_option_the_environment_fixes_is_refused_and_left_alone() {
    let path = scratch("env").join("settings.ini");
    let mut s = fresh(path.clone());
    let o = s.opts.iter().position(|o| o.def.key == "frame_rate").expect("frame_rate");
    s.opts[o].env = Some(("120".to_owned(), 120.0));
    assert_eq!(apply(&mut s, SettingId::Refresh, 1), Err(HostError::Rejected));
    assert_eq!(s.opts[o].wanted, None);
    assert!(!path.exists(), "nothing is written for a refused change");
    assert_eq!(boot_from(&s).get(SettingId::Refresh), value::FPS_120, "the overlay shows what the environment set");
}

#[test]
fn an_unbacked_or_out_of_range_value_is_refused_and_a_failed_write_is_reported() {
    let path = scratch("errors").join("settings.ini");
    let mut s = fresh(path);
    assert_eq!(apply(&mut s, SettingId::DlssPreset, 0), Err(HostError::Unavailable));
    assert_eq!(apply(&mut s, SettingId::FrameGen, 9), Err(HostError::Rejected));
    assert_eq!(apply(&mut s, SettingId::Hdr, 7), Err(HostError::Rejected));

    let mut lost = fresh(scratch("errors-lost").join("gone").join("settings.ini"));
    assert_eq!(apply(&mut lost, SettingId::Refresh, 1), Ok(Takes::Now));
    assert_eq!(persist(&mut lost, SettingId::Refresh, 1), Err(HostError::Io));
    assert_eq!(persist(&mut lost, SettingId::Hdr, value::ON), Err(HostError::Io));
}


#[test]
fn the_streamline_row_keeps_fg_backend_and_leaves_the_frame_generator_alone() {
    let path = scratch("streamline").join("settings.ini");
    let mut s = fresh(path.clone());
    assert_eq!(change(&mut s, SettingId::StreamlineFg, value::ON), Ok(Takes::Start));
    assert!(kept(&path, "menu_style.ini").lines().any(|l| l.trim() == "fg_backend = streamline"));
    assert_eq!(wanted(&s, "frame_generator"), None, "the frame generator is never written");
    assert_eq!(boot_from(&fresh(path.clone())).known(SettingId::StreamlineFg), Some(value::ON));

    assert_eq!(change(&mut s, SettingId::StreamlineFg, value::OFF), Ok(Takes::Start));
    assert!(!kept(&path, "menu_style.ini").contains("fg_backend"));
    assert_eq!(wanted(&s, "frame_generator"), None);
    assert_eq!(boot_from(&fresh(path.clone())).known(SettingId::StreamlineFg), Some(value::OFF));

    menu::write_value(&mut s, "fg_backend", Some("ngx")).expect("ngx");
    assert_eq!(
        boot_from(&fresh(path)).known(SettingId::StreamlineFg),
        Some(value::OFF),
        "the start option's own default reads as off"
    );
}

#[test]
fn values_the_sheet_cannot_show_stay_custom_and_layer_defaults_show_at_boot() {
    let path = scratch("boot").join("settings.ini");
    std::fs::write(&path, "frame_rate = 40\nupscaler_mode = ultra performance\n").expect("settings.ini");
    let boot = boot_from(&fresh(path));
    assert_eq!(boot.known(SettingId::Refresh), None, "40 FPS has no row and is kept as is");
    assert_eq!(boot.known(SettingId::UpscaleQuality), None, "ultra performance has no row and is kept as is");
    assert_eq!(boot.label(SettingId::Refresh), larp_ingame_ui::settings::CUSTOM);

    let empty = boot_from(&fresh(scratch("boot-empty").join("settings.ini")));
    assert_eq!(empty.known(SettingId::FrameGen), Some(0), "frame generation starts off");
    assert_eq!(empty.known(SettingId::UpscaleQuality), Some(0), "the upscaler starts at performance");
    assert_eq!(empty.known(SettingId::RayReconstruction), Some(value::OFF));
}

#[test]
fn unset_hud_starts_compact_unless_a_counter_size_was_selected() {
    use super::inherited_hud;
    assert_eq!(inherited_hud(None), value::HUD_COMPACT);
    for (s, mode) in [("0", value::HUD_OFF), ("off", value::HUD_OFF), ("mini", value::HUD_COMPACT), ("1", value::HUD_EXPANDED)] {
        assert_eq!(inherited_hud(Some(s)), mode);
    }
}

#[test]
fn the_menu_style_is_kept_in_settings_ini_and_read_back_both_ways() {
    let path = scratch("style").join("settings.ini");
    let mut s = fresh(path.clone());
    assert!(!overlay_style_classic(&s), "quick is the default");
    assert_eq!(boot_from(&s).known(SettingId::MenuStyle), Some(value::STYLE_QUICK));

    assert_eq!(change(&mut s, SettingId::MenuStyle, value::STYLE_CLASSIC), Ok(Takes::Now));
    assert!(kept(&path, "settings.ini").lines().any(|l| l.trim() == "overlay_style = classic"));
    assert!(larp_gpu::overlay::ingame::classic(), "F10 goes to the full menu at once");
    let next = fresh(path.clone());
    assert!(overlay_style_classic(&next));
    assert_eq!(boot_from(&next).known(SettingId::MenuStyle), Some(value::STYLE_CLASSIC));

    assert_eq!(change(&mut s, SettingId::MenuStyle, value::STYLE_QUICK), Ok(Takes::Now));
    let ini = kept(&path, "settings.ini");
    assert!(ini.lines().any(|l| l.trim() == "overlay_style = quick"), "{ini}");
    assert!(!ini.contains("classic"), "{ini}");
    assert!(!larp_gpu::overlay::ingame::classic());
    assert!(!overlay_style_classic(&fresh(path)));
    assert_eq!(apply(&mut s, SettingId::MenuStyle, 2), Err(HostError::Rejected));

    for style in ["classic", "new"] {
        let mut full = fresh(s.path.clone());
        menu::set_value(&mut full, "style", Some(style));
        change(&mut full, SettingId::MenuStyle, value::STYLE_CLASSIC).unwrap();
        full.menu.open = true;
        menu::step(&mut full, menu::CONFIRM, true, &[]);
        assert!(full.menu.open_quick, "{style} must request an immediate handoff");
        assert!(!overlay_style_classic(&full));
        full.menu.open_quick = false;
        menu::step(&mut full, menu::RESET, true, &[]);
        assert!(!full.menu.open_quick, "reset must leave the full menu open");
        menu::step(&mut full, menu::CONFIRM, true, &[]);
        assert!(full.menu.open_quick, "confirm on Quick must hand off");
        menu::close(&mut full);
    }

    for (text, classic) in [("overlay_style = classic", true), ("overlay_style = default", false), ("overlay_style = sideways", false)] {
        assert_eq!(saved_classic(&file::File::parse(text)), classic, "{text}");
    }
}

#[test]
fn the_legacy_switch_beats_a_saved_quick_style() {
    use larp_gpu::overlay::ingame::classic_style;
    assert!(classic_style(true, false), "LARP_OVERLAY_LEGACY=1 over a saved quick");
    assert!(classic_style(true, true));
    assert!(classic_style(false, true), "a saved classic");
    assert!(!classic_style(false, false), "quick by default");
}

#[test]
fn the_full_menu_opens_with_what_is_held_spent() {
    let mut s = fresh(scratch("full").join("settings.ini"));
    s.menu.open = true;
    menu::open_full(&mut s);
    assert_eq!(s.menu.held, !0, "keys and buttons held into the handoff fire nothing in the full menu");
    assert!(s.menu.open, "asking again keeps one menu open");
}

#[test]
fn every_frame_generation_multiplier_has_a_quick_row_and_is_kept() {
    for (row, text) in ["off", "2x", "3x", "4x", "5x", "6x"].into_iter().enumerate() {
        let shown = u8::try_from(row).expect("row");
        let path = scratch(&format!("fg-boot-{text}")).join("settings.ini");
        std::fs::write(&path, format!("frame_generation = {text}\n")).expect("settings.ini");
        assert_eq!(boot_from(&fresh(path)).known(SettingId::FrameGen), Some(shown), "{text}");

        let path = scratch(&format!("fg-pick-{text}")).join("settings.ini");
        let mut s = fresh(path.clone());
        change(&mut s, SettingId::FrameGen, shown).expect("frame generation row");
        assert_eq!(wanted(&s, "frame_generation"), Some(text), "{text}");
        assert_eq!(boot_from(&fresh(path)).known(SettingId::FrameGen), Some(shown), "{text}");
    }
}

#[test]
fn thirty_fps_has_a_row_and_other_caps_stay_custom() {
    for (text, shown) in [("frame_rate = 30", Some(value::FPS_30)), ("frame_rate = 40", None), ("frame_rate = 240", None)] {
        let path = scratch("caps").join("settings.ini");
        std::fs::write(&path, text).expect("settings.ini");
        assert_eq!(boot_from(&fresh(path)).known(SettingId::Refresh), shown, "{text}");
    }
    let path = scratch("caps-30").join("settings.ini");
    let mut s = fresh(path.clone());
    assert_eq!(change(&mut s, SettingId::Refresh, value::FPS_30), Ok(Takes::Now));
    assert!(kept(&path, "settings.ini").lines().any(|l| l.trim() == "frame_rate = 30"));
}

#[test]
fn sl_in_the_environment_reads_as_streamline_and_a_saved_sl_stays_custom() {
    for env in [" sl ", "SL", "streamline"] {
        let kept = kept_text("fg_backend", Some(Some(env.to_owned())), Some("ngx".to_owned()));
        assert_eq!(kept.as_deref(), Some("streamline"), "LARP_FG_BACKEND={env:?} starts Streamline");
    }
    assert_eq!(kept_text("fg_backend", None, Some("sl".to_owned())).as_deref(), Some("sl"));
    assert_eq!(kept_text("controls", Some(Some("sl".to_owned())), None).as_deref(), Some("sl"));

    let path = scratch("sl").join("settings.ini");
    let mut s = fresh(path.clone());
    for (saved, shown) in [("sl", None), ("SL", None), ("streamline", Some(value::ON)), ("ngx", Some(value::OFF))] {
        menu::write_value(&mut s, "fg_backend", Some(saved)).expect("fg_backend");
        let boot = boot_from(&fresh(path.clone()));
        assert_eq!(boot.known(SettingId::StreamlineFg), shown, "a saved {saved:?} shows what the launcher starts");
    }
}

#[test]
fn rows_the_environment_fixes_are_reported_fixed() {
    let mut s = fresh(scratch("fixed").join("settings.ini"));
    for id in [SettingId::Refresh, SettingId::Upscaler, SettingId::RayReconstruction, SettingId::DlssPreset] {
        assert!(!fixed(&s, id), "{id:?}");
    }
    for key in ["frame_rate", "upscaler"] {
        let o = s.opts.iter().position(|o| o.def.key == key).expect("option");
        s.opts[o].env = Some(("1".to_owned(), 1.0));
    }
    for id in [SettingId::Refresh, SettingId::Upscaler, SettingId::RayReconstruction] {
        assert!(fixed(&s, id), "{id:?}");
    }
    assert!(!fixed(&s, SettingId::DlssPreset), "a row with no backing is never fixed");
}

#[test]
fn the_upscaler_row_shows_what_the_gpu_falls_back_to() {
    use larp_gpu::dlss;
    assert_eq!(upscaler_index(dlss::DLSS), Some(value::UPSCALER_DLSS));
    assert_eq!(upscaler_index(dlss::DLSS_RR), Some(value::UPSCALER_DLSS));
    assert_eq!(upscaler_index(dlss::FSR), Some(1));
    assert_eq!(upscaler_index(dlss::XESS), Some(2));
    assert_eq!(upscaler_index(dlss::OWN), Some(3));
    assert_eq!(upscaler_index(dlss::DITTO), None, "DittoSR has no row and shows as Custom");

    let s = fresh(scratch("fallback").join("settings.ini"));
    let effective = upscaler_index(dlss::effective_upscaler());
    assert_eq!(boot_from(&s).known(SettingId::Upscaler), effective);
    assert_ne!(effective, Some(value::UPSCALER_DLSS), "with no DLSS runtime an unset upscaler is not shown as DLSS");
    let path = scratch("fallback-dlss").join("settings.ini");
    std::fs::write(&path, "upscaler = dlss\n").expect("settings.ini");
    assert_eq!(boot_from(&fresh(path)).known(SettingId::Upscaler), effective, "a saved DLSS that cannot answer shows the fallback");
}

#[test]
fn a_pending_upscaler_choice_survives_reopening_until_it_is_taken_back() {
    assert!(!larp_gpu::dlss::live(), "with no frame reset hook the upscaler waits for the next start");
    let mut s = fresh(scratch("pending-upscaler").join("settings.ini"));
    let running = boot_from(&s).known(SettingId::Upscaler);
    assert_eq!(running, upscaler_index(larp_gpu::dlss::effective_upscaler()));
    let fsr = upscaler_index(larp_gpu::dlss::FSR).expect("fsr row");
    assert_ne!(running, Some(fsr));
    assert_eq!(change(&mut s, SettingId::Upscaler, fsr), Ok(Takes::Start));
    assert_eq!(boot_from(&s).known(SettingId::Upscaler), Some(fsr), "reopening shows the choice waiting for the restart");
    assert_eq!(boot_from(&s).known(SettingId::Upscaler), Some(fsr), "and again on the next reopen");
    change(&mut s, SettingId::Upscaler, running.expect("the running upscaler has a row")).expect("revert");
    assert_eq!(boot_from(&s).known(SettingId::Upscaler), running, "taking it back shows what runs");
}

#[test]
fn texture_detail_motion_blur_and_the_rr_mode_round_trip_through_settings_ini() {
    let path = scratch("quick-new").join("settings.ini");
    let mut s = fresh(path.clone());
    let fresh_boot = boot_from(&s);
    assert_eq!(fresh_boot.get(SettingId::RrMode), 0, "an unset rr_mode reads as Auto");
    assert_eq!(fresh_boot.known(SettingId::RrMode), Some(0), "an unset rr_mode is a known Auto");
    assert_eq!(fresh_boot.label(SettingId::RrMode), "Auto");
    assert_eq!(change(&mut s, SettingId::TextureDetail, 2), Ok(Takes::Now));
    assert_eq!(change(&mut s, SettingId::MotionBlur, value::ON), Ok(Takes::Reset));
    let rr_takes = if larp_gpu::dlss::live() { Takes::Reset } else { Takes::Start };
    assert_eq!(change(&mut s, SettingId::RrMode, 3), Ok(rr_takes), "a frame reset where DLSS is live, else the next start");
    assert_eq!(wanted(&s, "texture_detail"), Some("2 levels down"));
    assert_eq!(wanted(&s, "motion_blur"), Some("on"));
    assert_eq!(wanted(&s, "rr_mode"), Some("balanced"));

    let ini = kept(&path, "settings.ini");
    for line in ["texture_detail = 2 levels down", "motion_blur = on", "rr_mode = balanced"] {
        assert!(ini.lines().any(|l| l.trim() == line), "{line} missing from {ini}");
    }
    let next = boot_from(&fresh(path.clone()));
    assert_eq!(next.get(SettingId::TextureDetail), 2);
    assert_eq!(next.get(SettingId::MotionBlur), value::ON);
    assert_eq!(next.get(SettingId::RrMode), 3);

    let mut s = fresh(path.clone());
    assert_eq!(change(&mut s, SettingId::RrMode, 0), Ok(rr_takes));
    assert_eq!(wanted(&s, "rr_mode"), None, "Auto leaves rr_mode to follow the upscaler");
    let ini = kept(&path, "settings.ini");
    assert!(ini.lines().any(|l| l.trim() == "rr_mode = default"), "{ini}");
    let reloaded = boot_from(&fresh(path));
    assert_eq!(reloaded.known(SettingId::RrMode), Some(0), "Auto stays known after a reload");
    assert_eq!(reloaded.label(SettingId::RrMode), "Auto");
    assert_eq!(apply(&mut s, SettingId::TextureDetail, 3), Err(HostError::Rejected));
    assert_eq!(apply(&mut s, SettingId::RrMode, 6), Err(HostError::Rejected));
}

#[test]
fn texture_detail_and_the_rr_mode_fixed_by_the_environment_are_refused() {
    let path = scratch("quick-env").join("settings.ini");
    let mut s = fresh(path.clone());
    for (key, id, env, v) in [
        ("texture_detail", SettingId::TextureDetail, ("1", 1.0), 2),
        ("rr_mode", SettingId::RrMode, ("0.5", 0.5), 1),
    ] {
        let o = s.opts.iter().position(|o| o.def.key == key).expect("option");
        assert_eq!(s.opts[o].def.env, Some(if key == "rr_mode" { "LARP_DLSS_RR_SCALE" } else { "LARP_TEXTURE_DETAIL" }));
        s.opts[o].env = Some((env.0.to_owned(), env.1));
        assert!(fixed(&s, id), "{id:?} shows locked");
        assert_eq!(apply(&mut s, id, v), Err(HostError::Rejected), "{id:?}");
        assert_eq!(s.opts[o].wanted, None, "{id:?} left alone");
    }
    assert!(!path.exists(), "nothing is written for a refused change");
    let shown = boot_from(&s);
    assert_eq!(shown.get(SettingId::TextureDetail), 1, "the overlay shows what LARP_TEXTURE_DETAIL set");
    assert_eq!(shown.get(SettingId::RrMode), 4, "the overlay shows what LARP_DLSS_RR_SCALE set");
}
