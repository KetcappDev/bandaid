use larp_ingame_ui::settings::value;
use larp_ingame_ui::showcase::{RecordingHost, display_4k};
use larp_ingame_ui::{GamePauseState, InputEvent, OverlayShell, Replays, Routed, SettingId, Settings, SheetState};

use super::super::{B, KeyState, MENU, PADS, PadState, VIEW, menu_held, menu_reads};
use super::{Bridge, Router, live};
use crate::settings::MenuProbe;

struct Rig {
    shell: OverlayShell,
    host: RecordingHost,
    t: f64,
    chord: bool,
    taken: usize,
}

impl Router for Rig {
    fn route(&mut self, ev: InputEvent) -> Option<Routed> {
        Some(self.shell.handle(ev, &mut self.host))
    }

    fn tick(&mut self) -> Replays {
        self.shell.tick(self.t, &mut self.host)
    }

    fn set_pause(&mut self, pause: GamePauseState) {
        self.shell.set_pause_state(pause, self.t);
    }

    fn chord_enabled(&self) -> bool {
        self.chord
    }

    fn now(&self) -> f64 {
        self.t
    }

    fn handing_off(&self) -> bool {
        self.host.full_menus > self.taken
    }
}

struct Game {
    rig: Rig,
    bridge: Bridge,
    pause: GamePauseState,
}

impl Game {
    fn new(pause: GamePauseState, chord: bool) -> Self {
        let boot = Settings::defaults().with(SettingId::BootHint, value::OFF);
        let rig = Rig { shell: OverlayShell::new(boot, display_4k(), 0.0), host: RecordingHost::default(), t: 0.0, chord, taken: 0 };
        Self { rig, bridge: Bridge::default(), pause }
    }

    fn poll(&mut self, t: f64, buttons: u32, vks: &[u8]) -> (u32, Vec<u8>) {
        let (pads, keys) = self.poll_pads(t, &[Some(buttons)], vks);
        (pads[0].unwrap_or(0), keys)
    }

    fn poll_pads(&mut self, t: f64, held: &[Option<u32>], vks: &[u8]) -> ([Option<u32>; PADS], Vec<u8>) {
        self.rig.t = t;
        self.rig.taken = self.rig.host.full_menus;
        let mut pads = pads_of(held);
        let mut keys = keys_of(vks);
        self.bridge.poll(&mut self.rig, &mut pads, &keys, self.pause, true);
        self.bridge.filter_keys(&mut keys);
        (pads.map(|p| p.map(|p| p.buttons)), keys.iter().map(|k| k.virtual_key).collect())
    }

    fn game_buttons(&mut self, t: f64, buttons: u32) -> u32 {
        self.poll(t, buttons, &[]).0
    }

    fn open(&self) -> bool {
        self.rig.shell.sheet_state() == SheetState::Open
    }
}

fn pads_of(held: &[Option<u32>]) -> [Option<PadState>; PADS] {
    let mut pads: [Option<PadState>; PADS] = [None; PADS];
    for (slot, buttons) in held.iter().enumerate() {
        pads[slot] = buttons.map(|buttons| PadState { buttons, ..PadState::default() });
    }
    pads
}

fn keys_of(vks: &[u8]) -> Vec<KeyState> {
    vks.iter().map(|&virtual_key| KeyState { scan_code: 0, code_point: 0, virtual_key, dead_key: false }).collect()
}

#[test]
fn focus_sampling_is_idle_until_an_open_sheet_or_input_needs_it() {
    let mut g = Game::new(GamePauseState::Playing, true);
    let idle = pads_of(&[Some(0)]);
    assert!(!g.bridge.needs_focus(false, &[], &idle));
    assert!(g.bridge.needs_focus(true, &[], &idle));
    assert!(g.bridge.needs_focus(false, &keys_of(&[0x41]), &idle));
    assert!(g.bridge.needs_focus(false, &[], &pads_of(&[Some(MENU)])));

    g.poll(1.0, 0, &[0x41]);
    assert!(g.bridge.needs_focus(false, &[], &idle), "the last key release still needs routing");
    g.poll(1.1, 0, &[]);
    assert!(!g.bridge.needs_focus(false, &[], &idle));

    g.game_buttons(2.0, MENU);
    assert!(g.bridge.needs_focus(false, &[], &pads_of(&[None])), "the owner can disconnect");
    g.game_buttons(2.1, 0);
    assert!(!g.bridge.needs_focus(false, &[], &idle));
}

