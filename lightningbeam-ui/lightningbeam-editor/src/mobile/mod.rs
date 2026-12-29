//! Mobile / phone UI shell.
//!
//! Developed on desktop behind the `LB_MOBILE_UI` env var (see [`is_mobile`]).
//!
//! The shell is a single **vertical sliding-window stack** of the existing panes: a fixed
//! top→bottom order, with a window of 2 or 3 consecutive panes visible at once. Dragging the
//! dividers between panes and the top/bottom screen edges grows, shrinks, or slides the window
//! (the R1–R6 state machine in `stack.rs`). A transport bar is pinned at the bottom as the floor.
//!
//! Each visible pane reuses the existing `PaneInstance::render_content` full-bleed (see
//! `surface.rs`). Per the wireframe, the Toolbar becomes the omnibutton and the Infopanel becomes
//! the selection inspector (later phases), so neither is in the stack.

use lightningbeam_core::layout::MobileLayout;
use eframe::egui;
use lightningbeam_core::pane::PaneType;

use crate::panes::NodePath;
use crate::RenderContext;

pub mod banner;
pub mod text_menu;
pub mod icons;
pub(crate) mod inspector;
pub mod intent;
mod omni;
mod palette;
mod stack;
mod surface;
mod topbar;
mod transport;

pub use palette::Palette;

/// Reserved sentinel namespace for mobile pane-instance paths. Desktop layout paths are built
/// from small child indices, so prefixing with `usize::MAX` guarantees mobile slots never alias a
/// real layout path in the shared `pane_instances` map.
pub const MOBILE_NS: usize = usize::MAX;

const TRANSPORT_H: f32 = 60.0;
const TOPBAR_H: f32 = 40.0;

/// Clamp a desktop dialog width to fit the current screen (with side margins). A no-op on wide
/// desktop screens (`min` keeps the desired width); on a phone-aspect window it shrinks to fit.
pub fn dialog_width(ctx: &egui::Context, desired: f32) -> f32 {
    let avail = ctx.content_rect().width() - 24.0;
    desired.min(avail.max(200.0))
}

/// Enlarge egui's spacing/sizing so the standard widgets (buttons, dropdowns, sliders, text fields)
/// in panes and dialogs are touch-friendly. Applied every frame after the theme visuals when the
/// mobile shell is active. The mobile chrome (transport, omnibutton, headers) is hand-sized already;
/// this targets the egui-widget content inside panes.
pub fn apply_touch_style(ctx: &egui::Context) {
    use egui::{FontId, TextStyle};
    ctx.style_mut(|s| {
        let sp = &mut s.spacing;
        // Minimum touch target height for buttons/sliders/checkboxes.
        sp.interact_size = egui::vec2(sp.interact_size.x.max(44.0), 38.0);
        sp.button_padding = egui::vec2(12.0, 9.0);
        sp.item_spacing = egui::vec2(10.0, 10.0);
        sp.slider_width = 200.0;
        sp.slider_rail_height = 10.0;
        sp.combo_width = 200.0;
        sp.combo_height = 360.0;
        sp.text_edit_width = 220.0;
        sp.icon_width = 24.0;
        sp.icon_width_inner = 14.0;
        sp.icon_spacing = 8.0;
        sp.scroll.bar_width = 16.0;
        sp.menu_margin = egui::Margin::same(8);
        // Larger text for touch legibility.
        s.text_styles.insert(TextStyle::Body, FontId::proportional(15.0));
        s.text_styles.insert(TextStyle::Button, FontId::proportional(15.0));
        s.text_styles.insert(TextStyle::Monospace, FontId::monospace(13.0));
        s.text_styles.insert(TextStyle::Small, FontId::proportional(12.0));
    });
}

