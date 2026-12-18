//! `--feature-test <dir>` (with a copy of the launcher's folder that holds a file named FEATURE-TEST-COPY): every
//! row of every page worked through the window's own handler of clicks and keys (`App::apply`), options.ini (and
//! the game's settings.ini, game-dir.txt, a slot) kept after each step in `<dir>`, with `<dir>\manifest.tsv` saying
//! what each step did; what would have been started or opened is written there too (nothing is). A script then
//! runs the copy's launch.ps1 -DryRun on each kept options.ini and checks the switches.

use std::fmt::Write as _;
use std::path::Path;

use super::*;

/// The checks' record: a line a step (tab-separated), and the files kept.
struct Record<'a> {
    dir: &'a Path,
    n: usize,
    lines: String,
}

impl Record<'_> {
    /// options.ini as it stands, kept as `NNNN.ini`, with `what` in the manifest.
    fn snap(&mut self, app: &App, what: &str) {
        self.n += 1;
        let _ = std::fs::copy(&app.l.paths.ini, self.dir.join(format!("{:04}.ini", self.n)));
        let _ = writeln!(self.lines, "{:04}\t{what}", self.n);
    }

    /// A line without a kept file.
    fn note(&mut self, what: &str) {
        let _ = writeln!(self.lines, "-\t{what}");
    }
}