#[test]
fn a_lone_start_while_playing_reaches_the_game_after_the_chord_window_and_never_sticks() {
    let mut g = Game::new(GamePauseState::Playing, true);
    assert_eq!(g.game_buttons(1.00, MENU), 0, "Start waits for a possible Select");
    assert_eq!(g.game_buttons(1.10, MENU), 0);
    assert_eq!(g.game_buttons(1.25, MENU), MENU, "Start is handed back once the window passes");
    assert_eq!(g.game_buttons(1.40, MENU), MENU, "and stays held while held");
    assert_eq!(g.game_buttons(1.50, 0), 0, "released with the button");

    assert_eq!(g.game_buttons(2.00, MENU), 0);
    assert_eq!(g.game_buttons(2.05, 0), MENU, "a quick tap is replayed for one poll");
    assert_eq!(g.game_buttons(2.10, 0), 0, "and is not left held");
    assert_eq!(g.game_buttons(2.50, 0), 0);
    assert!(!g.open());
}

#[test]
fn pause_then_sheet_then_a_lone_start_goes_straight_back_to_the_pause_menu() {
    let mut g = Game::new(GamePauseState::NativePauseMenu, true);
    assert_eq!(g.game_buttons(1.00, MENU), MENU, "in the pause menu a lone Start is not held back");
    assert_eq!(g.game_buttons(1.05, MENU | VIEW), MENU, "Select joining makes the chord");
    assert!(g.open(), "Start+Select over the pause menu opens the sheet");
    assert_eq!(g.game_buttons(1.30, 0), 0, "nothing of the chord reaches the game after release");

    assert_eq!(g.game_buttons(1.50, B), 0, "B closes the sheet and is the overlay's");
    assert_eq!(g.game_buttons(1.60, 0), 0);
    assert!(!g.open());

    assert_eq!(g.game_buttons(2.00, MENU), MENU, "a lone Start goes to the pause menu at once");
    assert_eq!(g.game_buttons(2.05, 0), 0, "and nothing is left held");
    assert!(!g.open());
}

#[test]
fn the_chord_while_playing_opens_the_sheet_and_the_game_sees_neither_button() {
    let mut g = Game::new(GamePauseState::Playing, true);
    assert_eq!(g.game_buttons(1.00, MENU), 0);
    assert_eq!(g.game_buttons(1.05, MENU | VIEW), 0);
    assert!(g.open());
    assert_eq!(g.game_buttons(1.40, MENU | VIEW), 0, "held chord buttons stay the overlay's");
    assert_eq!(g.game_buttons(1.50, 0), 0);
    assert_eq!(g.game_buttons(2.00, MENU), 0, "Start while the sheet is open is the overlay's");
    assert_eq!(g.game_buttons(2.30, 0), 0);
    assert!(g.open());
}

#[test]
fn f10_toggles_the_sheet_and_keys_held_into_a_close_stay_masked_until_released() {
    let mut g = Game::new(GamePauseState::Playing, true);
    let (_, keys) = g.poll(1.0, 0, &[0x79]);
    assert!(keys.is_empty(), "F10 is the overlay's");
    assert!(g.open());
    let (_, keys) = g.poll(1.1, 0, &[0x79, 0x41]);
    assert!(keys.is_empty(), "keys typed into the open sheet are the overlay's");
    let (_, keys) = g.poll(1.2, 0, &[0x41]);
    assert!(keys.is_empty());
    g.poll(1.3, 0, &[0x41, 0x79]);
    assert!(!g.open(), "F10 again closes it");
    let (_, keys) = g.poll(1.4, 0, &[0x41]);
    assert!(keys.is_empty(), "a key pressed into the sheet stays masked while held");
    let (_, keys) = g.poll(1.5, 0, &[]);
    assert!(keys.is_empty());
    let (_, keys) = g.poll(1.6, 0, &[0x41]);
    assert_eq!(keys, [0x41], "once released, the next press is the game's");
}

#[test]
fn a_bench_run_passes_start_untouched() {
    let mut g = Game::new(GamePauseState::Playing, false);
    assert_eq!(g.game_buttons(1.00, MENU), MENU, "no chord wait under a bench run");
    assert_eq!(g.game_buttons(1.05, MENU | VIEW), MENU | VIEW);
    assert!(!g.open());
    assert_eq!(g.game_buttons(1.10, 0), 0);
}