/// Whether to start with the mobile UI: always on phones, elsewhere if the `LB_MOBILE_UI` env var is
/// set to anything but "0".
pub fn is_mobile() -> bool {
    if cfg!(phone) {
        return true;
    }
    std::env::var("LB_MOBILE_UI")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// `LB_MOBILE_UI=2` develops the mobile shell in landscape (opens a landscape phone window).
/// Orientation itself is aspect-based at render time; this only picks the initial window aspect.
pub fn is_mobile_landscape_env() -> bool {
    std::env::var("LB_MOBILE_UI").map(|v| v == "2").unwrap_or(false)
}

/// The panes that make up the vertical stack, in fixed top→bottom order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackPane {
    Outliner,
    AssetLibrary,
    Stage,
    Timeline,
    /// The instrument surface: keyboard-primary on mobile, hosting the falling-notes roll above the
    /// keys (the standalone Virtual Piano is embedded here, so it isn't a separate stack slot).
    PianoRoll,
    /// Node editor, or (toggled) the instrument/preset browser.
    NodeInstrument,
    ScriptEditor,
}

/// The stack order. Index into this is a pane's stable slot id.
pub const STACK: [StackPane; 7] = [
    StackPane::Outliner,
    StackPane::AssetLibrary,
    StackPane::Stage,
    StackPane::Timeline,
    StackPane::PianoRoll,
    StackPane::NodeInstrument,
    StackPane::ScriptEditor,
];

impl StackPane {
    /// The backing pane type. The Node/Instrument slot picks NodeEditor or PresetBrowser based on
    /// the toggle.
    pub fn pane_type(self, show_instruments: bool) -> PaneType {
        match self {
            StackPane::Outliner => PaneType::Outliner,
            StackPane::AssetLibrary => PaneType::AssetLibrary,
            StackPane::Stage => PaneType::Stage,
            StackPane::Timeline => PaneType::Timeline,
            StackPane::PianoRoll => PaneType::PianoRoll,
            StackPane::NodeInstrument => {
                if show_instruments {
                    PaneType::PresetBrowser
                } else {
                    PaneType::NodeEditor
                }
            }
            StackPane::ScriptEditor => PaneType::ScriptEditor,
        }
    }

    /// Identifies it in saved projects, so don't change these
    fn id(self) -> &'static str {
        match self {
            StackPane::Outliner => "outliner",
            StackPane::AssetLibrary => "assets",
            StackPane::Stage => "stage",
            StackPane::Timeline => "timeline",
            StackPane::PianoRoll => "instrument",
            StackPane::NodeInstrument => "nodes",
            StackPane::ScriptEditor => "script",
        }
    }

    pub fn label(self, show_instruments: bool) -> &'static str {
        match self {
            StackPane::Outliner => "Outliner",
            StackPane::AssetLibrary => "Assets",
            StackPane::Stage => "Stage",
            StackPane::Timeline => "Timeline",
            StackPane::PianoRoll => "Instrument",
            StackPane::NodeInstrument => {
                if show_instruments {
                    "Instruments"
                } else {
                    "Nodes"
                }
            }
            StackPane::ScriptEditor => "Script",
        }
    }
}

/// Whether the stage is one of the panes on screen, so that tools can be used
fn stage_visible(state: &MobileState) -> bool {
    STACK.iter().position(|p| *p == StackPane::Stage)
        .is_some_and(|slot| (state.window_top..state.window_top + state.window_count).contains(&slot))
}

/// `pane_instances` key for a stack slot.
fn slot_path(slot: usize) -> NodePath {
    vec![MOBILE_NS, slot]
}

/// An in-progress drag of a stack handle.
#[derive(Debug, Clone, Copy)]
pub struct StackDrag {
    pub handle: stack::Handle,
    /// Accumulated pointer offset (px) since the drag began (downward positive).
    pub offset: f32,
}

/// A short ease between two stack layouts (resize snap, membership change, or fullscreen toggle).
/// Both endpoints are full configs so the same animation covers panes resizing AND panes
/// entering/leaving the window.
#[derive(Debug, Clone, Copy)]
pub struct LayoutAnim {
    pub from_top: usize,
    pub from_count: usize,
    pub from_w: [f32; 3],
    pub to_top: usize,
    pub to_count: usize,
    pub to_w: [f32; 3],
    /// egui time (seconds) when the animation started (may be back-dated to continue a drag).
    pub start: f64,
    /// Duration in seconds
    pub secs: f64,
}

/// Which panes were visible, to go back to them
#[derive(Debug, Clone, Copy)]
pub struct StackLayout {
    pub top: usize,
    pub count: usize,
    pub weights: [f32; 3],
    pub show_instruments: bool,
}

