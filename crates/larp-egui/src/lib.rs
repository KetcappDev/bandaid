//! The layer's in-game drawing with egui (emilk, MIT or Apache-2.0): the F10 settings menu (the in-game demo's
//! panel docked at the right), the F9 performance panel, the F8 window of the logical processors, the pipelines' pill
//! and the caller's corner panel ([`PanelView`]), over the frame.
//!
//! No window, no thread of its own: egui lays out and tessellates on the present's thread ([`Ui::frame_look`],
//! [`Ui::frame`]) and a small Direct3D 12 painter of its own (`gpu`, as Dear ImGui's DX12 backend is) records the
//! triangles into the present's command list ([`Ui::record`]). egui runs only when something changed (the menu, the
//! panel's figures, an animation still under way); else the last frame's triangles, already in the card's upload
//! memory, are recorded again.
//!
//! Text: Segoe UI, Segoe UI Semibold, Segoe Fluent Icons (else Segoe MDL2 Assets) and Cascadia Mono (else Consolas)
//! from the system's font folder, egui's own faces after them.

use std::ffi::c_void;
use std::sync::Mutex;

mod dwrite;
pub mod look;
mod scene;
mod theme;

#[cfg(windows)]
mod gpu;

/// How a row's value reads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    /// The value, its place among the option's values, and arrows.
    #[default]
    Choice,
    /// An off/on option: a switch, on or not.
    Switch(bool),
    /// An action (the launcher's): the value as a button, no place among values.
    Action,
}

/// One option of the page shown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuRow {
    pub label: String,
    pub value: String,
    /// The value's place among the option's values, from 1, and how many there are.
    pub index: u32,
    pub count: u32,
    pub kind: Kind,
    /// Fixed by a variable of the environment.
    pub fixed: bool,
    /// A change takes effect at the next start.
    pub later: bool,
    /// The value is the default (the title's own).
    pub default: bool,
    /// What the option does: the line under its name, and the help.
    pub about: String,
    /// Every value's text, in the order of `index` (the first is the default, where the option has one): the
    /// segments, the slider's stops or the dropdown's entries. Empty for actions.
    pub choices: Vec<String>,
    /// The section (a card under a heading) the row stands in; rows of one section follow each other.
    pub section: String,
    /// Its values are steps of one number: drawn as a slider.
    pub slider: bool,
}

/// The colour of the line saying when a change takes effect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    #[default]
    Dim,
    Now,
    Later,
    Fixed,
}

/// The menu as it stands.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MenuView {
    pub title: String,
    pub tabs: Vec<String>,
    pub tab_shown: usize,
    pub section: String,
    pub rows: Vec<MenuRow>,
    pub cursor: usize,
    /// A value of the cursor's row is being chosen.
    pub editing: bool,
    pub about: String,
    pub effect: String,
    pub effect_tone: Tone,
    pub note: String,
    /// The page's line under its name.
    pub subtitle: String,
    /// The page has options that a Reset page puts back to their defaults.
    pub can_reset: bool,
    /// Reset page was asked once: the next one does it.
    pub reset_asking: bool,
    /// The last change came from the keys or the pad (not the mouse): the cursor's row is marked and kept in view.
    pub keys_used: bool,
    /// The video memory card at the page's head (`None`: none on this page).
    pub vram: Option<VramView>,
}

/// The video memory card of a menu page: the card's memory in use now and the budget the system gives the game (as
/// the system counts them; 0: not measured yet), the card's own size, the approximate share of each feature now in
/// effect, and the approximate change a choice taking effect at the next start makes. Megabytes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VramView {
    pub used_mb: f32,
    pub budget_mb: f32,
    pub card_mb: f32,
    /// Each costed feature in effect: what it is and about how much it takes.
    pub parts: Vec<(String, f32)>,
    /// About how much more (less, negative) the choices waiting for the next start take, and which they are.
    pub later_mb: f32,
    pub later_what: String,
}

/// A rectangle of a [`PanelView`], in pixels; `rgba` red in the low byte.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PanelRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub rgba: u32,
}

/// The face of a [`PanelText`]: the body text (Segoe UI), its bold (Semibold), its heads (Semibold), or the panel's
/// font with letters all as wide (Cascadia Mono, else Consolas).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Font {
    #[default]
    Body,
    Bold,
    Head,
    Mono,
}