impl App {
    /// Runs the checks; the exit code (0 when they could all be run; the script judges them).
    pub(super) fn feature_checks(&mut self, ctx: &egui::Context, dir: &Path) -> i32 {
        if !self.l.paths.root.join("FEATURE-TEST-COPY").is_file() {
            eprintln!("--feature-test: {} has no FEATURE-TEST-COPY file (the checks write into the folder: a copy only)", self.l.paths.root.display());
            return 2;
        }
        if std::fs::create_dir_all(dir).is_err() {
            return 2;
        }
        let now = ctx.input(|i| i.time);
        let mut rec = Record { dir, n: 0, lines: String::new() };
        let act = |app: &mut App, a: Act| app.apply(vec![a], ctx, now);
        rec.note(&format!("root\t{}\trelease\t{}\tscript\t{}\texe\t{}", self.l.paths.root.display(), self.l.paths.release, self.l.paths.launch.display(), self.l.paths.exe.display()));
        rec.snap(self, "start");

        // 1. Every option of every page: each of its values, then back to its default.
        for (pi, page) in PAGES.iter().enumerate() {
            if page.name == "PRESETS" {
                continue;
            }
            act(self, Act::Page(pi));
            for &item in page.items {
                match self.l.row(item).control {
                    Control::Choice { key, values, .. } => {
                        for (j, (v, label)) in values.iter().enumerate() {
                            act(self, Act::Choose(item, j));
                            rec.snap(self, &format!("opt\t{}\t{key}\t{v}\t{label}", page.name));
                        }
                        act(self, Act::Reset(item));
                        rec.snap(self, &format!("reset\t{}\t{key}\t{}", page.name, crate::ini::default_of(key)));
                    }
                    Control::Toggle(_) => {
                        // Skip intro: the launcher's own, given to launch.ps1 as -Intro (checked with Play below).
                        act(self, Act::Step(item, 1));
                        rec.note(&format!("toggle\t{}\tskip_intro\t{}", page.name, self.l.skip_intro));
                        act(self, Act::Reset(item));
                        rec.note(&format!("toggle-reset\t{}\tskip_intro\t{}", page.name, self.l.skip_intro));
                    }
                    _ => {}
                }
            }
        }

        // 2. The folder rows: Browse (the picker's answer given), Open, Default/Off, Folder again, the default.
        let folders = dir.join("folders");
        for (i, key) in FOLDER_KEYS.iter().enumerate() {
            let pick = folders.join(key);
            let _ = std::fs::create_dir_all(&pick);
            self.l.test_pick = Some(pick.clone());
            act(self, Act::Activate(Item::Folder(i)));
            let fixed = self.l.row(Item::Folder(i)).effect;
            rec.snap(self, &format!("folder-browse\t{key}\t{}\t{fixed}", pick.display()));
            act(self, Act::OpenFolder(i));
            rec.note(&format!("folder-open\t{key}\t{}", self.l.spawned.last().cloned().unwrap_or_default()));
            act(self, Act::FolderMode(i, false));
            rec.snap(self, &format!("folder-word\t{key}\t{}", crate::ini::default_of(key)));
            act(self, Act::FolderMode(i, true));
            rec.snap(self, &format!("folder-again\t{key}\t{}", pick.display()));
            if i < 2 {
                // The cache and data folders may not be inside the launcher's folder.
                act(self, Act::Reset(Item::Folder(i)));
                let inside = self.l.paths.root.join("inside");
                let _ = std::fs::create_dir_all(&inside);
                self.l.test_pick = Some(inside);
                act(self, Act::Activate(Item::Folder(i)));
                let note = self.l.note.as_ref().map(|n| n.0.clone()).unwrap_or_default();
                rec.snap(self, &format!("folder-inside-refused\t{key}\t{}\t{note}", crate::ini::default_of(key)));
            }
            act(self, Act::Reset(Item::Folder(i)));
            rec.snap(self, &format!("folder-reset\t{key}\t{}", crate::ini::default_of(key)));
        }
        // A folder given relative is under the launcher's folder, as launch.ps1 reads it.
        let rel = self.l.paths.root.join("rel-dlss");
        let _ = std::fs::create_dir_all(&rel);
        self.l.set_option("dlss_dir", "rel-dlss");
        let r = self.l.row(Item::Folder(2));
        rec.snap(self, &format!("folder-relative\tdlss_dir\t{}\tfixed={}\tpath={}", rel.display(), r.fixed, self.l.folder_path(2).map(|p| p.display().to_string()).unwrap_or_default()));
        act(self, Act::Reset(Item::Folder(2)));
        // fresh_save: refused with the shared data folder; with a data folder of its own, launch.ps1 puts the saves back.
        let save_src = dir.parent().unwrap_or(dir).join("save-src");
        let data = dir.parent().unwrap_or(dir).join("data");
        self.l.test_pick = Some(save_src.clone());
        act(self, Act::Activate(Item::Folder(5)));
        let r = self.l.row(Item::Folder(5));
        rec.snap(self, &format!("fresh-save-shared\tfresh_save\t{}\tfixed={}\t{}", save_src.display(), r.fixed, r.effect));
        self.l.test_pick = Some(data.clone());
        act(self, Act::Activate(Item::Folder(1)));
        let r = self.l.row(Item::Folder(5));
        rec.snap(self, &format!("fresh-save-own\tfresh_save\t{}\tfixed={}\t{}", save_src.display(), r.fixed, r.effect));
        act(self, Act::Reset(Item::Folder(5)));
        rec.snap(self, "fresh-save-off\tfresh_save\toff");

        // 3. The presets (the data folder set: their game settings go into its settings.ini), then Reset all.
        let settings = data.join("7952987A").join("settings.ini");
        for i in 0..SLOT0 {
            act(self, Act::Activate(Item::Preset(i)));
            let note = self.l.note.as_ref().map(|n| n.0.clone()).unwrap_or_default();
            rec.snap(self, &format!("preset\t{}\t{}\t{note}", PRESETS[i], self.l.preset_file(i).display()));
            let _ = std::fs::copy(&settings, dir.join(format!("{:04}.settings.ini", rec.n)));
        }
        act(self, Act::ResetAll);
        rec.snap(self, "reset-all-asks");
        act(self, Act::ResetAll);
        rec.snap(self, "reset-all");
        // A slot: Save, everything reset, Load.
        self.l.set_option("frame_rate", "30");
        self.l.set_option("upscaler", "fsr");
        act(self, Act::Activate(Item::SlotSave(0)));
        let _ = std::fs::copy(self.l.preset_file(SLOT0), dir.join("slot-1.ini"));
        rec.snap(self, "slot-saved\tframe_rate=30\tupscaler=fsr");
        act(self, Act::ResetAll);
        act(self, Act::ResetAll);
        rec.snap(self, "slot-reset");
        act(self, Act::Activate(Item::Preset(SLOT0)));
        rec.snap(self, "slot-loaded\tframe_rate=30\tupscaler=fsr");
        // Reset page: PICTURE's options back, a folder and another page's option left alone.
        let picture = PAGES.iter().position(|p| p.name == "PICTURE").unwrap_or(0);
        let folders_page = PAGES.iter().position(|p| p.name == "FOLDERS").unwrap_or(0);
        self.l.set_option("vsync", "on");
        self.l.set_option("hdr", "on");
        self.l.test_pick = Some(folders.join("dlss_dir"));
        act(self, Act::Activate(Item::Folder(2)));
        act(self, Act::ResetPage(picture));
        rec.snap(self, "reset-page-asks\tPICTURE");
        act(self, Act::ResetPage(picture));
        rec.snap(self, "reset-page\tPICTURE\tframe_rate=30 vsync=on hdr=on before; upscaler=fsr and dlss_dir stay");
        act(self, Act::ResetPage(folders_page));
        act(self, Act::ResetPage(folders_page));
        rec.snap(self, "reset-page\tFOLDERS");
        act(self, Act::ResetAll);
        act(self, Act::ResetAll);
        self.l.test_pick = Some(data.clone());
        act(self, Act::Activate(Item::Folder(1)));
        rec.snap(self, "base");

        // 4. Play, Play as Series S, the intro, the dry run and the other buttons: what each would start or open.
        let started = |app: &mut App, rec: &mut Record, what: &str, a: Act| {
            let before = app.l.spawned.len();
            app.apply(vec![a], ctx, now);
            let line = app.l.spawned.get(before..).map(|s| s.join(" | ")).unwrap_or_default();
            rec.note(&format!("{what}\t{line}"));
        };
        started(self, &mut rec, "play-x", Act::Activate(Item::PlayX));
        started(self, &mut rec, "play-s", Act::Activate(Item::PlayS));
        act(self, Act::Step(Item::SkipIntro, 1));
        started(self, &mut rec, "play-x-intro", Act::Activate(Item::PlayX));
        act(self, Act::Reset(Item::SkipIntro));
        started(self, &mut rec, "dry-run", Act::Activate(Item::DryRun));
        started(self, &mut rec, "logs", Act::Activate(Item::Logs));
        started(self, &mut rec, "log", Act::Activate(Item::Log));
        started(self, &mut rec, "env-ini", Act::Activate(Item::EnvIni));
        started(self, &mut rec, "zip-logs", Act::Activate(Item::ZipLogs));
        started(self, &mut rec, "runtime", Act::Activate(Item::Runtime));
        started(self, &mut rec, "open-presets", Act::OpenPresets);
        // The game's program: the picker's answer into game-dir.txt.
        let game = dir.parent().unwrap_or(dir).join("game").join("title-test.exe");
        self.l.test_pick = Some(game.clone());
        act(self, Act::Activate(Item::Program));
        let _ = std::fs::copy(&self.l.paths.game_file, dir.join("game-dir.txt"));
        rec.note(&format!("program\t{}", game.display()));

        // 5. The status pill's states.
        let pill = |app: &App| app.status().map_or("none".to_owned(), |s| format!("{:?}: {}", s.1, s.0));
        rec.note(&format!("status-ready\t{}", pill(self)));
        let ini_text = std::fs::read_to_string(&self.l.paths.ini).unwrap_or_default();
        let bad: String = ini_text.lines().map(|l| if l.trim_start().starts_with("frame_rate") { "frame_rate = 500" } else { l }).collect::<Vec<_>>().join("\r\n");
        let _ = std::fs::write(&self.l.paths.ini, bad);
        self.l.reload();
        rec.note(&format!("status-bad-option\t{}", pill(self)));
        let _ = std::fs::write(&self.l.paths.ini, &ini_text);
        self.l.reload();
        let exe = self.l.paths.exe.clone();
        let away = exe.with_extension("away");
        let _ = std::fs::rename(&exe, &away);
        rec.note(&format!("status-exe-missing\t{}", pill(self)));
        let _ = std::fs::rename(&away, &exe);
        self.l.game_running = true;
        rec.note(&format!("status-game-running\t{}", pill(self)));
        self.l.game_running = false;
        rec.note(&format!("status-ready-again\t{}", pill(self)));

        let _ = std::fs::write(dir.join("manifest.tsv"), &rec.lines);
        0
    }
}