/// The panes a stack drag would end with: top, count, and their heights in hundredths
pub type Landing = (usize, usize, [i32; 3]);

/// Persistent mobile-shell state, cached on `EditorApp`.
pub struct MobileState {
    /// Index into `STACK` of the topmost visible pane.
    pub window_top: usize,
    /// Number of visible panes (1, 2, or 3; 1 = a single pane filling the stack).
    pub window_count: usize,
    /// Relative heights of the visible panes (first `window_count` entries are used; normalized on
    /// use). Reset to even on any membership change; adjusted by intermediate divider snapping.
    pub weights: [f32; 3],
    /// Node/Instrument band: false = node editor, true = instrument/preset browser.
    pub show_instruments: bool,
    /// Inspector sheet height as a fraction of the region above the transport (portrait).
    pub inspector_frac: f32,
    /// Inspector side-panel width as a fraction of the region (landscape).
    pub inspector_width_frac: f32,
    /// Last frame's orientation (landscape?), to reset orientation-specific cached state on rotation.
    pub was_landscape: bool,
    /// Whether the inspector sheet is currently shown. Gated to appear on pointer *release* (a tap),
    /// not on press, so press+drag interactions aren't interrupted by the sheet popping up.
    pub inspector_visible: bool,
    /// Screen-y of the tap that opened the inspector — used to decide whether the tapped thing would
    /// be hidden by the sheet (only then do we reflow the stack).
    pub inspector_anchor_y: f32,
    /// Set when the user taps outside the sheet to dismiss it; suppresses re-showing until the
    /// selection changes. Reset when the selection signature below changes.
    pub inspector_dismissed: bool,
    /// Cheap signature of the current selection, to detect when it changes (re-show the inspector).
    pub inspector_sel_sig: u64,
    /// Whether the press under way is the one that dismissed the inspector, so its release
    /// doesn't bring it back
    pub inspector_dismissing_press: bool,
    /// Whether the tool settings are open. They take the inspector's place.
    pub tool_settings_open: bool,
    /// Whether the omnibutton radial tool menu is open.
    pub omni_open: bool,
    /// Whether the omnibutton "more" grid (all tools) is open.
    pub omni_grid_open: bool,
    /// Whether the omnibutton "+New" create grid is open.
    pub omni_create_open: bool,
    /// Top-bar overflow (⋯ commands) sheet open.
    pub overflow_open: bool,
    /// Top-bar command palette (⌕) open, and its search query.
    pub palette_open: bool,
    pub palette_query: String,
    /// Active handle drag (transient).
    pub drag: Option<StackDrag>,
    /// Where the active drag would land if let go, to tick when that changes
    pub drag_landing: Option<Landing>,
    /// The layouts to go back to with a fullscreen pane's restore button, the last one first to be restored.
    /// Emptied when the user drags to other panes.
    pub layout_history: Vec<StackLayout>,
    /// In-flight layout ease (transient).
    pub anim: Option<LayoutAnim>,
}

impl Default for MobileState {
    fn default() -> Self {
        Self {
            // Launch on {Stage, Timeline}.
            window_top: 2,
            window_count: 2,
            weights: [1.0, 1.0, 1.0],
            show_instruments: false,
            inspector_frac: 0.45,
            inspector_width_frac: 0.4,
            was_landscape: false,
            inspector_visible: false,
            inspector_anchor_y: 0.0,
            inspector_dismissed: false,
            inspector_sel_sig: 0,
            inspector_dismissing_press: false,
            tool_settings_open: false,
            omni_open: false,
            omni_grid_open: false,
            omni_create_open: false,
            overflow_open: false,
            palette_open: false,
            palette_query: String::new(),
            drag: None,
            drag_landing: None,
            layout_history: Vec::new(),
            anim: None,
        }
    }
}

impl StackLayout {
    fn from_saved(saved: &MobileLayout) -> Option<Self> {
        let count = saved.panes.len();
        let top = STACK.iter().position(|pane| Some(pane.id()) == saved.panes.first().map(String::as_str))?;
        let in_order = STACK.get(top..top + count)?.iter().zip(&saved.panes).all(|(pane, id)| pane.id() == id);
        if count > 3 || !in_order {
            return None;
        }
        let mut weights = [1.0; 3];
        if saved.weights.len() == count && saved.weights.iter().all(|w| w.is_finite() && *w > 0.0) {
            weights[..count].copy_from_slice(&saved.weights);
        }
        Some(Self { top, count, weights, show_instruments: saved.show_instruments })
    }
}