/// Where a [`PanelText`]'s `x` is: its left, its right, or the gap after the text before it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Align {
    #[default]
    Left,
    Right,
    After,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelText {
    pub text: String,
    pub x: f32,
    /// The foot of its capitals.
    pub baseline: f32,
    /// Its capitals' height.
    pub cap: f32,
    pub rgba: u32,
    pub font: Font,
    pub align: Align,
}

/// A panel laid out by the caller (the performance panel), drawn as it is: the plate between `(x0, y0)` and
/// `(x1, y1)`, the rectangles over it, then the text, all in pixels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelView {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub rects: Vec<PanelRect>,
    pub texts: Vec<PanelText>,
}

/// A key of the foot: one to three caps and what they do.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hint {
    pub keys: Vec<String>,
    pub text: String,
}

/// The keys a menu shows in place of the game's (the launcher's): the key at the title's right and what it does,
/// the foot's keys, and the rows of the description (0: the game's 2).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Keys {
    pub corner: Option<(String, String)>,
    pub hints: Vec<Hint>,
    pub about_lines: u32,
    /// The panel fills the frame, edge to edge (the launcher's window), instead of docked with a margin.
    pub fill: bool,
}

/// A [`MenuView`] and its [`Keys`] kept for the drawing, made where the menu changes: a frame ([`Ui::frame_look`])
/// only points at it.
#[derive(Clone, Debug)]
pub struct PreparedMenu {
    pub(crate) menu: MenuView,
    pub(crate) keys: Option<Keys>,
    pub(crate) serial: u64,
}

impl PreparedMenu {
    pub fn new(menu: &MenuView, keys: Option<&Keys>) -> PreparedMenu {
        PreparedMenu { menu: menu.clone(), keys: keys.cloned(), serial: look::serial() }
    }
}

/// What lies at a point of the menu drawn last ([`hit`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hit {
    None,
    Tab(usize),
    /// The page before (the LB cap).
    PrevTab,
    /// The page after (the RB cap).
    NextTab,
    Row(usize),
    /// A row's left arrow.
    RowLeft(usize),
    /// A row's right arrow.
    RowRight(usize),
    /// A key of the foot, by its place among [`Keys::hints`].
    Hint(usize),
    /// The key at the title's right.
    Corner,
    /// A row's value `.1` (its place among [`MenuRow::choices`], from 0): a segment, a slider's stop, an entry of
    /// the open list.
    Choose(usize, usize),
    /// A row's list opened (or closed, when open).
    Open(usize),
    /// A row's switch flipped, or its button pressed.
    Toggle(usize),
    /// A row back to its default (its undo button).
    ResetRow(usize),
    /// The page's Reset page.
    ResetPage,
    /// The menu's close button.
    Close,
    /// The panel where nothing is: taken, nothing done.
    Panel,
    /// The slider of row `.0` grabbed at `.1` (0..1 along its track, in thousandths).
    Slide(usize, u32),
}

/// The menu's parts drawn last, in the frame's pixels (x0, y0, x1, y1), the last one added at a point winning.
static HITS: Mutex<Vec<([f32; 4], Hit)>> = Mutex::new(Vec::new());

pub(crate) fn set_hits(hits: Vec<([f32; 4], Hit)>) {
    *HITS.lock().unwrap_or_else(|e| e.into_inner()) = hits;
}

/// Where the mouse is over the frame (its pixels), `None` when it is not over the game's window, and the wheel's
/// notches not yet taken: given by the game's window, taken by the menu's next frame.
static POINTER: Mutex<(Option<[f32; 2]>, f32)> = Mutex::new((None, 0.0));
/// The size of the frame the menu was drawn on last, pixels.
static LAST_SIZE: Mutex<(u32, u32)> = Mutex::new((0, 0));

/// The mouse is at `(x, y)` (pixels of the frame), or off the window.
pub fn set_pointer(at: Option<(f32, f32)>) {
    POINTER.lock().unwrap_or_else(|e| e.into_inner()).0 = at.map(|(x, y)| [x, y]);
}

/// The wheel turned `notches` (positive: away from the user).
pub fn wheel(notches: f32) {
    POINTER.lock().unwrap_or_else(|e| e.into_inner()).1 += notches;
}

pub(crate) fn take_pointer() -> (Option<[f32; 2]>, f32) {
    let mut p = POINTER.lock().unwrap_or_else(|e| e.into_inner());
    let wheel = std::mem::take(&mut p.1);
    (p.0, wheel)
}

