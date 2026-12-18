//! egui on the present's thread: what a frame shows ([`Inputs`]), whether it differs from what was drawn last, and,
//! when it does (or something still moves), egui's pass over it and its tessellation ([`Scene::frame`]).
//!
//! The parts: the F9 panel (`perf`) and its compact strip, the F8 window (`cores`) and the pipelines' strip (`strip`),
//! drawn as the old ImGui drawing drew them (its shapes, `ink`; its text, `crate::dwrite`; its blending, between
//! [`Straight`] marks), then the caller's corner panel drawn as laid out (`panel`) and the F10 menu (`menu`), in that
//! order, the menu over the rest with its shade.

mod cores;
pub(crate) mod ink;
mod menu;
mod panel;
mod perf;
mod strip;

use egui::epaint::textures::TexturesDelta;
use egui::epaint::{ClippedPrimitive, PaintCallback};
use egui::{LayerId, Painter, Pos2, Rect, Shape, vec2};

use crate::dwrite::Glyphs;
use crate::look::{self, Cores, Perf, Place, Top};
use crate::theme::{self, Faces};
use crate::{Hit, PanelView, PreparedMenu};

pub(crate) use menu::MenuState;

/// Pixels a point at the output scale 1 (a 2560 x 1440 output): one, as the demo drew its points on a 1440-row screen
/// at 100 % (1.5 made every panel half as large again as the demo's). The output scale makes it 0.75 at 1080
/// rows and 1.5 at 2160.
pub(crate) const POINT: f32 = 1.0;
/// What turns on its own (the culprit ring's pulse, the pipelines' spinner) is drawn anew at most this often.
const TICK_HZ: f64 = 20.0;

/// What a frame shows.
pub(crate) struct Inputs<'a> {
    pub menu: Option<&'a PreparedMenu>,
    pub perf: Option<&'a Perf>,
    pub cores: Option<&'a Cores>,
    pub top: Option<&'a Top>,
    pub panel: Option<&'a PanelView>,
    pub place: Place,
    pub width: u32,
    pub height: u32,
    pub now: f64,
}

/// A frame egui built: its triangles and its textures' changes.
pub(crate) struct Painted {
    pub primitives: Vec<ClippedPrimitive>,
    pub textures: TexturesDelta,
    pub pixels_per_point: f32,
}

impl Drop for Painted {
    fn drop(&mut self) {
        // The textures' changes not taken (no painter, as in the tests) are let go on purpose.
        self.textures.clear();
    }
}

pub(crate) enum Step {
    /// Nothing shows.
    Nothing,
    /// As the frame built last.
    Same,
    New(Painted),
}

/// What the last frame was built from (the menu apart, `MenuState::given`).
#[derive(Clone, PartialEq)]
struct Seen {
    perf: Option<u64>,
    cores: Option<u64>,
    top: Option<Top>,
    panel: Option<PanelView>,
    place: Place,
    size: (u32, u32),
    strips: ([Option<(f32, bool)>; 2], Option<usize>),
    /// The mouse, while the menu shows (its hovers).
    pointer: Option<[i32; 2]>,
}

/// A mark in the shapes: the meshes after `Straight(true)` up to `Straight(false)` carry straight (not premultiplied)
/// colours and are blended as the old ImGui drawing blended them (`gpu`).
pub(crate) struct Straight(pub bool);

/// Where the strips stand while they slide (pixels), the compact panel's and the pipelines'.
#[derive(Default)]
pub(crate) struct StripMotion {
    pub at: [Option<Pos2>; 2],
    /// The compact counter's own motion.
    pub pill: PillMotion,
}