impl MobileState {
    /// Show these panes, for a project that was just opened, with nothing over them
    pub fn set_panes(&mut self, layout: StackLayout) {
        *self = Self {
            window_top: layout.top,
            window_count: layout.count,
            weights: layout.weights,
            show_instruments: layout.show_instruments,
            inspector_frac: self.inspector_frac,
            inspector_width_frac: self.inspector_width_frac,
            was_landscape: self.was_landscape,
            ..Self::default()
        };
    }

    /// Show the panes from when the project was last saved on mobile, or else those for its focus
    pub fn open_panes(&mut self, saved: Option<&MobileLayout>, focus: usize) {
        self.set_panes(saved.and_then(StackLayout::from_saved).unwrap_or_else(|| intent::starting_panes(focus)));
    }

    pub fn to_saved(&self, active_layer: Option<uuid::Uuid>) -> MobileLayout {
        MobileLayout {
            panes: STACK[self.window_top..self.window_top + self.window_count].iter().map(|pane| pane.id().to_string()).collect(),
            weights: self.weights[..self.window_count].to_vec(),
            show_instruments: self.show_instruments,
            active_layer,
        }
    }
}


fn wallpaper_id() -> egui::Id {
    egui::Id::new("mobile-wallpaper")
}

/// A picture to show behind the panes instead of the plain background colour, with an optional
/// pattern drawn over it pixel for pixel: Sailfish's ambience. None for the plain colour.
#[derive(Clone)]
pub struct Wallpaper {
    pub picture: egui::TextureHandle,
    /// A small tile repeated across the screen at one texel per physical pixel
    pub pattern: Option<egui::TextureHandle>,
}

#[cfg_attr(not(sailfish), allow(dead_code))]
pub fn set_wallpaper(ctx: &egui::Context, wallpaper: Option<Wallpaper>) {
    ctx.data_mut(|data| match wallpaper {
        Some(wallpaper) => data.insert_temp(wallpaper_id(), wallpaper),
        None => data.remove::<Wallpaper>(wallpaper_id()),
    });
}

/// The fill of a card or row button: on a wallpaper, a faint tint of the highlight colour as in
/// Silica, stronger while pressed (not hovered: a touchscreen's hover stays where the finger
/// lifted); otherwise the panel colour, lighter while hovered
pub(crate) fn card_fill(ctx: &egui::Context, pal: &Palette, resp: &egui::Response) -> egui::Color32 {
    let wallpaper = has_wallpaper(ctx);
    let lit = if wallpaper { resp.is_pointer_button_down_on() } else { resp.hovered() };
    match (wallpaper, lit) {
        (true, false) => pal.accent.gamma_multiply(0.1),
        (true, true) => pal.accent.gamma_multiply(0.3),
        (false, false) => pal.surface,
        (false, true) => pal.surface_alt,
    }
}

/// Show a modal dialog. Over a wallpaper (Sailfish), as a native dialog: a page on the wallpaper
/// filling the screen, not a card over a dimmed app.
pub fn show_modal<T>(ctx: &egui::Context, modal: egui::Modal, add: impl FnOnce(&mut egui::Ui) -> T) -> egui::ModalResponse<T> {
    if !has_wallpaper(ctx) {
        return modal.show(ctx, add);
    }
    modal
        .backdrop_color(egui::Color32::TRANSPARENT)
        .frame(egui::Frame::NONE.inner_margin(16.0))
        .show(ctx, |ui| {
            let screen = ctx.viewport_rect();
            paint_wallpaper(&ui.painter().with_clip_rect(screen), screen);
            add(ui)
        })
}

/// Whether a wallpaper is behind the phone layout
pub(crate) fn has_wallpaper(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<Wallpaper>(wallpaper_id()).is_some())
}

/// The fill of the header bands (top bar, pane headers, the stack's footer): none when there's
/// a wallpaper, which shows through them as a native app's background does
pub(crate) fn chrome_fill(ctx: &egui::Context, pal: &Palette) -> egui::Color32 {
    if has_wallpaper(ctx) {
        egui::Color32::TRANSPARENT
    } else {
        pal.header
    }
}