pub(crate) fn set_last_size(w: u32, h: u32) {
    *LAST_SIZE.lock().unwrap_or_else(|e| e.into_inner()) = (w, h);
}

/// The size of the frame the menu was drawn on last (pixels): the space of [`hit`] and [`set_pointer`].
pub fn last_size() -> (u32, u32) {
    *LAST_SIZE.lock().unwrap_or_else(|e| e.into_inner())
}

/// What lies at `(x, y)` (pixels of the frame) in the menu drawn last, by any [`Ui`] of the process.
pub fn hit(x: f32, y: f32) -> Hit {
    let hits = HITS.lock().unwrap_or_else(|e| e.into_inner());
    hits.iter().rev().find(|(r, _)| x >= r[0] && x < r[2] && y >= r[1] && y < r[3]).map_or(Hit::None, |h| h.1)
}

/// The drawing on the layer's device. Its calls come from one thread at a time.
pub struct Ui {
    scene: scene::Scene,
    #[cfg(windows)]
    gpu: gpu::Gpu,
    /// Something is to be recorded: the frame built last drew something.
    drawn: bool,
    /// The back buffer's format the frame built last was for.
    format: u32,
}

// SAFETY: the device's objects are free-threaded; `&mut self` keeps the calls one at a time.
unsafe impl Send for Ui {}

impl Ui {
    /// The drawing for `device` (an `ID3D12Device*`) with `frames` frames in flight at most.
    ///
    /// # Safety
    /// `device` is a live `ID3D12Device`; it outlives the drawing.
    #[cfg(windows)]
    pub unsafe fn new(device: *mut c_void, frames: u32) -> Option<Self> {
        // SAFETY: the caller's live device.
        let gpu = unsafe { gpu::Gpu::new(device, frames) }?;
        // The panels' text laid thinner where they are blended in linear light.
        let scene = scene::Scene::new_linear(gpu.linear());
        Some(Ui { scene, gpu, drawn: false, format: 0 })
    }

    /// Builds the next frame, `width` x `height` pixels of DXGI format `format`, at `now` seconds (any steady
    /// clock): `menu` `None` while the menu is closed. True if there is something to record (the menu, or its
    /// fade as it closes).
    #[allow(clippy::too_many_arguments)]
    pub fn frame(
        &mut self,
        menu: Option<&MenuView>,
        panel: Option<&PanelView>,
        width: u32,
        height: u32,
        scale: f32,
        now: f64,
        format: u32,
    ) -> bool {
        self.frame_keyed(menu, None, panel, width, height, scale, now, format)
    }

    /// [`Ui::frame`] with `keys` in place of the game's (`None`: the game's).
    #[allow(clippy::too_many_arguments)]
    pub fn frame_keyed(
        &mut self,
        menu: Option<&MenuView>,
        keys: Option<&Keys>,
        panel: Option<&PanelView>,
        width: u32,
        height: u32,
        scale: f32,
        now: f64,
        format: u32,
    ) -> bool {
        // (A menu given here is compared by its content: it carries no number of its own.)
        let menu = menu.map(|m| PreparedMenu { menu: m.clone(), keys: keys.cloned(), serial: 0 });
        let place = look::Place { menu_scale: scale, ..look::Place::default() };
        let inputs = scene::Inputs {
            menu: menu.as_ref(),
            perf: None,
            cores: None,
            top: None,
            panel,
            place,
            width,
            height,
            now,
        };
        self.step(&inputs, format)
    }

    /// Builds the next frame in the look ([`look`], `LARP_MENU_LOOK=oplite`): `menu`, `perf` and `cores` (the F8
    /// window) and `top` (the pipelines' pill) each `None` when not shown, at `place`. True if there is something to
    /// record.
    #[allow(clippy::too_many_arguments)]
    pub fn frame_look(
        &mut self,
        menu: Option<&PreparedMenu>,
        perf: Option<&look::Perf>,
        cores: Option<&look::Cores>,
        top: Option<&look::Top>,
        place: &look::Place,
        width: u32,
        height: u32,
        now: f64,
        format: u32,
    ) -> bool {
        let inputs = scene::Inputs { menu, perf, cores, top, panel: None, place: *place, width, height, now };
        self.step(&inputs, format)
    }