#[test]
fn a_second_pad_dropping_out_keeps_the_first_pads_start_waiting_and_then_delivered() {
    let mut g = Game::new(GamePauseState::Playing, true);
    assert_eq!(g.poll_pads(1.00, &[Some(MENU), Some(0)], &[]).0[0], Some(0), "Start waits for a possible Select");
    assert_eq!(g.poll_pads(1.10, &[Some(MENU), None], &[]).0[0], Some(0), "pad 1 leaving does not drop it");
    assert_eq!(g.poll_pads(1.25, &[Some(MENU), None], &[]).0[0], Some(MENU), "pad 0 gets its Start");
    assert_eq!(g.poll_pads(1.30, &[Some(0), None], &[]).0[0], Some(0));

    assert_eq!(g.poll_pads(2.00, &[Some(MENU), Some(0)], &[]).0[0], Some(0));
    assert_eq!(g.poll_pads(2.02, &[Some(MENU), None], &[]).0[0], Some(0));
    assert_eq!(g.poll_pads(2.05, &[Some(0), None], &[]).0[0], Some(MENU), "a tap is replayed to the pad that made it");
    assert_eq!(g.poll_pads(2.10, &[Some(0), None], &[]).0[0], Some(0));
    assert!(!g.open());
}

#[test]
fn two_pads_never_make_one_chord() {
    let mut g = Game::new(GamePauseState::Playing, true);
    assert_eq!(g.poll_pads(1.00, &[Some(MENU), Some(0)], &[]).0, [Some(0), Some(0), None, None]);
    let (pads, _) = g.poll_pads(1.05, &[Some(MENU), Some(VIEW)], &[]);
    assert_eq!(pads[1], Some(VIEW), "pad 1's Select is the game's while pad 0 owns the overlay");
    assert!(!g.open(), "Start on one pad and Select on another is no chord");
    assert_eq!(g.poll_pads(1.25, &[Some(MENU), Some(VIEW)], &[]).0[0], Some(MENU));
    g.poll_pads(1.30, &[Some(0), Some(0)], &[]);

    g.poll_pads(2.00, &[Some(0), Some(MENU)], &[]);
    g.poll_pads(2.05, &[Some(0), Some(MENU | VIEW)], &[]);
    assert!(g.open(), "pad 1 alone makes the chord once pad 0 let go");
}

#[test]
fn shift_f10_hands_over_to_the_full_menu_and_the_game_sees_neither_key() {
    let mut g = Game::new(GamePauseState::Playing, true);
    let (_, keys) = g.poll(1.0, 0, &[0x10, 0x79]);
    assert_eq!(keys, [0x10], "F10 is the overlay's, Shift alone the game's");
    assert_eq!(g.rig.host.full_menus, 1);
    assert!(!g.open(), "the quick sheet stays closed when the full menu takes over");
    g.poll(1.1, 0, &[]);
    let (_, keys) = g.poll(1.2, 0, &[0x79]);
    assert!(keys.is_empty());
    assert!(g.open(), "plain F10 is still the quick sheet");
    assert_eq!(g.rig.host.full_menus, 1);
}

#[test]
fn enter_on_all_settings_and_f10_in_one_poll_open_only_the_full_menu() {
    let mut g = Game::new(GamePauseState::Playing, true);
    g.poll(1.0, 0, &[0x79]);
    g.poll(1.1, 0, &[]);
    let mut t = 2.0;
    while !g.rig.shell.full_menu_focused() {
        assert!(t < 20.0, "Down reaches All Settings");
        g.poll(t, 0, &[0x28]);
        g.poll(t + 0.05, 0, &[]);
        t += 0.1;
    }
    let (_, keys) = g.poll(t, 0, &[0x0D, 0x79]);
    assert_eq!(g.rig.host.full_menus, 1);
    assert!(!g.open(), "an F10 behind Enter never reopens the quick sheet");
    assert!(keys.is_empty(), "the game sees neither key");
}

#[test]
fn a_start_select_in_the_hand_off_poll_never_reopens_the_quick_sheet() {
    let mut g = Game::new(GamePauseState::Playing, true);
    let (pads, keys) = g.poll_pads(1.0, &[Some(MENU | VIEW)], &[0x10, 0x79]);
    assert_eq!(g.rig.host.full_menus, 1);
    assert!(!g.open(), "routing stops once the full menu is asked for");
    assert_eq!((pads[0], keys), (Some(MENU | VIEW), vec![0x10]));
}

struct Host {
    game: Game,
    full: MenuProbe,
    stood_down: bool,
}