/// Fill the whole screen, including behind the status bar, home indicator and keyboard, which
/// panels leave out. Panes cover most of it; the header bands show the wallpaper, if any.
fn paint_background(ctx: &egui::Context, pal: &Palette) {
    let screen = ctx.viewport_rect();
    let painter = ctx.layer_painter(egui::LayerId::background()).with_clip_rect(screen);
    if !paint_wallpaper(&painter, screen) {
        painter.rect_filled(screen, 0.0, pal.bg);
    }
}

/// Draw the wallpaper over `rect` as it is behind the whole screen, if there is one
pub(crate) fn paint_wallpaper(painter: &egui::Painter, rect: egui::Rect) -> bool {
    let ctx = painter.ctx();
    let Some(Wallpaper { picture, pattern }) = ctx.data(|data| data.get_temp::<Wallpaper>(wallpaper_id())) else {
        return false;
    };
    let painter = painter.with_clip_rect(painter.clip_rect().intersect(rect));
    let screen = ctx.viewport_rect();
    // Cover the screen, cropping the picture's longer side evenly
    let [w, h] = picture.size().map(|v| v.max(1) as f32);
    let (picture_aspect, screen_aspect) = (w / h, screen.width() / screen.height().max(1.0));
    let uv = if picture_aspect > screen_aspect {
        let keep = screen_aspect / picture_aspect;
        egui::Rect::from_min_max(egui::pos2((1.0 - keep) / 2.0, 0.0), egui::pos2((1.0 + keep) / 2.0, 1.0))
    } else {
        let keep = picture_aspect / screen_aspect;
        egui::Rect::from_min_max(egui::pos2(0.0, (1.0 - keep) / 2.0), egui::pos2(1.0, (1.0 + keep) / 2.0))
    };
    painter.image(picture.id(), screen, uv, egui::Color32::WHITE);
    if let Some(pattern) = pattern {
        // In physical pixels from the screen's corner, so each tile texel lands on one pixel
        let [w, h] = pattern.size().map(|v| v.max(1) as f32);
        let pixels = screen.size() * ctx.pixels_per_point();
        let uv = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(pixels.x / w, pixels.y / h));
        painter.image(pattern.id(), screen, uv, egui::Color32::WHITE);
    }
    true
}