    fn step(&mut self, inputs: &scene::Inputs<'_>, format: u32) -> bool {
        if format != self.format {
            // Another back buffer: the frame is built (and laid in upload memory) anew for its pipeline.
            self.format = format;
            self.scene.invalidate();
        }
        match self.scene.frame(inputs) {
            scene::Step::Nothing => {
                self.drawn = false;
            }
            scene::Step::Same => {}
            scene::Step::New(painted) => {
                #[cfg(windows)]
                {
                    self.drawn = self.gpu.prepare(painted, inputs.width, inputs.height, format);
                }
                #[cfg(not(windows))]
                {
                    let _ = (painted, format);
                    self.drawn = true;
                }
            }
        }
        self.drawn
    }

    /// Records the frame built last into `list` (an `ID3D12GraphicsCommandList*`) over `target` (an
    /// `ID3D12Resource*` in the render-target state, of the frame's format). Sets the list's render target, viewport,
    /// root signature, pipeline and descriptor heaps.
    ///
    /// # Safety
    /// `list` is open for recording and `target` a live texture of the frame's size and format.
    #[cfg(windows)]
    pub unsafe fn record(&mut self, list: *mut c_void, target: *mut c_void) -> bool {
        if !self.drawn {
            return false;
        }
        // SAFETY: as the caller promises.
        unsafe { self.gpu.record(list, target) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_part_added_at_a_point_wins() {
        let _held = scene::tests::DRAWING.lock().unwrap_or_else(|e| e.into_inner());
        set_hits(vec![([0.0, 0.0, 100.0, 100.0], Hit::Row(3)), ([10.0, 10.0, 20.0, 20.0], Hit::RowRight(3))]);
        assert_eq!(hit(15.0, 15.0), Hit::RowRight(3));
        assert_eq!(hit(50.0, 50.0), Hit::Row(3));
        assert_eq!(hit(150.0, 50.0), Hit::None);
        set_hits(Vec::new());
        assert_eq!(hit(15.0, 15.0), Hit::None);
    }

    /// The whole drawing on Direct3D 12's software device (WARP): the menu, the F9 panel, the F8 window and the
    /// pill built and recorded over a black target, read back; then the same frame recorded again without a build.
    #[cfg(windows)]
    #[test]
    #[allow(non_snake_case)]
    fn the_painter_draws_on_a_software_device() {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::Win32::Graphics::Dxgi::Common::*;
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
        use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
        use windows::core::Interface;

        let _held = scene::tests::DRAWING.lock().unwrap_or_else(|e| e.into_inner());
        // `LARP_EGUI_SIZE=2560x1440` (with `LARP_EGUI_DUMP`): the frame at another size, the menu at its scale;
        // `LARP_EGUI_POINTER=x,y` the mouse there; `LARP_EGUI_MENU=cursor,editing` the menu's cursor.
        let size = std::env::var("LARP_EGUI_SIZE").ok().and_then(|v| v.split_once('x').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))));
        let (W, H): (u32, u32) = size.unwrap_or((1280, 720));
        // SAFETY: a test's own device and objects, waited on before they are read or dropped.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory1().unwrap();
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().unwrap();
            let mut device: Option<ID3D12Device> = None;
            if D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device).is_err() {
                eprintln!("no WARP device here: the test is skipped");
                return;
            }
            let device = device.unwrap();
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() }).unwrap();
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            let mut fenced = 0u64;
            let mut target: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: u64::from(W),
                        Height: H,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_RENDER_TARGET,
                    Some(&D3D12_CLEAR_VALUE {
                        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                        Anonymous: D3D12_CLEAR_VALUE_0 { Color: [0.0, 0.0, 0.0, 1.0] },
                    }),
                    &mut target,
                )
                .unwrap();
            let target = target.unwrap();
            let pitch = W * 4;
            let mut readback: Option<ID3D12Resource> = None;
            device
                .CreateCommittedResource(
                    &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() },
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                        Width: u64::from(pitch * H),
                        Height: 1,
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    None,
                    &mut readback,
                )
                .unwrap();
            let readback = readback.unwrap();
            let rtv_heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV, NumDescriptors: 1, ..Default::default() })
                .unwrap();
            let rtv = rtv_heap.GetCPUDescriptorHandleForHeapStart();
            device.CreateRenderTargetView(&target, None, rtv);

            let mut ui = Ui::new(device.as_raw(), 3).expect("the painter starts on WARP");
            let perf = look::Perf::new(&scene::tests::sample_view(false));
            let cores = look::Cores::new(&scene::tests::sample_cores());
            let top = look::Top { title: "Compiling pipelines".into(), count: "6511 / 22867".into(), part: 6511.0 / 22867.0 };
            let (cursor, editing) = std::env::var("LARP_EGUI_MENU")
                .ok()
                .and_then(|v| v.split_once(',').and_then(|(a, b)| Some((a.parse().ok()?, b == "1"))))
                .unwrap_or((2, false));
            let menu = scene::tests::sample_menu(cursor, editing);
            if let Some((x, y)) = std::env::var("LARP_EGUI_POINTER").ok().and_then(|v| v.split_once(',').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))) {
                set_pointer(Some((x, y)));
            }
            // At the menu's scale for this target (1 on 2560 x 1440), or `LARP_EGUI_SCALE`'s (to look at a part larger).
            let scale = std::env::var("LARP_EGUI_SCALE").ok().and_then(|v| v.parse().ok()).unwrap_or(H as f32 / 1440.0);
            // `LARP_EGUI_PANELS=1`: the panels alone, at the old ImGui preview's place (margin 12), to lay beside it.
            let panels_only = std::env::var_os("LARP_EGUI_PANELS").is_some();
            let place = look::Place { menu_scale: scale, panel_scale: scale, margin: if panels_only { 12.0 } else { 6.0 }, ..look::Place::default() };
            let format = DXGI_FORMAT_R8G8B8A8_UNORM.0 as u32;
            // `LARP_EGUI_CASE`: one of the old previews' pictures alone (with `LARP_EGUI_PANELS=1`): `panel`, `compact`,
            // `cores` (stacked under the panel's box, as the old preview stacked it), `top`; `cores-top` the F8 window
            // with the layer's biggest threads; `all` the three with the old F8 window; else all of them.
            let case = std::env::var("LARP_EGUI_CASE").unwrap_or_default();
            let compact = look::Perf::new(&scene::tests::sample_view(true));
            let old_cores = look::Cores::new(&look::CoresView { layer_top: Vec::new(), ..scene::tests::sample_cores() });
            type Shown<'a> = (Option<&'a look::Perf>, Option<&'a look::Cores>, Option<&'a look::Top>);
            let shown: Shown<'_> = match case.as_str() {
                "panel" => (Some(&perf), None, None),
                "compact" => (Some(&compact), None, None),
                "cores" => (None, Some(&old_cores), None),
                "cores-top" => (None, Some(&cores), None),
                "top" => (None, None, Some(&top)),
                "all" => (Some(&perf), Some(&old_cores), Some(&top)),
                _ => (Some(&perf), Some(&cores), Some(&top)),
            };
            let mut run = |ui: &mut Ui, now: f64, read: bool, shown: Shown<'_>| -> (bool, Vec<u8>) {
                let menu_shown = if panels_only { None } else { Some(&menu) };
                let built = ui.frame_look(menu_shown, shown.0, shown.1, shown.2, &place, W, H, now, format);
                allocator.Reset().unwrap();
                let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).unwrap();
                list.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 1.0], None);
                let recorded = built && ui.record(list.as_raw(), target.as_raw());
                let barrier = |before, after| D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                            pResource: std::mem::transmute_copy(&target),
                            Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                            StateBefore: before,
                            StateAfter: after,
                        }),
                    },
                };
                if read {
                    list.ResourceBarrier(&[barrier(D3D12_RESOURCE_STATE_RENDER_TARGET, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    list.CopyTextureRegion(
                        &D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(&readback),
                            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                                PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
                                    Offset: 0,
                                    Footprint: D3D12_SUBRESOURCE_FOOTPRINT { Format: DXGI_FORMAT_R8G8B8A8_UNORM, Width: W, Height: H, Depth: 1, RowPitch: pitch },
                                },
                            },
                        },
                        0,
                        0,
                        0,
                        &D3D12_TEXTURE_COPY_LOCATION {
                            pResource: std::mem::transmute_copy(&target),
                            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
                        },
                        None,
                    );
                    list.ResourceBarrier(&[barrier(D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                }
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                fenced += 1;
                queue.Signal(&fence, fenced).unwrap();
                fence.SetEventOnCompletion(fenced, event).unwrap();
                WaitForSingleObject(event, INFINITE);
                let mut pixels = Vec::new();
                if read {
                    let mut at: *mut std::ffi::c_void = std::ptr::null_mut();
                    readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: (pitch * H) as usize }), Some(&mut at)).unwrap();
                    pixels = std::slice::from_raw_parts(at.cast::<u8>(), (pitch * H) as usize).to_vec();
                    readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
                }
                (recorded, pixels)
            };
            // The F8 window alone stacks under the panel last drawn (as the old previews' did).
            if case.starts_with("cores") {
                let (recorded, _) = run(&mut ui, 0.5, false, (Some(&perf), None, None));
                assert!(recorded);
            }
            // Opening: frames built while the menu slides in; the last at the old previews' time (the culprit ring's
            // pulse at 1/60 s, the spinner at 0.35 s, each a whole number of turns on).
            let last = if case == "top" { 0.35 + 1.2 * 2.0 } else { 1.0 / 60.0 + 2.0 };
            let mut now = last - 40.0 / 60.0;
            for _ in 0..40 {
                let (recorded, _) = run(&mut ui, now, false, shown);
                assert!(recorded);
                now += 1.0 / 60.0;
            }
            let (recorded, pixels) = run(&mut ui, last, true, shown);
            assert!(recorded);
            let at = |x: u32, y: u32| {
                let i = (y * pitch + x * 4) as usize;
                [pixels[i], pixels[i + 1], pixels[i + 2]]
            };
            if let Some(path) = std::env::var_os("LARP_EGUI_DUMP") {
                std::fs::write(path, png(W, H, pitch, &pixels)).unwrap();
            }
            if panels_only {
                return;
            }
            let lit = (0..W * H).filter(|i| at(i % W, i / W) != [0, 0, 0]).count();
            assert!(lit > (W * H / 8) as usize, "only {lit} pixels drawn");
            // The menu's surface at the right ([24, 24, 24], over a black frame).
            let surface = at(W - 40, H / 2);
            assert!(surface.iter().all(|c| (16..=40).contains(c)), "the menu's surface reads {surface:?}");
            // Some text or accent somewhere bright.
            assert!((0..W * H).any(|i| at(i % W, i / W).iter().all(|c| *c > 200)), "nothing bright drawn");
            // Settled: the next frames are recorded without a build, and draw the same.
            for _ in 0..30 {
                run(&mut ui, now, false, shown);
                now += 1.0 / 60.0;
            }
            let (recorded, again) = run(&mut ui, now, true, shown);
            assert!(recorded);
            let differ = pixels.chunks(4).zip(again.chunks(4)).filter(|(a, b)| a[..3] != b[..3]).count();
            // (The pill's spinner and the culprit's pulse still move.)
            assert!(differ < (W * H / 50) as usize, "{differ} pixels differ between settled frames");
            let _ = windows::Win32::Foundation::CloseHandle(event);
        }
    }

    /// An RGBA picture as a PNG file (stored, not compressed), to look at the WARP test's frame.
    #[cfg(windows)]
    fn png(w: u32, h: u32, pitch: u32, rgba: &[u8]) -> Vec<u8> {
        fn crc(data: &[u8]) -> u32 {
            let mut c = 0xffff_ffffu32;
            for b in data {
                c ^= u32::from(*b);
                for _ in 0..8 {
                    c = if c & 1 != 0 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
                }
            }
            !c
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8], data: &[u8]) {
            out.extend((data.len() as u32).to_be_bytes());
            let mut body = kind.to_vec();
            body.extend_from_slice(data);
            out.extend_from_slice(&body);
            out.extend(crc(&body).to_be_bytes());
        }
        let mut raw = Vec::new();
        for y in 0..h {
            raw.push(0u8);
            for x in 0..w {
                let i = (y * pitch + x * 4) as usize;
                raw.extend_from_slice(&[rgba[i], rgba[i + 1], rgba[i + 2], 255]);
            }
        }
        let mut z = vec![0x78, 0x01];
        for (i, block) in raw.chunks(65535).enumerate() {
            let last = (i + 1) * 65535 >= raw.len();
            z.push(u8::from(last));
            z.extend((block.len() as u16).to_le_bytes());
            z.extend((!(block.len() as u16)).to_le_bytes());
            z.extend_from_slice(block);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for x in &raw {
            a = (a + u32::from(*x)) % 65521;
            b = (b + a) % 65521;
        }
        z.extend(((b << 16) | a).to_be_bytes());
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        let mut ihdr = Vec::new();
        ihdr.extend(w.to_be_bytes());
        ihdr.extend(h.to_be_bytes());
        ihdr.extend([8, 6, 0, 0, 0]);
        chunk(&mut out, b"IHDR", &ihdr);
        chunk(&mut out, b"IDAT", &z);
        chunk(&mut out, b"IEND", &[]);
        out
    }
}