/// The compact counter (the pill) between frames: when it arrived (the scene's seconds), and its eased parts: the
/// processor's bars (percent), the limit's chip and the frames made (0 shut to 1 open, and the frames made as last
/// written), the red of a held stage (0 to 1), its numbers' room, and where its parts stand (`strip::PILL_STOPS`, pixels from its left;
/// the last is its width).
#[derive(Default)]
pub(crate) struct PillMotion {
    pub since: Option<f64>,
    pub cpu: f32,
    pub chip: f32,
    pub made_open: f32,
    pub made: String,
    pub heat: f32,
    pub stops: [f32; strip::PILL_STOPS],
    /// Whether the limit's chip shows; the digits each number has room for, and since when it needs fewer.
    pub limited: bool,
    pub room: [u8; strip::PILL_NUMBERS],
    pub room_low: [Option<f64>; strip::PILL_NUMBERS],
}

/// A frame's drawing: the painter, the screen in points, the time, and what the parts tell back.
pub(crate) struct Draw {
    pub p: Painter,
    pub screen: Rect,
    pub ppp: f32,
    pub now: f64,
    pub dt: f32,
    pub faces: Faces,
    /// An animation is under way: the next frame is built anew.
    pub moving: bool,
    /// Something turns on its own: frames are built anew at `TICK_HZ`.
    pub ticking: bool,
    /// The menu's parts for the mouse, in points.
    pub hits: Vec<(Rect, Hit)>,
    /// The strips' boxes, in points.
    pub strips: [Option<Rect>; 2],
    /// The mouse over the frame (points), and the wheel's notches since the frame before.
    pub pointer: Option<Pos2>,
    pub wheel: f32,
}

impl Draw {
    /// `v` moved toward `target` (see [`theme::follow`]); marks the frame moving while it does.
    pub fn follow(&mut self, v: &mut f32, target: f32, rate: f32, eps: f32) -> f32 {
        if theme::follow(v, target, rate, self.dt, eps) {
            self.moving = true;
        }
        *v
    }
}

pub(crate) struct Scene {
    ctx: egui::Context,
    faces: Faces,
    seen: Option<Seen>,
    /// The last build drew something.
    drew: bool,
    moving: bool,
    ticking: bool,
    tick: u64,
    last_now: Option<f64>,
    menu: MenuState,
    strips: StripMotion,
    /// The panels' glyphs and shapes' tables, on a texture of their own.
    glyphs: Glyphs,
    /// Built anew at the next frame whatever it shows (the back buffer's format changed).
    stale: bool,
}

impl Scene {
    /// A scene whose panels are blended in linear light (the text laid thinner for it).
    #[cfg(test)]
    pub(crate) fn new() -> Scene {
        Scene::new_linear(true)
    }

    /// A scene whose panels are blended in linear light (`linear`) or in gamma space.
    pub(crate) fn new_linear(linear: bool) -> Scene {
        let ctx = egui::Context::default();
        let faces = theme::load_fonts(&ctx);
        ctx.options_mut(|o| {
            // No egui window, no warnings of its own drawn over the game.
            o.warn_on_id_clash = false;
        });
        Scene {
            ctx,
            faces,
            seen: None,
            drew: false,
            moving: false,
            ticking: false,
            tick: 0,
            last_now: None,
            menu: MenuState::default(),
            strips: StripMotion::default(),
            glyphs: Glyphs::new(linear),
            stale: true,
        }
    }

    /// The next frame is built anew.
    pub(crate) fn invalidate(&mut self) {
        self.stale = true;
    }

