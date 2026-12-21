//! Omnibutton — a floating action button whose radial holds the active layer's drawing tools plus
//! a "+New" petal (create layers / import / clip ops) and, when there are extra tools, a "⋯ more"
//! petal that opens a full-tools grid. Tools drive `shared.selected_tool`; create actions dispatch
//! `MenuAction`s. The radial fans up and to the left, away from the thumb. While the node
//! editor is showing, "+" asks it to offer nodes instead (`SharedPaneState::mobile_add`).

use eframe::egui;
use lightningbeam_core::layer::{AnyLayer, LayerType};
use lightningbeam_core::selection::FocusSelection;
use lightningbeam_core::tool::Tool;

use super::{icons, MobileState, Palette};
use crate::menu::MenuAction;
use crate::panes::MobileAdd;
use crate::RenderContext;

const FAB_R: f32 = 26.0;
const IR: f32 = 20.0;
/// The tool settings button, a pill
const SETTINGS_SIZE: egui::Vec2 = egui::vec2(76.0, 42.0);
const PRIMARY: [Tool; 14] = [
    Tool::Select,
    Tool::Draw,
    Tool::Transform,
    Tool::Rectangle,
    Tool::Ellipse,
    Tool::Line,
    Tool::Polygon,
    Tool::PaintBucket,
    Tool::Gradient,
    Tool::Eyedropper,
    Tool::Text,
    Tool::Erase,
    Tool::BezierEdit,
    Tool::Split,
];
const RING_CAP: usize = 10;

#[derive(Clone, Copy)]
enum Special {
    More,
    New,
}

fn tool_icon(t: Tool) -> &'static str {
    match t {
        Tool::Select | Tool::RegionSelect => icons::MOUSE_POINTER_2,
        Tool::SelectLasso => icons::LASSO_SELECT,
        Tool::Draw | Tool::Pencil | Tool::Pen => icons::PENCIL,
        Tool::Transform => icons::VECTOR_SQUARE,
        Tool::Rectangle => icons::SQUARE,
        Tool::Ellipse => icons::CIRCLE,
        Tool::Line => icons::MINUS,
        Tool::Polygon => icons::HEXAGON,
        Tool::PaintBucket => icons::PAINT_BUCKET,
        Tool::Gradient => icons::BLEND,
        Tool::Eyedropper => icons::PIPETTE,
        Tool::Text => icons::TYPE,
        Tool::Erase => icons::ERASER,
        Tool::BezierEdit => icons::PEN_TOOL,
        Tool::MagicWand | Tool::QuickSelect => icons::WAND_SPARKLES,
        Tool::Split => icons::SCISSORS,
        _ => icons::tool_glyph(t).unwrap_or(icons::BRUSH),
    }
}

fn active_layer_type(rc: &RenderContext) -> Option<LayerType> {
    rc.shared
        .active_layer_id
        .and_then(|id| rc.shared.action_executor.document().get_layer(&id))
        .map(|layer| match layer {
            AnyLayer::Vector(_) => LayerType::Vector,
            AnyLayer::Audio(_) => LayerType::Audio,
            AnyLayer::Video(_) => LayerType::Video,
            AnyLayer::Effect(_) => LayerType::Effect,
            AnyLayer::Group(_) => LayerType::Group,
            AnyLayer::Raster(_) => LayerType::Raster,
            AnyLayer::Text(_) => LayerType::Text,
        })
}

/// The create-menu items: (label, icon, action, enabled). Split/Duplicate need a selected clip.
fn create_items(rc: &RenderContext) -> Vec<(&'static str, &'static str, MenuAction, bool)> {
    let clip_sel = matches!(&*rc.shared.focus, FocusSelection::ClipInstances(ids) if !ids.is_empty());
    vec![
        ("Vector", icons::PEN_TOOL, MenuAction::AddLayer, true),
        ("Audio", icons::AUDIO_WAVEFORM, MenuAction::AddAudioTrack, true),
        ("MIDI", icons::PIANO, MenuAction::AddMidiTrack, true),
        ("Raster", icons::BRUSH, MenuAction::AddRasterLayer, true),
        ("Video", icons::CLAPPERBOARD, MenuAction::AddVideoLayer, true),
        ("Group", icons::FOLDER, MenuAction::Group, true),
        ("Import", icons::FILE_PLUS, MenuAction::Import, true),
        ("Split", icons::SCISSORS, MenuAction::SplitClip, clip_sel),
        ("Duplicate", icons::COPY, MenuAction::DuplicateClip, clip_sel),
    ]
}

fn close_all(state: &mut MobileState) {
    state.omni_open = false;
    state.omni_grid_open = false;
    state.omni_create_open = false;
}