/// Render the whole mobile shell into `available_rect`.
pub fn render_mobile_shell(
    ui: &mut egui::Ui,
    available_rect: egui::Rect,
    rc: &mut RenderContext,
    state: &mut MobileState,
) {
    let pal = Palette::from_theme(rc.shared.theme, ui.ctx());

    // Orientation (aspect-based; rotation = a resize). Published to panes before anything renders.
    let landscape = available_rect.width() > available_rect.height();
    rc.shared.is_portrait = !landscape;
    // Rotating while 3 panes are open drops to 2 (landscape caps the stack at 2).
    if landscape && state.window_count > 2 {
        state.window_count = 2;
        state.window_top = state.window_top.min(STACK.len().saturating_sub(2));
    }
    // On an orientation change, the cached inspector tap-anchor is in the old layout's coordinate
    // space; drop it to a non-covering default so the portrait reflow doesn't mis-decide until the
    // next tap re-anchors.
    if landscape != state.was_landscape {
        state.was_landscape = landscape;
        state.inspector_anchor_y = available_rect.top();
    }

    // Background (device color; bands paint over most of it).
    paint_background(ui.ctx(), &pal);

    // In landscape the keyboard leaves so little room that the playback bar and the stack's footer would take
    // all of it, so leave them out
    let compact = landscape && crate::system::keyboard_open();

    // In landscape the top bar is folded into the top pane header (no separate band), reclaiming its
    // height for the stack.
    let topbar_h = if landscape { 0.0 } else { TOPBAR_H };
    let topbar_rect = egui::Rect::from_min_max(
        available_rect.min,
        egui::pos2(available_rect.right(), available_rect.top() + topbar_h),
    );
    let transport_rect = egui::Rect::from_min_max(
        egui::pos2(available_rect.left(), available_rect.bottom() - if compact { 0.0 } else { TRANSPORT_H }),
        available_rect.max,
    );
    // Region between the top bar and the transport, shared between the stack and (when something is
    // selected) the inspector sheet that rises above the transport.
    let region = egui::Rect::from_min_max(
        egui::pos2(available_rect.left(), topbar_rect.bottom()),
        egui::pos2(available_rect.right(), transport_rect.top()),
    );
    // The inspector sheet appears on pointer *release* (a tap), not on press — so press+drag on the
    // canvas isn't interrupted by the sheet popping up. Track visibility: hide when nothing's
    // selected; show once the pointer is up with a selection; keep it shown while it's being
    // interacted with (pointer down but still selected).
    let active = inspector::is_active(&rc.shared);
    let any_down = ui.input(|i| i.pointer.any_down());
    let sel_sig = inspector::selection_sig(&rc.shared);
    if sel_sig != state.inspector_sel_sig {
        // Selection changed → a fresh thing to inspect; clear any prior manual dismissal.
        state.inspector_dismissed = false;
        state.inspector_sel_sig = sel_sig;
    }
    // Bars, buttons and keys that never select anything, so tapping them neither hides nor reopens it
    let ignored = inspector::take_ignored_taps(ui.ctx());
    let off_canvas = |p: egui::Pos2, inspector: Option<egui::Rect>| {
        transport_rect.contains(p)
            || topbar_rect.contains(p)
            || omni::buttons_rect(omni::area(region, inspector, landscape)).contains(p)
            || ignored.iter().any(|rect| rect.contains(p))
    };
    // A later tap reopens a dismissed inspector while something is still selected, such as a tap on
    // the selected clip itself, which doesn't change the selection
    if ui.input(|i| i.pointer.any_released()) {
        let tapped = ui.input(|i| i.pointer.primary_clicked().then(|| i.pointer.interact_pos()).flatten());
        if !std::mem::take(&mut state.inspector_dismissing_press) && tapped.is_some_and(|p| !off_canvas(p, None)) {
            state.inspector_dismissed = false;
        }
    }
    if !active {
        state.inspector_visible = false;
        state.inspector_dismissed = false;
    } else if !state.inspector_dismissed && !any_down {
        if !state.inspector_visible {
            // Just opened (tap released): anchor to the release position for the reflow test below.
            state.inspector_anchor_y = ui
                .input(|i| i.pointer.interact_pos())
                .map(|p| p.y)
                .unwrap_or(region.bottom());
        }
        state.inspector_visible = true;
    }
    // Close it to choose a source point on the stage, or to see the result
    state.tool_settings_open &= stage_visible(state)
        && crate::panes::infopanel::has_tool_settings(&rc.shared)
        && rc.shared.raster_settings.source_pick == crate::tools::SourcePick::Off
        && rc.shared.raster_settings.tool_request.is_none();
    let mut inspector_shown = state.inspector_visible && !state.tool_settings_open;

    // Inspector geometry: a bottom sheet in portrait, a right-side vertical column in landscape.
    // Clamp defensively: on a very small region the desired minimum can exceed the available space,
    // and `f32::clamp` panics if `min > max`, so keep `min <= max`.
    let inspector_rect = if landscape {
        let lo = 180.0_f32.min(region.width());
        let hi = (region.width() - 140.0).max(lo);
        let w = (region.width() * state.inspector_width_frac).clamp(lo, hi);
        egui::Rect::from_min_max(egui::pos2(region.right() - w, region.top()), region.max)
    } else {
        let lo = 120.0_f32.min(region.height());
        let hi = (region.height() - 60.0).max(lo);
        let h = (region.height() * state.inspector_frac).clamp(lo, hi);
        egui::Rect::from_min_max(egui::pos2(region.left(), region.bottom() - h), region.max)
    };

    // Tapping outside the inspector (but not on the transport or top bar) dismisses (hides) it. We only hide —
    // NOT clear the selection — so actions dispatched from overlays (context menu, "+New" grid) still
    // see the selection. It stays dismissed until the selection changes (sig above).
    if inspector_shown || state.tool_settings_open {
        let pressed = ui.input(|i| i.pointer.primary_pressed().then(|| i.pointer.press_origin()).flatten());
        let dismiss = pressed.is_some_and(|p| {
            // Its menus and color pickers can reach outside it
            let in_popup = ui.ctx().layer_id_at(p).is_some_and(|layer| layer != ui.layer_id());
            !inspector_rect.contains(p) && !off_canvas(p, Some(inspector_rect)) && !in_popup
        });
        if dismiss {
            state.inspector_dismissing_press = true;
            state.inspector_visible = false;
            state.inspector_dismissed = active;
            state.tool_settings_open = false;
            inspector_shown = false;
        }
    }

    // Reflow: shrink the stack to make room for the inspector. Landscape always carves horizontally
    // (side-by-side); portrait only carves when the tapped thing sits below the sheet (else overlay).
    // Restoring on dismiss is automatic — reflow only changes the render rect.
    let stack_rect = if !inspector_shown {
        region
    } else if landscape {
        egui::Rect::from_min_max(region.min, egui::pos2(inspector_rect.left(), region.bottom()))
    } else if state.inspector_anchor_y > inspector_rect.top() {
        egui::Rect::from_min_max(region.min, egui::pos2(region.right(), inspector_rect.top()))
    } else {
        region
    };

    // Decide whether the instrument pane (PianoRoll = STACK index 4) reveals the roll, from the
    // *committed* (snapped) window weights — so the keyboard↔roll transition lands on a stack snap
    // rather than at an arbitrary mid-drag height. Roll shows once the pane is past the smallest snap.
    rc.shared.instrument_show_roll = {
        let shows_roll = |top: usize, count: usize, weights: &[f32; 3]| {
            let idx = 4usize.checked_sub(top).filter(|idx| *idx < count)?;
            let sum: f32 = weights[..count].iter().map(|w| w.max(0.0)).sum();
            let w = if sum > 0.0 { weights[idx].max(0.0) / sum } else { 0.0 };
            Some(w > 0.30) // 0.25 preset ⇒ keyboard only; 0.33/0.5/0.75 ⇒ keyboard + roll
        };
        shows_roll(state.window_top, state.window_count, &state.weights)
            // While it's sliding out, keep it as it was
            .or_else(|| state.anim.and_then(|a| shows_roll(a.from_top, a.from_count, &a.from_w)))
            .unwrap_or(true)
    };

    stack::render(ui, stack_rect, rc, state, &pal, !compact);

    if inspector_shown {
        inspector::render(ui, inspector_rect, region, rc, state, &pal, landscape);
    } else if state.tool_settings_open {
        inspector::render_tool_settings(ui, inspector_rect, region, rc, state, &pal, landscape);
    }

    // Transport floor: drawn last = always on top, the persistent spine.
    if !compact {
        transport::render(ui, transport_rect, &mut rc.shared, &pal);
    }

    // Omnibutton FAB (radial tool menu) — drawn above the stack region, on top of everything else.
    let sheet = (inspector_shown || state.tool_settings_open).then_some(inspector_rect);
    omni::render(ui, region, omni::area(region, sheet, landscape), rc, state, &pal);

    // Instrument-browser request from the music pane's header → show the Preset Browser fullscreen.
    if *rc.shared.open_instrument_browser {
        *rc.shared.open_instrument_browser = false;
        // Node/Instrument band (PresetBrowser when show_instruments)
        stack::slide_to(ui.ctx(), state, 5, 1);
        state.show_instruments = true;
    }

    // Top bar (filename + ⌕ palette + ⋯ commands). Its menus overlay the whole shell, so it's last.
    // Portrait: its own band at the top. Landscape: folded into the middle of the top pane header.
    if landscape {
        let hh = stack::header_height(false);
        let top_header = egui::Rect::from_min_max(
            egui::pos2(stack_rect.left(), region.top()),
            egui::pos2(stack_rect.right(), region.top() + hh),
        );
        topbar::render_inline(ui, top_header, sheet.map_or(f32::INFINITY, |sheet| sheet.left()), available_rect, rc, state, &pal);
    } else {
        topbar::render(ui, topbar_rect, available_rect, rc, state, &pal);
    }

    // Long-press context menu (populated by whichever pane was long-pressed). Persistent popup,
    // dispatched via pending_menu_actions.
    render_context_menu(ui, available_rect, rc);
}