    pub(crate) fn frame(&mut self, inputs: &Inputs<'_>) -> Step {
        let now = inputs.now;
        let dt = self.last_now.map_or(1.0 / 60.0, |t| (now - t).clamp(0.001, 1.0 / 30.0)) as f32;
        self.last_now = Some(now);
        let strips = {
            let s = look::strips();
            (s.kept, s.dragging)
        };
        let seen = Seen {
            perf: inputs.perf.map(|p| p.serial),
            cores: inputs.cores.map(|c| c.serial),
            top: inputs.top.cloned(),
            panel: inputs.panel.cloned(),
            place: inputs.place,
            size: (inputs.width, inputs.height),
            strips,
            pointer: None,
        };
        let menu_changed = self.menu.take_given(inputs.menu);
        let (pointer_px, wheel) = crate::take_pointer();
        let menu_shows = inputs.menu.is_some() || self.menu.showing();
        let seen = Seen {
            pointer: if menu_shows { pointer_px.map(|q| [q[0].round() as i32, q[1].round() as i32]) } else { None },
            ..seen
        };
        let wheel = if menu_shows { wheel } else { 0.0 };
        let anything = inputs.menu.is_some()
            || self.menu.showing()
            || inputs.perf.is_some()
            || inputs.cores.is_some()
            || inputs.top.is_some()
            || inputs.panel.is_some();
        if !anything || inputs.width == 0 || inputs.height == 0 {
            if self.drew || self.seen.is_none() {
                crate::set_hits(Vec::new());
                look::strips().drawn = [None, None];
            }
            self.seen = Some(seen);
            self.drew = false;
            self.moving = false;
            self.ticking = false;
            return Step::Nothing;
        }
        crate::set_last_size(inputs.width, inputs.height);
        let changed = std::mem::take(&mut self.stale) || menu_changed || wheel != 0.0 || !self.drew || self.seen.as_ref() != Some(&seen);
        let tick = (now * TICK_HZ) as u64;
        if !(changed || self.moving || (self.ticking && tick != self.tick)) {
            return Step::Same;
        }
        self.tick = tick;
        self.seen = Some(seen);
        let ppp = POINT * inputs.place.menu_scale.clamp(0.25, 4.0);
        let points = vec2(inputs.width as f32 / ppp, inputs.height as f32 / ppp);
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, points)),
            time: Some(now),
            predicted_dt: dt,
            max_texture_side: Some(8192),
            focused: true,
            ..Default::default()
        };
        raw.viewports.entry(egui::ViewportId::ROOT).or_default().native_pixels_per_point = Some(ppp);
        let ctx = self.ctx.clone();
        let faces = self.faces;
        let (menu, strips, glyphs) = (&mut self.menu, &mut self.strips, &mut self.glyphs);
        let mut told: Option<(bool, bool, Vec<(Rect, Hit)>, [Option<Rect>; 2])> = None;
        let output = ctx.run_pass(raw, |ctx| {
            let mut d = Draw {
                p: ctx.layer_painter(LayerId::background()),
                screen: Rect::from_min_size(Pos2::ZERO, points),
                ppp,
                now,
                dt,
                faces,
                moving: false,
                ticking: false,
                hits: Vec::new(),
                strips: [None, None],
                pointer: pointer_px.map(|q| Pos2::new(q[0] / ppp, q[1] / ppp)),
                wheel,
            };
            let place = inputs.place;
            let screen = d.screen;
            let mark = |on: bool| Shape::Callback(PaintCallback { rect: screen, callback: std::sync::Arc::new(Straight(on)) });
            d.p.add(mark(true));
            let f9 = perf::draw(&mut d, glyphs, inputs.perf, &place, strips);
            let frame_ms = inputs.perf.and_then(|p| p.view.frame_ms);
            cores::draw(&mut d, glyphs, inputs.cores, &place, f9, frame_ms);
            strip::draw_top(&mut d, glyphs, inputs.top, &place, strips);
            d.p.add(mark(false));
            // The glyphs the panels took for the first time, to the texture.
            glyphs.flush(ctx);
            panel::draw(&mut d, inputs.panel);
            menu::draw(&mut d, menu, inputs.menu);
            told = Some((d.moving, d.ticking, d.hits, d.strips));
        });
        let (moving, ticking, hits, drawn) = told.unwrap_or_default();
        self.moving = moving;
        self.ticking = ticking;
        let px = |r: Rect| [r.min.x * ppp, r.min.y * ppp, r.max.x * ppp, r.max.y * ppp];
        crate::set_hits(hits.into_iter().map(|(r, h)| (px(r), h)).collect());
        look::strips().drawn = drawn.map(|r| r.map(|r| [r.min.x * ppp, r.min.y * ppp, r.width() * ppp, r.height() * ppp]));
        let primitives = self.ctx.tessellate(output.shapes, output.pixels_per_point);
        self.drew = true;
        Step::New(Painted { primitives, textures: output.textures_delta, pixels_per_point: output.pixels_per_point })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::look::{Bound, CoresView, CpuView, GpuView, PerfView, stats};
    use crate::{Hint, Keys, Kind, MenuRow, MenuView, Tone, VramView};

    /// The tests that draw share the process's hits and strips.
    pub(crate) static DRAWING: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub(crate) fn sample_view(compact: bool) -> PerfView {
        PerfView {
            compact,
            fps: Some(52.0),
            frame_ms: Some(19.3),
            shown_fps: Some(104.0),
            bound: Some(Bound::Cpu),
            gpu_ms: Some(4.8),
            graph: (0..240).map(|i| if i % 50 == 0 { 60.0 } else { 18.0 }).collect(),
            stats: stats(&[19.0; 500]),
            stages: vec![("Submit".into(), 3.0), ("Present".into(), 0.4), ("GPU".into(), 4.8)],
            cpu: CpuView {
                name: "Some CPU @ 3.80GHz".into(),
                cores: 8,
                threads: 16,
                l3: 16 << 20,
                process: 64.0,
                system: 100.0,
                each: vec![80.0; 16],
                placement: Some((0x5555, 0)),
            },
            gpu: GpuView {
                name: "Some GPU".into(),
                load: Some((28.0, "Load".into())),
                rows: vec![("Clock".into(), "1,800 MHz".into()), ("Fan".into(), "57%".into())],
                memory: 24 << 30,
                driver: "621.47".into(),
                render: Some((1704, 960)),
                output: (2560, 1440),
                upscaler: "DLSS Quality".into(),
                frame_gen: "FG off".into(),
                reflex: "Reflex Boost".into(),
            },
            ram: [11 << 30, 18 << 30, 21 << 30, 32 << 30],
            vram: Some((7 << 30, 23 << 30, 24 << 30)),
            pools: (0..13).map(|i| (format!("pool {i}"), (i + 1) << 26, [200, 100, 50])).collect(),
            loading: vec![("Stream pool".into(), "2.3 GB / 6.1 GB".into(), false)],
            runtime: vec![("Pipelines".into(), "13 making".into(), true)],
            footer: "Bandaid".into(),
            game: Some((11.8, 2.1)),
            render: Some((9.4, 0.6)),
            submit: Some((5.2, 0.0)),
            ring_scale: 19.3,
            cpu_total: Some(38.4),
            cpu_share: Some(61.0),
            cpu_limit: Some(24.0),
        }
    }

    /// The old previews' F8 window (`larp-imgui`'s `sample_cores`), with the layer's biggest threads.
    pub(crate) fn sample_cores() -> CoresView {
        let n = 16;
        let load = |p: usize, k: usize| ((p * 37 + k * 11) % 60) as f32 + 25.0;
        let samples: Vec<Vec<f32>> =
            (0..7).map(|k| (0..n).map(|p| if k == 4 && (p == 2 || p == 3 || p == 11) { 97.0 } else { load(p, k) }).collect()).collect();
        let graph = (0..240usize)
            .map(|i| {
                let ms = if i == 130 { 41.5 } else if i == 40 || i == 200 { 27.0 } else { 13.0 + (i % 7) as f32 * 0.4 };
                (ms, (i < 210).then_some(i / 30))
            })
            .collect();
        CoresView {
            busy: (0..n).map(|p| if p == 3 { 96.0 } else { load(p, 7) }).collect(),
            // The cores window's owners and colours, each processor's load split among them.
            owners: (0..n)
                .map(|p| {
                    let busy = if p == 3 { 0.96 } else { load(p, 7) / 100.0 };
                    let split: [f32; 8] = if p < 4 {
                        [0.45, 0.25, 0.08, 0.07, 0.03, 0.04, 0.05, 0.03]
                    } else if p < 8 {
                        [0.10, 0.10, 0.45, 0.15, 0.05, 0.05, 0.06, 0.04]
                    } else {
                        [0.05, 0.05, 0.55, 0.05, 0.10, 0.05, 0.10, 0.05]
                    };
                    split.iter().map(|s| s * busy).collect()
                })
                .collect(),
            owner_names: ["game update", "game render", "builders", "submit (ours)", "audio", "layer other", "driver + system", "other programs"]
                .map(String::from)
                .to_vec(),
            owner_colours: vec![
                [90, 160, 255],
                [70, 215, 190],
                [255, 165, 50],
                [255, 95, 85],
                [185, 125, 255],
                [235, 215, 80],
                [150, 150, 160],
                [75, 75, 88],
            ],
            slow: (0..n).map(|p| p >= 8).collect(),
            classes: true,
            graph,
            samples,
            // (The game sends only threads at 10 ms a second or more.)
            layer_top: vec![
                ("larp-pipelines-#  shader pipelines made".into(), 640.0, 12),
                ("larp-sides  this window's own count".into(), 68.0, 1),
                ("larp-levels".into(), 10.4, 1),
                ("dstorage #  file reads".into(), 14.0, 4),
            ],
        }
    }

    pub(crate) fn sample_menu(cursor: usize, editing: bool) -> PreparedMenu {
        let row = |section: &str, label: &str, about: &str, choices: &[&str], at: usize| {
            let choices: Vec<String> = choices.iter().map(|c| (*c).to_owned()).collect();
            MenuRow {
                label: label.into(),
                value: choices[at].clone(),
                index: at as u32 + 1,
                count: choices.len() as u32,
                default: at == 0,
                about: about.into(),
                choices,
                section: section.into(),
                ..MenuRow::default()
            }
        };
        let switch = |section: &str, label: &str, about: &str, on: bool| MenuRow {
            label: label.into(),
            value: if on { "On" } else { "Off" }.into(),
            kind: Kind::Switch(on),
            index: 1 + u32::from(on),
            count: 2,
            choices: vec!["Off".into(), "On".into()],
            about: about.into(),
            section: section.into(),
            ..MenuRow::default()
        };
        let sharp = ["Default (0)", "0.0", "0.1", "0.2", "0.3", "0.4", "0.5", "0.6", "0.7", "0.8", "0.9", "1.0"];
        let mut rows = vec![
            row("Upscaler", "Upscaler", "Fixed by LARP_UPSCALER=dlss in the environment; the file's value is not used. What upscales the picture: NVIDIA DLSS, AMD FSR or DittoSR.", &["Default (DLSS or FSR)", "Off", "Dlss", "Fsr", "DittoSR"], 2),
            row("Upscaler", "Upscaler mode", "Fixed by LARP_UPSCALER_MODE=quality in the environment; the file's value is not used. The size the game renders at before upscaling.", &["Default (Balanced)", "Performance", "Balanced", "Quality", "DLAA"], 3),
            row("Upscaler", "Ray Reconstruction mode", "Render scale used when DLSS Ray Reconstruction is on.", &["Default (as Upscaler mode)", "Performance", "Balanced", "Quality", "DLAA"], 0),
            row("Upscaler", "Ray Reconstruction preset", "Ray Reconstruction's model: default, D, E or F.", &["Default (F)", "D", "E", "F"], 0),
            row("Upscaler", "Upscaler sharpening", "Sharpening after the upscaler, 0 to 1.", &sharp, 3),
            row("Upscaler", "Temporal anti-aliasing", "The title's temporal anti-aliasing: 0 turns it off.", &["Title (2)", "0", "1", "2"], 0),
            row("Frame generation", "Frame generation", "Frame generation: off, 2x, 3x or 4x.", &["Default (Off)", "Off", "2x", "3x", "4x"], 2),
            row("Frame generation", "Frame generator", "Who makes the frames: DLSS or FSR.", &["Default (DLSS or FSR)", "Dlss", "Fsr"], 1),
            switch("Frame generation", "NVIDIA Reflex", "NVIDIA Reflex: the game waits less for the card.", true),
            switch("Motion blur", "Motion blur", "The title's motion blur.", true),
            row("Motion blur", "Motion blur limit", "How far motion blur reaches.", &["Title (16)", "4", "8", "16", "32"], 0),
        ];
        rows[0].fixed = true;
        rows[1].fixed = true;
        rows[4].slider = true;
        for i in 0..12 {
            rows.push(row("Untested", &format!("Option {i}"), "Untested. Another option of the title.", &["Title", "Low", "High"], 0));
        }
        let cursor = cursor.min(rows.len() - 1);
        let view = MenuView {
            title: "SETTINGS".into(),
            tabs: if std::env::var_os("LARP_EGUI_LONG_TABS").is_some() {
                ["ANZEIGE", "HOCHSKALIERUNG", "HDR", "STEUERUNG", "GRAFIKEINSTELLUNGEN", "SCHATTEN", "TEXTUREN", "WASSER UND NEBEL", "LEISTUNGSEINSTELLUNGEN"]
            } else {
                ["DISPLAY", "UPSCALING", "HDR", "CONTROLS", "GRAPHICS", "SHADOWS", "TEXTURES", "WATER", "PERFORMANCE"]
            }
            .map(String::from)
            .to_vec(),
            tab_shown: std::env::var("LARP_EGUI_TAB").ok().and_then(|v| v.parse().ok()).unwrap_or(1),
            section: "UPSCALING".into(),
            about: rows[cursor].about.clone(),
            rows,
            cursor,
            editing,
            effect: "Takes effect at once; the title's frame is reset.".into(),
            effect_tone: Tone::Now,
            note: String::new(),
            subtitle: "Upscaler, anti-aliasing, frame generation and latency.".into(),
            can_reset: true,
            reset_asking: false,
            keys_used: true,
            vram: Some(VramView {
                used_mb: 5480.0,
                budget_mb: 9200.0,
                card_mb: 10240.0,
                parts: vec![
                    ("Output 3440x1440".into(), 690.0),
                    ("DLSS quality".into(), 150.0),
                    ("Frame gen 2x".into(), 460.0),
                ],
                later_mb: 920.0,
                later_what: "Ray Reconstruction".into(),
            }),
        };
        let hint = |keys: &[&str], text: &str| Hint { keys: keys.iter().map(|k| (*k).to_owned()).collect(), text: text.into() };
        let keys = Keys {
            corner: None,
            hints: vec![hint(&["A", "Enter"], "Change"), hint(&["Q", "E"], "Page"), hint(&["B", "Esc"], "Close")],
            about_lines: 2,
            fill: false,
        };
        PreparedMenu::new(&view, Some(&keys))
    }

    fn inputs<'a>(menu: Option<&'a PreparedMenu>, perf: Option<&'a Perf>, cores: Option<&'a Cores>, top: Option<&'a Top>, now: f64) -> Inputs<'a> {
        Inputs { menu, perf, cores, top, panel: None, place: Place::default(), width: 2560, height: 1440, now }
    }

    /// The triangles a frame built.
    fn meshes(step: &Step) -> usize {
        match step {
            Step::New(p) => p
                .primitives
                .iter()
                .map(|p| match &p.primitive {
                    egui::epaint::Primitive::Mesh(m) => m.indices.len() / 3,
                    _ => 0,
                })
                .sum(),
            _ => 0,
        }
    }

    #[test]
    fn every_part_is_laid_out_and_built_only_when_it_changes() {
        let _held = DRAWING.lock().unwrap_or_else(|e| e.into_inner());
        let mut scene = Scene::new();
        // Nothing shown: nothing built.
        assert!(matches!(scene.frame(&inputs(None, None, None, None, 0.0)), Step::Nothing));
        let perf = Perf::new(&sample_view(false));
        let cores = Cores::new(&sample_cores());
        let top = Top { title: "Compiling pipelines".into(), count: "6511 / 22867".into(), part: 0.28 };
        let menu = sample_menu(3, false);
        // The menu opening over the panel, the F8 window and the pill: built every frame while it slides in.
        let mut t = 1.0;
        let first = scene.frame(&inputs(Some(&menu), Some(&perf), Some(&cores), Some(&top), t));
        assert!(meshes(&first) > 2000, "the first frame drew {} triangles", meshes(&first));
        if let Step::New(p) = &first {
            assert!(!p.textures.set.is_empty(), "the font atlas is sent up with the first frame");
        }
        for _ in 0..90 {
            t += 1.0 / 60.0;
            let _ = scene.frame(&inputs(Some(&menu), Some(&perf), Some(&cores), Some(&top), t));
        }
        // The menu's rows, tabs and keys are there for the mouse.
        assert!(matches!(crate::hit(-1.0, -1.0), Hit::None));
        let hits = crate::HITS.lock().unwrap().clone();
        assert!(hits.iter().any(|h| h.1 == Hit::Tab(8)));
        assert!(hits.iter().any(|h| h.1 == Hit::Row(3)));
        assert!(hits.iter().any(|h| h.1 == Hit::Open(2)), "a select opens its list");
        assert!(hits.iter().any(|h| matches!(h.1, Hit::Choose(3, _))), "segments take a value");
        assert!(hits.iter().any(|h| matches!(h.1, Hit::Slide(4, _))), "the slider takes the mouse");
        assert!(hits.iter().any(|h| h.1 == Hit::Toggle(8)), "a switch flips");
        assert!(hits.iter().any(|h| h.1 == Hit::Close));
        assert!(hits.iter().any(|h| h.1 == Hit::ResetPage));
        assert!(!hits.iter().any(|h| matches!(h.1, Hit::Open(0) | Hit::Open(1))), "rows fixed by the environment take no change");
        assert!(crate::look::strip_rect(crate::look::STRIP_PIPELINES).is_some());
        // Settled, without the pill's spinner or a culprit's pulse: the same frame is used again.
        let perf = Perf::new(&PerfView { bound: None, ..sample_view(false) });
        let mut same = 0;
        for _ in 0..10 {
            t += 1.0 / 60.0;
            if matches!(scene.frame(&inputs(Some(&menu), Some(&perf), Some(&cores), None, t)), Step::Same) {
                same += 1;
            }
        }
        assert!(same >= 8, "only {same} of 10 settled frames were the same");
        // The same menu made again (a new number, the same content) is still the same frame.
        let again = PreparedMenu::new(&menu.menu, menu.keys.as_ref());
        t += 1.0 / 60.0;
        assert!(matches!(scene.frame(&inputs(Some(&again), Some(&perf), Some(&cores), None, t)), Step::Same));
        // New figures: built anew.
        let perf2 = Perf::new(&sample_view(false));
        t += 1.0 / 60.0;
        assert!(meshes(&scene.frame(&inputs(Some(&again), Some(&perf2), Some(&cores), None, t))) > 0);
        // A move of the cursor (and a value being chosen): built anew.
        let moved = sample_menu(20, true);
        t += 1.0 / 60.0;
        assert!(matches!(scene.frame(&inputs(Some(&moved), Some(&perf2), None, None, t)), Step::New(_)));
        for _ in 0..60 {
            t += 1.0 / 60.0;
            let _ = scene.frame(&inputs(Some(&moved), Some(&perf2), None, None, t));
        }
        let hits = crate::HITS.lock().unwrap().clone();
        assert!(hits.iter().any(|h| h.1 == Hit::Row(20)), "the cursor's row was scrolled into view");
        // Closed: it fades, then nothing is built.
        let mut nothing = false;
        for _ in 0..60 {
            t += 1.0 / 60.0;
            if matches!(scene.frame(&inputs(None, None, None, None, t)), Step::Nothing) {
                nothing = true;
                break;
            }
        }
        assert!(nothing, "the menu's fade ended");
        assert_eq!(crate::hit(100.0, 100.0), Hit::None);
    }

    #[test]
    fn the_compact_panel_changes_its_width_over_frames() {
        let _held = DRAWING.lock().unwrap_or_else(|e| e.into_inner());
        let mut scene = Scene::new();
        let mut view = sample_view(true);
        (view.shown_fps, view.cpu_limit) = (None, None);
        let mut now = 0.5;
        let mut width = |scene: &mut Scene, view: &PerfView| {
            let perf = Perf::new(view);
            scene.frame(&inputs(None, Some(&perf), None, None, now));
            now += 1.0 / 60.0;
            crate::look::strip_rect(crate::look::STRIP_RATE).expect("the compact panel is strip 0")[2]
        };
        let mut narrow = 0.0;
        for _ in 0..120 {
            narrow = width(&mut scene, &view);
        }
        // Frame generation starts and a limit sets in: the pill grows over frames, not at once.
        (view.shown_fps, view.cpu_limit) = (Some(104.0), Some(24.0));
        let first = width(&mut scene, &view);
        let mut wide = first;
        for _ in 0..180 {
            wide = width(&mut scene, &view);
        }
        assert!(wide > narrow + 40.0, "{narrow} to {wide}");
        assert!(first < narrow + (wide - narrow) * 0.5, "{narrow}, then {first} of {wide}");
        // And back.
        (view.shown_fps, view.cpu_limit) = (None, None);
        let first = width(&mut scene, &view);
        assert!(first > narrow + (wide - narrow) * 0.5, "{wide}, then {first} of {narrow}");
        let mut back = first;
        for _ in 0..180 {
            back = width(&mut scene, &view);
        }
        // The rate keeps the room of its three digits for a while (the rate shown was 104), then gives it back.
        assert!(back > narrow && back < narrow + 20.0, "{narrow}, held at {back}");
        for _ in 0..720 {
            back = width(&mut scene, &view);
        }
        assert_eq!(back, narrow);
        // While only the figures change, the size holds still.
        for (i, share) in [9.0, 41.0, 88.0, 17.0, 71.0].into_iter().enumerate() {
            view.cpu_share = Some(share + 10.0);
            view.gpu.load = Some((91.0 - share, "Busy".into()));
            view.fps = Some(50.0 + i as f32 * 7.0);
            view.game = Some((11.0 + share / 5.0, 0.0));
            assert_eq!(width(&mut scene, &view), narrow);
        }
    }

    #[test]
    fn the_compact_panel_and_the_corner_panel_are_drawn() {
        let _held = DRAWING.lock().unwrap_or_else(|e| e.into_inner());
        let mut scene = Scene::new();
        let perf = Perf::new(&sample_view(true));
        let step = scene.frame(&inputs(None, Some(&perf), None, None, 0.5));
        assert!(meshes(&step) > 0);
        let rect = crate::look::strip_rect(crate::look::STRIP_RATE).expect("the compact panel is strip 0");
        assert!(rect[2] > 100.0 && rect[3] >= 26.0);
        let panel = PanelView {
            x0: 10.0,
            y0: 10.0,
            x1: 300.0,
            y1: 120.0,
            rects: vec![crate::PanelRect { x0: 20.0, y0: 20.0, x1: 200.0, y1: 22.0, rgba: 0xff00_ffff }],
            texts: vec![
                crate::PanelText { text: "58".into(), x: 20.0, baseline: 60.0, cap: 20.0, rgba: 0xffff_ffff, font: crate::Font::Head, ..Default::default() },
                crate::PanelText { text: "fps".into(), x: 5.0, baseline: 60.0, cap: 10.0, rgba: 0xffff_ffff, font: crate::Font::Bold, align: crate::Align::After },
                crate::PanelText { text: "17.2 ms".into(), x: 290.0, baseline: 60.0, cap: 10.0, rgba: 0xffff_ffff, font: crate::Font::Mono, align: crate::Align::Right },
            ],
        };
        let mut i = inputs(None, None, None, None, 1.0);
        i.panel = Some(&panel);
        assert!(meshes(&scene.frame(&i)) > 0);
    }
}