/// The part of `region` that `sheet` leaves for the buttons
pub fn area(region: egui::Rect, sheet: Option<egui::Rect>, landscape: bool) -> egui::Rect {
    match sheet {
        Some(sheet) if landscape => egui::Rect::from_min_max(region.min, egui::pos2(sheet.left(), region.bottom())),
        Some(sheet) => egui::Rect::from_min_max(region.min, egui::pos2(region.right(), sheet.top())),
        None => region,
    }
}

fn fab_center(area: egui::Rect) -> egui::Pos2 {
    area.max - egui::Vec2::splat(18.0 + FAB_R)
}

fn settings_rect(area: egui::Rect) -> egui::Rect {
    let fab = egui::Rect::from_center_size(fab_center(area), egui::Vec2::splat(FAB_R * 2.0));
    // Next to the omnibutton if there's little height, as in landscape. Otherwise above it, with the right
    // edges in line.
    let right_bottom = if area.height() < 260.0 {
        egui::pos2(fab.left() - 14.0, fab.center().y + SETTINGS_SIZE.y / 2.0)
    } else {
        egui::pos2(fab.right(), fab.top() - 14.0)
    };
    egui::Rect::from_min_max(right_bottom - SETTINGS_SIZE, right_bottom)
}

/// Where the omnibutton and the tool settings button are
pub fn buttons_rect(area: egui::Rect) -> egui::Rect {
    egui::Rect::from_center_size(fab_center(area), egui::Vec2::splat(FAB_R * 2.0))
        .union(settings_rect(area))
}