/// Render the pane-populated long-press context menu (`shared.mobile_context_menu`) as a persistent
/// popup: it stays open until an item is chosen or the user taps outside it. Styled to match the
/// timeline's context menu (default themed popup frame + full-width, touch-height items).
fn render_context_menu(ui: &mut egui::Ui, available: egui::Rect, rc: &mut RenderContext) {
    let Some(menu) = rc.shared.mobile_context_menu.clone() else {
        return;
    };
    // Keep the popup on screen (rough clamp against its estimated size).
    let est = egui::vec2(200.0, menu.items.len() as f32 * ui.spacing().interact_size.y + 16.0);
    let pos = egui::pos2(
        menu.pos.x.min(available.right() - est.x - 8.0).max(available.left() + 8.0),
        menu.pos.y.min(available.bottom() - est.y - 8.0).max(available.top() + 8.0),
    );

    let mut chosen: Option<crate::menu::MenuAction> = None;
    let area = egui::Area::new(ui.id().with("mobile_ctx_menu"))
        .order(egui::Order::Foreground)
        .fixed_pos(pos)
        .interactable(true)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_min_width(180.0);
                for (label, action) in &menu.items {
                    let w = ui.available_width();
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(w, ui.spacing().interact_size.y), egui::Sense::click());
                    if ui.is_rect_visible(rect) {
                        if resp.hovered() {
                            ui.painter().rect_filled(rect, 2.0, ui.visuals().widgets.hovered.bg_fill);
                        }
                        let tc = if resp.hovered() {
                            ui.visuals().widgets.hovered.text_color()
                        } else {
                            ui.visuals().widgets.inactive.text_color()
                        };
                        ui.painter().text(
                            rect.min + egui::vec2(10.0, (rect.height() - 14.0) / 2.0),
                            egui::Align2::LEFT_TOP,
                            label,
                            egui::FontId::proportional(14.0),
                            tc,
                        );
                    }
                    if resp.clicked() {
                        chosen = Some(*action);
                    }
                }
            });
        });

    // Dismiss on item choice or a primary click outside the popup. (The secondary click that opened
    // it won't dismiss, so there's no just-opened race.)
    let primary_click = ui.input(|i| i.pointer.button_clicked(egui::PointerButton::Primary));
    let dismiss = chosen.is_some() || (primary_click && !area.response.contains_pointer());
    if let Some(action) = chosen {
        rc.shared.pending_menu_actions.push(action);
    }
    if dismiss {
        *rc.shared.mobile_context_menu = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panes(state: &MobileState) -> (usize, usize, [f32; 3], bool) {
        (state.window_top, state.window_count, state.weights, state.show_instruments)
    }

    #[test]
    fn panes_come_back_as_saved() {
        let mut state = MobileState::default();
        state.set_panes(StackLayout { top: 4, count: 2, weights: [0.5, 1.5, 1.0], show_instruments: true });
        let json = serde_json::to_string(&state.to_saved(None)).unwrap();
        let mut opened = MobileState { overflow_open: true, ..Default::default() };
        opened.open_panes(Some(&serde_json::from_str(&json).unwrap()), 0);
        assert_eq!(panes(&opened), panes(&state));
        assert!(!opened.overflow_open);
    }

    #[test]
    fn unusable_saved_panes_fall_back_to_the_focus() {
        let saved = |panes: &[&str]| MobileLayout {
            panes: panes.iter().map(|pane| pane.to_string()).collect(),
            weights: vec![0.0],
            show_instruments: false,
            active_layer: None,
        };
        let music = (3, 2, [0.4, 1.6, 1.0], false);
        for panes_saved in [&[][..], &["unknown"], &["stage", "nodes"], &["script", "stage"], &["outliner", "assets", "stage", "timeline"]] {
            let mut state = MobileState::default();
            state.open_panes(Some(&saved(panes_saved)), 2);
            assert_eq!(panes(&state), music, "{panes_saved:?}");
        }
        let mut state = MobileState::default();
        state.open_panes(None, 2);
        assert_eq!(panes(&state), music);
        // Only its heights are wrong
        state.open_panes(Some(&saved(&["stage"])), 2);
        assert_eq!(panes(&state), (2, 1, [1.0; 3], false));
    }
}