impl Host {
    fn poll(&mut self, t: f64, vks: &[u8]) {
        let host = (pads_of(&[Some(0)]), keys_of(vks));
        let (mut pads, mut keys) = (host.0, host.1.clone());
        let overlay = live(true, self.full.open());
        if overlay {
            if std::mem::take(&mut self.stood_down) {
                self.game.bridge = Bridge::seeded(&host.0, &host.1);
            }
            let g = &mut self.game;
            g.rig.t = t;
            g.rig.taken = g.rig.host.full_menus;
            g.bridge.poll(&mut g.rig, &mut pads, &keys, g.pause, true);
            g.bridge.filter_keys(&mut keys);
        } else {
            self.stood_down = true;
        }
        let handed = self.game.rig.handing_off() && self.full.hand_over();
        self.game.rig.taken = self.game.rig.host.full_menus;
        let (menu_pads, menu_keys) = menu_reads(handed, (&host.0, host.1.as_slice()), (&pads, keys.as_slice()));
        self.full.poll(menu_held(menu_pads, menu_keys, overlay, self.full.open()));
    }
}

#[test]
fn shift_f10_held_into_the_full_menu_fires_nothing_there_and_fresh_presses_work_in_both_menus() {
    let mut h = Host { game: Game::new(GamePauseState::Playing, true), full: MenuProbe::new(), stood_down: false };
    h.poll(1.0, &[0x10, 0x79]);
    assert_eq!(h.game.rig.host.full_menus, 1);
    assert!(h.full.open() && !h.game.open());
    assert!(crate::settings::legacy_open(), "the bridge stands down while the full menu is open");
    h.poll(1.1, &[0x10, 0x79]);
    h.poll(1.2, &[0x10, 0x79]);
    assert!(h.full.open(), "Shift+F10 held across polls never closes the full menu");
    h.poll(1.3, &[]);
    assert!(h.full.open());
    h.poll(1.4, &[0x79]);
    assert!(!h.full.open(), "a fresh F10 closes the full menu");
    assert!(!crate::settings::legacy_open());
    h.poll(1.5, &[]);
    h.poll(1.6, &[0x79]);
    assert!(h.game.open() && !h.full.open(), "the next fresh F10 is the quick sheet's");
    h.poll(1.7, &[]);
    h.poll(1.8, &[0x79]);
    assert!(!h.game.open() && !h.full.open());
    assert_eq!(h.game.rig.host.full_menus, 1);
}

#[test]
fn a_bridge_made_while_input_is_held_fires_nothing_until_it_is_let_go() {
    let mut g = Game::new(GamePauseState::Playing, true);
    g.bridge = Bridge::seeded(&pads_of(&[Some(MENU | VIEW)]), &keys_of(&[0x79]));
    let (pads, keys) = g.poll_pads(1.00, &[Some(MENU | VIEW)], &[0x79]);
    assert!(!g.open(), "a held chord or F10 from the full menu does not open the sheet");
    assert_eq!((pads[0], keys), (Some(MENU | VIEW), vec![0x79]));
    g.poll_pads(1.10, &[Some(0)], &[]);
    g.poll(1.20, 0, &[0x79]);
    assert!(g.open(), "the next press is the overlay's");
}

#[test]
fn the_quick_sheet_stands_down_while_the_full_menu_is_open() {
    assert!(live(true, false));
    assert!(!live(true, true), "never both menus at once");
    assert!(!live(false, false));
}

#[test]
fn either_shift_key_modifies_f9() {
    for shift in [0x10, 0xA0, 0xA1] {
        assert!(super::shift_held(&keys_of(&[shift, 0x78])));
    }
    assert!(!super::shift_held(&keys_of(&[0x78])));
}

#[test]
fn frontend_start_select_opens_the_sheet_and_f9_cycles_the_hud() {
    let mut g = Game::new(GamePauseState::Frontend, true);
    g.poll(0.0, 0, &[]);
    assert!(g.poll(0.1, 0, &[0x78]).1.is_empty());
    assert_eq!(g.rig.shell.settings().get(SettingId::PerfHud), value::HUD_EXPANDED);
    assert_eq!(g.game_buttons(0.2, MENU | VIEW), 0);
    assert!(g.open());
    assert!(!g.rig.shell.hint_visible());
}

#[test]
fn frontend_f10_opens_only_the_quick_sheet_and_passes_start_through_when_closed() {
    let mut h = Host { game: Game::new(GamePauseState::Loading, true), full: MenuProbe::new(), stood_down: false };
    h.poll(0.0, &[]);
    h.poll(0.1, &[0x79]);
    assert!(h.game.open() && !h.full.open());
    h.poll(0.2, &[]);
    h.poll(0.3, &[0x79]);
    assert!(!h.game.open() && !h.full.open());
    assert_eq!(h.game.game_buttons(0.4, MENU), MENU);
}