/// `area` is what's left of `region` next to a sheet, if one is open
pub fn render(ui: &mut egui::Ui, region: egui::Rect, area: egui::Rect, rc: &mut RenderContext, state: &mut MobileState, pal: &Palette) {
    let ctx_tools: Vec<Tool> = Tool::for_layer_type(active_layer_type(rc)).to_vec();
    let primary: Vec<Tool> = PRIMARY
        .iter()
        .copied()
        .filter(|t| ctx_tools.contains(t))
        .take(RING_CAP)
        .collect();
    let has_more = ctx_tools.len() > primary.len();

    // Tools are only relevant when the Stage is on screen. Off-Stage the omnibutton is purely a
    // "+New" create button.
    let stage_visible = super::stage_visible(state);
    if !stage_visible {
        state.omni_open = false; // no tool radial off-Stage
    }

    // With the node editor showing a track's graph, "+" adds nodes to it. The editor has its own list
    let nodes_slot = super::STACK.iter().position(|p| *p == super::StackPane::NodeInstrument).unwrap_or(5);
    let adds_nodes = !state.show_instruments
        && (state.window_top..state.window_top + state.window_count).contains(&nodes_slot)
        && rc.shared.active_layer_id.is_some_and(|id| rc.shared.layer_to_track_map.contains_key(&id));
    if *rc.shared.mobile_add == Some(MobileAdd::Other) {
        *rc.shared.mobile_add = None;
        state.omni_create_open = true;
    }

    // Choosing a preset, there's nothing to add, and the button would cover the presets' own buttons
    let only_presets = state.show_instruments && state.window_count == 1 && state.window_top == nodes_slot;
    if only_presets && !state.omni_create_open {
        close_all(state);
        return;
    }

    let fab_center = fab_center(area);

    if state.omni_grid_open {
        // Full-tools grid.
        let cells: Vec<Cell> = ctx_tools
            .iter()
            .map(|t| Cell {
                icon: tool_icon(*t),
                label: t.display_name(),
                selected: *rc.shared.selected_tool == *t,
                enabled: true,
            })
            .collect();
        let (close, clicked) = draw_grid(ui, region, "Tools", &cells, pal);
        if let Some(i) = clicked {
            *rc.shared.selected_tool = ctx_tools[i];
            close_all(state);
        } else if close {
            close_all(state);
        }
    } else if state.omni_create_open {
        // Create grid.
        let items = create_items(rc);
        let mut cells: Vec<Cell> = items
            .iter()
            .map(|it| Cell {
                icon: it.1,
                label: it.0,
                selected: false,
                enabled: it.3,
            })
            .collect();
        if adds_nodes {
            cells.push(Cell { icon: icons::VECTOR_SQUARE, label: "Node", selected: false, enabled: true });
        }
        let (close, clicked) = draw_grid(ui, region, "New", &cells, pal);
        if let Some(i) = clicked {
            match items.get(i) {
                Some(item) => rc.shared.pending_menu_actions.push(item.2),
                None => *rc.shared.mobile_add = Some(MobileAdd::Node),
            }
            close_all(state);
        } else if close {
            close_all(state);
        }
    } else if state.omni_open {
        // Radial: scrim, then tool petals + special petals (more / new).
        // (it senses drags too, or egui would give them to the stage behind it)
        let scrim = ui.interact(region, ui.id().with("mobile_omni_scrim"), egui::Sense::click_and_drag());
        ui.painter().rect_filled(region, 0.0, pal.scrim);
        if scrim.clicked() {
            state.omni_open = false;
        }

        let mut specials: Vec<Special> = Vec::new();
        if has_more {
            specials.push(Special::More);
        }
        specials.push(Special::New);
        let n = primary.len() + specials.len();

        for k in 0..n {
            let frac = if n > 1 { k as f32 / (n as f32 - 1.0) } else { 0.5 };
            let deg = 74.0 + frac * 126.0; // 74°..200°, up and to the left
            let a = deg.to_radians();
            let radius = if k % 2 == 0 { 114.0 } else { 170.0 };
            let c = fab_center + egui::vec2(radius * a.cos(), -radius * a.sin());
            let rect = egui::Rect::from_center_size(c, egui::vec2(IR * 2.0, IR * 2.0));

            if k < primary.len() {
                let t = primary[k];
                let resp = ui.interact(rect, ui.id().with(("mobile_omni_tool", k)), egui::Sense::click());
                let selected = *rc.shared.selected_tool == t;
                petal(ui, c, if selected { pal.accent } else { petal_bg(&resp, pal) }, tool_icon(t), if selected { pal.on_accent } else { pal.text }, pal);
                if resp.clicked() {
                    *rc.shared.selected_tool = t;
                    state.omni_open = false;
                }
            } else {
                match specials[k - primary.len()] {
                    Special::More => {
                        let resp = ui.interact(rect, ui.id().with("mobile_omni_more"), egui::Sense::click());
                        petal(ui, c, petal_bg(&resp, pal), icons::MENU, pal.text, pal);
                        if resp.clicked() {
                            state.omni_grid_open = true;
                        }
                    }
                    Special::New => {
                        let resp = ui.interact(rect, ui.id().with("mobile_omni_new"), egui::Sense::click());
                        petal(ui, c, pal.accent, icons::PLUS, pal.on_accent, pal);
                        if resp.hovered() {
                            ui.painter().circle_stroke(c, IR, egui::Stroke::new(1.5, pal.text));
                        }
                        if resp.clicked() {
                            state.omni_create_open = true;
                        }
                    }
                }
            }
        }
    }

    let open = state.omni_open || state.omni_grid_open || state.omni_create_open;
    if stage_visible && !open && crate::panes::infopanel::has_tool_settings(&rc.shared) {
        settings_button(ui, settings_rect(area), rc, state, pal);
    }

    // The FAB itself (on top). Closed → current tool icon; open → ✕.
    let fab_rect = egui::Rect::from_center_size(fab_center, egui::vec2(FAB_R * 2.0, FAB_R * 2.0));
    let fresp = ui.interact(fab_rect, ui.id().with("mobile_omni_fab"), egui::Sense::click_and_drag());
    ui.painter().circle_filled(fab_center, FAB_R, pal.accent);
    let glyph = if open {
        icons::X
    } else if stage_visible {
        tool_icon(*rc.shared.selected_tool)
    } else {
        icons::PLUS // off-Stage: a create button
    };
    ui.painter()
        .text(fab_center, egui::Align2::CENTER_CENTER, glyph, icons::font(22.0), pal.on_accent);
    if fresp.clicked() {
        state.tool_settings_open = false;
        state.inspector_dismissed |= state.inspector_visible;
        state.inspector_visible = false;
        if open {
            close_all(state);
        } else if stage_visible {
            state.omni_open = true;
        } else if adds_nodes {
            *rc.shared.mobile_add = Some(MobileAdd::Node);
        } else {
            state.omni_create_open = true;
        }
    }
}

/// Opens the tool's settings. Shows the colors it draws with.
fn settings_button(ui: &mut egui::Ui, rect: egui::Rect, rc: &RenderContext, state: &mut MobileState, pal: &Palette) {
    // (senses drags too, or the stage behind it would get them)
    let resp = ui.interact(rect, ui.id().with("mobile_tool_settings"), egui::Sense::click_and_drag());
    let (bg, fg) = if state.tool_settings_open { (pal.accent, pal.on_accent) } else { (petal_bg(&resp, pal), pal.text) };
    let radius = rect.height() / 2.0;
    ui.painter().rect_filled(rect, radius, bg);
    ui.painter().rect_stroke(rect, radius, egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
    let mut icon_at = rect.center();
    if crate::panes::infopanel::tool_has_colors(&rc.shared) {
        icon_at.x = rect.left() + 22.0;
        // Fill behind stroke, overlapping diagonally
        let center = egui::pos2(rect.right() - 26.0, rect.center().y);
        for (offset, color) in [(4.5, *rc.shared.fill_color), (-4.5, *rc.shared.stroke_color)] {
            let swatch = egui::Rect::from_center_size(center + egui::Vec2::splat(offset), egui::Vec2::splat(17.0));
            ui.painter().rect_filled(swatch, 3.0, pal.text);
            ui.painter().rect_filled(swatch.shrink(1.5), 2.0, color.to_opaque());
        }
    }
    ui.painter().text(icon_at, egui::Align2::CENTER_CENTER, icons::SLIDERS, icons::font(20.0), fg);
    if resp.clicked() {
        state.tool_settings_open = !state.tool_settings_open;
    }
}

fn petal_bg(resp: &egui::Response, pal: &Palette) -> egui::Color32 {
    if resp.hovered() {
        pal.line
    } else {
        pal.surface_alt
    }
}

fn petal(ui: &egui::Ui, c: egui::Pos2, bg: egui::Color32, glyph: &str, fg: egui::Color32, pal: &Palette) {
    ui.painter().circle_filled(c, IR, bg);
    ui.painter().circle_stroke(c, IR, egui::Stroke::new(1.0, pal.line));
    ui.painter().text(c, egui::Align2::CENTER_CENTER, glyph, icons::font(18.0), fg);
}

struct Cell {
    icon: &'static str,
    label: &'static str,
    selected: bool,
    enabled: bool,
}

/// A modal grid sheet of icon+label cells. Returns (backdrop-tapped, Some(clicked-enabled-index)).
fn draw_grid(ui: &mut egui::Ui, region: egui::Rect, title: &str, cells: &[Cell], pal: &Palette) -> (bool, Option<usize>) {
    let scrim = ui.interact(region, ui.id().with(("mobile_omni_gridscrim", title)), egui::Sense::click_and_drag());
    ui.painter().rect_filled(region, 0.0, pal.scrim);

    let panel = region.shrink2(egui::vec2(16.0, 40.0));
    ui.painter().rect_filled(panel, 14.0, pal.surface);
    ui.painter().rect_stroke(panel, 14.0, egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
    ui.painter().text(
        egui::pos2(panel.left() + 16.0, panel.top() + 18.0),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::proportional(14.0),
        pal.text,
    );

    let cols = 4usize;
    let n = cells.len();
    let rows = n.div_ceil(cols).max(1);
    let grid = egui::Rect::from_min_max(
        egui::pos2(panel.left() + 10.0, panel.top() + 36.0),
        egui::pos2(panel.right() - 10.0, panel.bottom() - 10.0),
    );
    let cw = grid.width() / cols as f32;
    let chh = (grid.height() / rows as f32).min(96.0);
    let mut clicked = None;
    for (i, cell) in cells.iter().enumerate() {
        let col = (i % cols) as f32;
        let row = (i / cols) as f32;
        let r = egui::Rect::from_min_size(
            egui::pos2(grid.left() + col * cw, grid.top() + row * chh),
            egui::vec2(cw, chh),
        )
        .shrink(5.0);
        let resp = if cell.enabled {
            ui.interact(r, ui.id().with(("mobile_omni_cell", title, i)), egui::Sense::click())
        } else {
            ui.interact(r, ui.id().with(("mobile_omni_cell_off", title, i)), egui::Sense::hover())
        };
        let bg = if cell.selected {
            pal.accent
        } else if cell.enabled && resp.hovered() {
            pal.surface_alt
        } else {
            pal.surface
        };
        ui.painter().rect_filled(r, 10.0, bg);
        ui.painter().rect_stroke(r, 10.0, egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
        let fg = if cell.selected {
            pal.on_accent
        } else if cell.enabled {
            pal.text
        } else {
            pal.line
        };
        ui.painter().text(
            egui::pos2(r.center().x, r.top() + r.height() * 0.38),
            egui::Align2::CENTER_CENTER,
            cell.icon,
            icons::font(22.0),
            fg,
        );
        ui.painter().text(
            egui::pos2(r.center().x, r.bottom() - 12.0),
            egui::Align2::CENTER_CENTER,
            cell.label,
            egui::FontId::proportional(9.5),
            if cell.selected { pal.on_accent } else if cell.enabled { pal.text_dim } else { pal.line },
        );
        if cell.enabled && resp.clicked() {
            clicked = Some(i);
        }
    }
    (scrim.clicked() && clicked.is_none(), clicked)
}
