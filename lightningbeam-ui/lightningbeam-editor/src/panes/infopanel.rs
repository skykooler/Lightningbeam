/// Info Panel pane - displays and edits properties of selected objects
///
/// Shows context-sensitive property editors based on current focus:
/// - Tool options (when a tool is active)
/// - Layer properties (when layers are focused)
/// - Clip instance properties (when clip instances are focused)
/// - Shape properties (fill/stroke for selected geometry)
/// - Note info (when piano roll notes are focused)
/// - Node info (when node graph nodes are focused)
/// - Asset info (when asset library items are focused)
/// - Document settings (when nothing is focused)

use eframe::egui::{self, DragValue, Ui};
use lightningbeam_core::brush_settings::bundled_brushes;
use lightningbeam_core::actions::{SetDocumentPropertiesAction, SetShapePropertiesAction, SetFillPaintAction, SetImageFillAction};
use lightningbeam_core::gradient::ShapeGradient;
use lightningbeam_core::layer::{AnyLayer, LayerTrait};
use lightningbeam_core::selection::FocusSelection;
use lightningbeam_core::shape::ShapeColor;
use lightningbeam_core::tool::{SimplifyMode, Tool};
use super::{NodePath, PaneRenderer, SharedPaneState};
use super::gradient_editor::gradient_stop_editor;
use uuid::Uuid;

/// Info panel pane state
pub struct InfopanelPane {
    /// Whether the tool options section is expanded
    tool_section_open: bool,
    /// Whether the shape properties section is expanded
    shape_section_open: bool,
    /// Whether each tool's brush picker is expanded. The *selected* preset lives on the tool's
    /// `BrushSlot`, since it's part of the document-independent tool state, not panel chrome.
    brush_picker_expanded: std::collections::HashMap<crate::tools::BrushKind, bool>,
    /// Cached preview textures, one per preset (populated lazily).
    brush_preview_textures: Vec<egui::TextureHandle>,
    /// Selected stop index for gradient editor in shape section.
    selected_shape_gradient_stop: Option<usize>,
    /// Selected stop index for gradient editor in tool section (gradient tool).
    selected_tool_gradient_stop: Option<usize>,
    /// FPS value captured when a drag/focus-in starts (for single-undo-action on commit)
    fps_drag_start: Option<f64>,
    /// In-progress layer-name edit buffer, keyed by the layer being edited.
    layer_name_edit: Option<(Uuid, String)>,
    /// Layer opacity/volume captured when a slider drag starts (single-undo on commit).
    layer_opacity_drag_start: Option<f64>,
    layer_volume_drag_start: Option<f64>,
    /// Resize mode for the active raster layer's "to document size" action (scale vs canvas).
    raster_resize_mode: lightningbeam_core::raster_layer::RasterResizeMode,
    font_previews: FontPreviews,
}

impl InfopanelPane {
    pub fn new() -> Self {
        Self {
            tool_section_open: true,
            shape_section_open: true,
            brush_picker_expanded: std::collections::HashMap::new(),
            brush_preview_textures: Vec::new(),
            selected_shape_gradient_stop: None,
            selected_tool_gradient_stop: None,
            fps_drag_start: None,
            layer_name_edit: None,
            layer_opacity_drag_start: None,
            layer_volume_drag_start: None,
            raster_resize_mode: lightningbeam_core::raster_layer::RasterResizeMode::Scale,
            font_previews: FontPreviews::default(),
        }
    }
}

/// The font menu's previews. They're loaded as they come into view, on a thread of their own.
#[derive(Default)]
struct FontPreviews {
    /// By family and pixels per point. `None` until loaded, or if there's none.
    textures: std::collections::HashMap<(String, u32), Option<egui::TextureHandle>>,
    loader: Option<FontPreviewLoader>,
    waiting: usize,
    /// Whether it was in the last frame
    menu_open: bool,
}

struct FontPreviewLoader {
    requests: std::sync::mpsc::Sender<(String, u32, f32, u32)>,
    loaded: std::sync::mpsc::Receiver<((String, u32), Option<lightningbeam_core::fonts::FontPreview>)>,
}

impl FontPreviews {
    /// A menu entry for `family`, in its own font if that has been loaded
    fn row(&mut self, ui: &mut Ui, family: &str, selected: bool) -> egui::Response {
        self.menu_open = true;
        let scale = ui.ctx().pixels_per_point();
        let key = (family.to_string(), scale.to_bits());
        let height = ui.text_style_height(&egui::TextStyle::Button);
        if let Some(Some(texture)) = self.textures.get(&key) {
            let image = egui::Image::new(texture)
                .fit_to_exact_size(texture.size_vec2() / scale)
                .tint(ui.visuals().text_color())
                .alt_text(family);
            return ui.add(egui::Button::selectable(selected, image));
        }
        let row = ui.selectable_label(selected, family);
        if ui.is_rect_visible(row.rect) && !self.textures.contains_key(&key) {
            let font_size = egui::TextStyle::Button.resolve(ui.style()).size * scale;
            let request = (key.0.clone(), key.1, font_size, (height * scale).round() as u32);
            if self.loader.get_or_insert_with(|| Self::start(ui.ctx().clone())).requests.send(request).is_ok() {
                self.waiting += 1;
            }
            self.textures.insert(key, None);
        }
        row
    }

    fn start(ctx: egui::Context) -> FontPreviewLoader {
        let (requests, to_load) = std::sync::mpsc::channel::<(String, u32, f32, u32)>();
        let (done, loaded) = std::sync::mpsc::channel();
        let cache = directories::ProjectDirs::from("", "", "lightningbeam")
            .map_or_else(std::env::temp_dir, |dirs| dirs.cache_dir().to_path_buf())
            .join("font-previews");
        let _ = std::thread::Builder::new().name("font-previews".into()).spawn(move || {
            // Ends when the panel is closed
            for (family, scale, font_size, height) in to_load {
                let preview = lightningbeam_core::fonts::family_preview(&family, font_size, height, &cache);
                if done.send(((family, scale), preview)).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        FontPreviewLoader { requests, loaded }
    }

    fn receive(&mut self, ctx: &egui::Context) {
        let Some(loader) = &self.loader else { return };
        while let Ok((key, preview)) = loader.loaded.try_recv() {
            self.waiting -= 1;
            let texture = preview.map(|p| {
                let pixels = p.coverage.iter().map(|&c| egui::Color32::from_white_alpha(c)).collect();
                let image = egui::ColorImage::new([p.width as usize, p.height as usize], pixels);
                ctx.load_texture(format!("font preview {}", key.0), image, egui::TextureOptions::LINEAR)
            });
            self.textures.insert(key, texture);
        }
        // Finding the system's fonts takes the thread a while, so keep it until the menu is closed
        if !std::mem::take(&mut self.menu_open) && self.waiting == 0 {
            self.loader = None;
        }
    }
}

/// Aggregated info about the current DCEL selection
struct SelectionInfo {
    /// True if nothing is selected
    is_empty: bool,
    /// Number of selected DCEL elements (edges + faces)
    dcel_count: usize,
    /// Layer ID of selected elements (assumes single layer selection for now)
    layer_id: Option<Uuid>,

    // Shape property values (None = mixed)
    fill_color: Option<Option<ShapeColor>>,
    /// None = mixed across selection; Some(None) = no gradient; Some(Some(g)) = all same gradient
    fill_gradient: Option<Option<ShapeGradient>>,
    stroke_color: Option<Option<ShapeColor>>,
    stroke_width: Option<f64>,
}

impl Default for SelectionInfo {
    fn default() -> Self {
        Self {
            is_empty: true,
            dcel_count: 0,
            layer_id: None,
            fill_color: None,
            fill_gradient: None,
            stroke_color: None,
            stroke_width: None,
        }
    }
}

impl InfopanelPane {
    /// Gather info about the current DCEL selection
    fn gather_selection_info(&self, shared: &SharedPaneState) -> SelectionInfo {
        let mut info = SelectionInfo::default();

        let edge_count = shared.selection.selected_edges().len();
        let face_count = shared.selection.selected_fills().len();
        info.dcel_count = edge_count + face_count;
        info.is_empty = info.dcel_count == 0;

        if info.is_empty {
            return info;
        }

        let document = shared.action_executor.document();
        let active_layer_id = *shared.active_layer_id;

        if let Some(layer_id) = active_layer_id {
            info.layer_id = Some(layer_id);

            if let Some(layer) = document.get_layer(&layer_id) {
                if let AnyLayer::Vector(vector_layer) = layer {
                    if let Some(graph) = vector_layer.graph_at_time(*shared.playback_time) {
                        // Gather stroke properties from selected edges
                        let mut first_stroke_color: Option<Option<ShapeColor>> = None;
                        let mut first_stroke_width: Option<f64> = None;
                        let mut stroke_color_mixed = false;
                        let mut stroke_width_mixed = false;

                        for &eid in shared.selection.selected_edges() {
                            let edge = graph.edge(lightningbeam_core::vector_graph::EdgeId(eid.0));
                            let sc = edge.stroke_color;
                            let sw = edge.stroke_style.as_ref().map(|s| s.width);

                            match first_stroke_color {
                                None => first_stroke_color = Some(sc),
                                Some(prev) if prev != sc => stroke_color_mixed = true,
                                _ => {}
                            }
                            match (first_stroke_width, sw) {
                                (None, _) => first_stroke_width = sw,
                                (Some(prev), Some(cur)) if (prev - cur).abs() > 0.01 => stroke_width_mixed = true,
                                _ => {}
                            }
                        }

                        if !stroke_color_mixed {
                            info.stroke_color = first_stroke_color;
                        }
                        if !stroke_width_mixed {
                            info.stroke_width = first_stroke_width;
                        }

                        // Gather fill properties from selected faces
                        let mut first_fill_color: Option<Option<ShapeColor>> = None;
                        let mut fill_color_mixed = false;
                        let mut first_fill_gradient: Option<Option<ShapeGradient>> = None;
                        let mut fill_gradient_mixed = false;

                        for &fid in shared.selection.selected_fills() {
                            let fill = graph.fill(fid);
                            let fc = fill.color;
                            let fg = fill.gradient_fill.clone();

                            match first_fill_color {
                                None => first_fill_color = Some(fc),
                                Some(prev) if prev != fc => fill_color_mixed = true,
                                _ => {}
                            }
                            match &first_fill_gradient {
                                None => first_fill_gradient = Some(fg),
                                Some(prev) if *prev != fg => fill_gradient_mixed = true,
                                _ => {}
                            }
                        }

                        if !fill_color_mixed {
                            info.fill_color = first_fill_color;
                        }
                        if !fill_gradient_mixed {
                            info.fill_gradient = first_fill_gradient;
                        }
                    }
                }
            }
        }

        info
    }

    /// Render tool-specific options section
    fn render_tool_section(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState) {
        let Some(header_label) = tool_options_label(shared) else { return };
        egui::CollapsingHeader::new(header_label)
            .id_salt(("tool_options", path))
            .default_open(self.tool_section_open)
            .show(ui, |ui| {
                self.tool_section_open = true;
                ui.add_space(4.0);
                self.render_tool_options(ui, path, shared);
                ui.add_space(4.0);
            });
    }

    /// The mobile UI's tool settings: the colors, which are in the toolbar on desktop, and the tool's options
    pub fn render_tool_settings(&mut self, ui: &mut Ui, rect: egui::Rect, path: &NodePath, shared: &mut SharedPaneState) {
        let content_rect = rect.shrink2(egui::vec2(16.0, 4.0));
        let mut content_ui = ui.new_child(
            egui::UiBuilder::new().max_rect(content_rect).layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        egui::ScrollArea::vertical().id_salt(("tool_settings_scroll", path, *shared.selected_tool as usize)).show(&mut content_ui, |ui| {
            ui.set_min_width(content_rect.width() - ui.spacing().scroll.bar_width);
            // Leave room for a label before each slider and a value after it
            ui.spacing_mut().slider_width = (content_rect.width() - 190.0).clamp(80.0, 320.0);
            if tool_has_colors(shared) {
                let is_raster = active_is_raster(shared);
                ui.horizontal(|ui| {
                    for (label, id, color) in [
                        (if is_raster { "FG" } else { "Stroke" }, "stroke", &mut *shared.stroke_color),
                        (if is_raster { "BG" } else { "Fill" }, "fill", &mut *shared.fill_color),
                    ] {
                        ui.label(label);
                        let (swatch, _) = ui.allocate_exact_size(egui::vec2(52.0, 38.0), egui::Sense::hover());
                        crate::widgets::color_swatch::color_swatch(ui, ui.id().with(("tool_color", id)), swatch, color);
                        ui.add_space(8.0);
                    }
                    if ui.button("Swap").clicked() {
                        std::mem::swap(shared.stroke_color, shared.fill_color);
                    }
                });
            }
            if tool_options_label(shared).is_some() {
                self.render_tool_options(ui, path, shared);
            }
            if let Some(layer_id) = *shared.active_layer_id {
                self.render_text_layer_section(ui, path, shared, layer_id);
            }
            ui.add_space(8.0);
        });
    }

    fn render_tool_options(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState) {
        let tool = *shared.selected_tool;

        let active_is_raster = active_is_raster(shared);

        let raster_tool_def = active_is_raster.then(|| crate::tools::raster_tool_def(&tool)).flatten();
        let is_raster_paint_tool = raster_tool_def.is_some();

        let is_vector_tool = !active_is_raster && has_vector_options(tool);
        let is_raster_transform = is_raster_transform(shared);
        let is_raster_select = active_is_raster && matches!(tool, Tool::Select);

        if is_vector_tool {
            ui.checkbox(shared.snap_enabled, "Snap to Geometry");
            ui.add_space(2.0);
        }

        // Raster transform tool hint.
        if is_raster_transform {
            ui.label("Drag handles to move, scale, or rotate.");
            ui.add_space(4.0);
            if !shared.is_mobile {
                render_apply_buttons(ui, shared);
            }
            ui.add_space(4.0);
            return;
        }

        // Raster paint tool: tool-unique controls, then the shared brush controls
        // (library, color, size/strength/hardness/spacing) that every brush tool gets.
        if let Some(def) = raster_tool_def {
            def.render_ui(ui, shared.raster_settings);
            self.render_raster_tool_options(ui, shared, def);
        }

        match tool {
            Tool::Draw if !is_raster_paint_tool => {
                // Stroke width
                render_stroke_width_row(ui, shared);

                // Simplify mode
                ui.horizontal(|ui| {
                    ui.label("Simplify:");
                    egui::ComboBox::from_id_salt(("draw_simplify", path))
                        .selected_text(match shared.draw_simplify_mode {
                            SimplifyMode::Corners => "Corners",
                            SimplifyMode::Smooth => "Smooth",
                            SimplifyMode::Verbatim => "Verbatim",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                shared.draw_simplify_mode,
                                SimplifyMode::Corners,
                                "Corners",
                            );
                            ui.selectable_value(
                                shared.draw_simplify_mode,
                                SimplifyMode::Smooth,
                                "Smooth",
                            );
                            ui.selectable_value(
                                shared.draw_simplify_mode,
                                SimplifyMode::Verbatim,
                                "Verbatim",
                            );
                        });
                });

                // Fill shape toggle
                ui.checkbox(shared.fill_enabled, "Fill Shape");
            }

            Tool::Rectangle | Tool::Ellipse => {
                // Stroke width
                render_stroke_width_row(ui, shared);

                // Fill shape toggle
                ui.checkbox(shared.fill_enabled, "Fill Shape");
            }

            Tool::Eyedropper => {
                // Which swatch the sampled color lands in.
                render_color_slot_row(ui, &mut shared.raster_settings.eyedropper_use_fg);
            }

            Tool::PaintBucket => {
                render_color_slot_row(ui, &mut shared.raster_settings.fill_use_fg);

                if active_is_raster {
                    use crate::tools::FillThresholdMode;
                    ui.horizontal(|ui| {
                        ui.label("Threshold:");
                        ui.add(
                            egui::Slider::new(
                                &mut shared.raster_settings.fill_threshold,
                                0.0_f32..=255.0,
                            )
                            .step_by(1.0),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("Softness:");
                        ui.add(
                            egui::Slider::new(
                                &mut shared.raster_settings.fill_softness,
                                0.0_f32..=100.0,
                            )
                            .custom_formatter(|v, _| format!("{:.0}%", v)),
                        );
                    });
                    ui.horizontal(|ui| {
                        ui.label("Mode:");
                        ui.selectable_value(
                            &mut shared.raster_settings.fill_threshold_mode,
                            FillThresholdMode::Absolute,
                            "Absolute",
                        );
                        ui.selectable_value(
                            &mut shared.raster_settings.fill_threshold_mode,
                            FillThresholdMode::Relative,
                            "Relative",
                        );
                    });
                } else {
                    // Vector: gap tolerance
                    ui.horizontal(|ui| {
                        ui.label("Gap Tolerance:");
                        ui.add(
                            DragValue::new(shared.paint_bucket_gap_tolerance)
                                .speed(0.1)
                                .range(0.0..=50.0),
                        );
                    });
                }
            }

            Tool::Select if is_raster_select => {
                use crate::tools::SelectionShape;
                ui.horizontal(|ui| {
                    ui.label("Shape:");
                    ui.selectable_value(
                        &mut shared.raster_settings.select_shape,
                        SelectionShape::Rect,
                        "Rectangle",
                    );
                    ui.selectable_value(
                        &mut shared.raster_settings.select_shape,
                        SelectionShape::Ellipse,
                        "Ellipse",
                    );
                });
            }

            Tool::MagicWand => {
                use crate::tools::FillThresholdMode;
                ui.horizontal(|ui| {
                    ui.label("Threshold:");
                    ui.add(
                        egui::Slider::new(
                            &mut shared.raster_settings.wand_threshold,
                            0.0_f32..=255.0,
                        )
                        .step_by(1.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Mode:");
                    ui.selectable_value(
                        &mut shared.raster_settings.wand_mode,
                        FillThresholdMode::Absolute,
                        "Absolute",
                    );
                    ui.selectable_value(
                        &mut shared.raster_settings.wand_mode,
                        FillThresholdMode::Relative,
                        "Relative",
                    );
                });
                ui.checkbox(&mut shared.raster_settings.wand_contiguous, "Contiguous");
            }

            Tool::QuickSelect => {
                use crate::tools::FillThresholdMode;
                ui.horizontal(|ui| {
                    ui.label("Radius:");
                    let slider = ui.add(
                        egui::Slider::new(
                            &mut shared.raster_settings.quick_select_radius,
                            1.0_f32..=200.0,
                        )
                        .step_by(1.0),
                    );
if slider.dragged() {
    shared.raster_settings.size_preview = Some(shared.raster_settings.quick_select_radius);
}
                });
                ui.horizontal(|ui| {
                    ui.label("Threshold:");
                    ui.add(
                        egui::Slider::new(
                            &mut shared.raster_settings.wand_threshold,
                            0.0_f32..=255.0,
                        )
                        .step_by(1.0),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label("Mode:");
                    ui.selectable_value(
                        &mut shared.raster_settings.wand_mode,
                        FillThresholdMode::Absolute,
                        "Absolute",
                    );
                    ui.selectable_value(
                        &mut shared.raster_settings.wand_mode,
                        FillThresholdMode::Relative,
                        "Relative",
                    );
                });
            }

            Tool::Warp => {
                ui.horizontal(|ui| {
                    ui.label("Grid:");
                    let cols = shared.raster_settings.warp_grid_cols;
                    let rows = shared.raster_settings.warp_grid_rows;
                    for (label, c, r) in [("3×3", 3u32, 3u32), ("4×4", 4, 4), ("5×5", 5, 5), ("8×8", 8, 8)] {
                        let selected = cols == c && rows == r;
                        if ui.selectable_label(selected, label).clicked() {
                            shared.raster_settings.warp_grid_cols = c;
                            shared.raster_settings.warp_grid_rows = r;
                        }
                    }
                });
                if !shared.is_mobile {
                    render_apply_buttons(ui, shared);
                }
            }

            Tool::Liquify => {
                use crate::tools::LiquifyMode;
                ui.horizontal_wrapped(|ui| {
                    ui.label("Mode:");
                    for (label, mode) in [
                        ("Push",        LiquifyMode::Push),
                        ("Pucker",       LiquifyMode::Pucker),
                        ("Bloat",        LiquifyMode::Bloat),
                        ("Smooth",       LiquifyMode::Smooth),
                        ("Reconstruct",  LiquifyMode::Reconstruct),
                    ] {
                        let selected = shared.raster_settings.liquify_mode == mode;
                        if ui.selectable_label(selected, label).clicked() {
                            shared.raster_settings.liquify_mode = mode;
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Radius:");
                    let slider = ui.add(
                        egui::Slider::new(
                            &mut shared.raster_settings.liquify_radius,
                            5.0_f32..=500.0,
                        )
                        .step_by(1.0),
                    );
if slider.dragged() {
    shared.raster_settings.size_preview = Some(shared.raster_settings.liquify_radius);
}
                });
                ui.horizontal(|ui| {
                    ui.label("Strength:");
                    ui.add(
                        egui::Slider::new(
                            &mut shared.raster_settings.liquify_strength,
                            0.01_f32..=1.0,
                        )
                        .step_by(0.01),
                    );
                });
                if !shared.is_mobile {
                    render_apply_buttons(ui, shared);
                }
            }

            Tool::Polygon => {
                // Number of sides
                ui.horizontal(|ui| {
                    ui.label("Sides:");
                    let mut sides = *shared.polygon_sides as i32;
                    if ui.add(DragValue::new(&mut sides).range(3..=20)).changed() {
                        *shared.polygon_sides = sides.max(3) as u32;
                    }
                });

                // Stroke width
                render_stroke_width_row(ui, shared);

                // Fill shape toggle
                ui.checkbox(shared.fill_enabled, "Fill Shape");
            }

            Tool::Line => {
                // Stroke width
                render_stroke_width_row(ui, shared);
            }

            Tool::RegionSelect => {
                use lightningbeam_core::tool::RegionSelectMode;
                ui.horizontal(|ui| {
                    ui.label("Mode:");
                    if ui.selectable_label(
                        *shared.region_select_mode == RegionSelectMode::Rectangle,
                        "Rectangle",
                    ).clicked() {
                        *shared.region_select_mode = RegionSelectMode::Rectangle;
                    }
                    if ui.selectable_label(
                        *shared.region_select_mode == RegionSelectMode::Lasso,
                        "Lasso",
                    ).clicked() {
                        *shared.region_select_mode = RegionSelectMode::Lasso;
                    }
                });
            }

            Tool::Gradient => {
                if active_is_raster {
                    ui.horizontal(|ui| {
                        ui.label("Opacity:");
                        ui.add(egui::Slider::new(
                            &mut shared.raster_settings.gradient_opacity,
                            0.0_f32..=1.0,
                        ).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
                    });
                    ui.add_space(4.0);
                }
                gradient_stop_editor(
                    ui,
                    &mut shared.raster_settings.gradient,
                    &mut self.selected_tool_gradient_stop,
                );
            }

            _ => {}
        }
    }

    /// Render the shared controls every dab-painting tool has: the brush library, the FG/BG
    /// color choice, and size/strength/hardness/spacing/angle. `def` supplies the tool's brush
    /// slot and the label for the one slider whose meaning varies (opacity vs. exposure vs.
    /// flow vs. strength).
    fn render_raster_tool_options(
        &mut self,
        ui: &mut Ui,
        shared: &mut SharedPaneState,
        def: &'static dyn crate::tools::RasterToolDef,
    ) {
        let kind = def.brush_kind();
        // It's tall, so on mobile it goes last, to keep the sliders in view
        if !shared.is_mobile {
            self.render_brush_preset_grid(ui, shared, kind);
            ui.add_space(2.0);
        }

        if def.uses_color() {
            render_color_slot_row(ui, &mut shared.raster_settings.brush_mut(kind).use_fg);
        }

        let slot = shared.raster_settings.brush_mut(kind);
        let mut resizing = None;

        ui.horizontal(|ui| {
            ui.label("Size:");
            let slider = ui.add(egui::Slider::new(&mut slot.radius, 1.0_f32..=500.0)
                .logarithmic(true)
                .suffix(" px"));
            resizing = slider.dragged().then_some(slot.radius);
        });
        ui.horizontal(|ui| {
            ui.label(format!("{}:", def.strength_label()));
            ui.add(egui::Slider::new(&mut slot.strength, 0.0_f32..=1.0)
                .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
        });
        ui.horizontal(|ui| {
            ui.label("Hardness:");
            ui.add(egui::Slider::new(&mut slot.hardness, 0.0_f32..=1.0)
                .custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
        });
        ui.horizontal(|ui| {
            ui.label("Spacing:");
            ui.add(egui::Slider::new(&mut slot.spacing, 0.01_f32..=20.0)
                .logarithmic(true)
                .custom_formatter(|v, _| format!("{:.2}", v)));
        });

        if slot.settings.elliptical_dab_ratio > 1.001 {
            ui.horizontal(|ui| {
                ui.label("Angle:");
                ui.add(egui::Slider::new(&mut slot.angle_offset, -180.0_f32..=180.0)
                    .suffix("°")
                    .custom_formatter(|v, _| format!("{:.0}°", v)));
            });
        }
        if resizing.is_some() {
            shared.raster_settings.size_preview = resizing;
        }
        if shared.is_mobile {
            self.render_brush_preset_grid(ui, shared, kind);
        }
    }

    /// Render the brush preset thumbnail grid (collapsible) for one tool's brush slot.
    fn render_brush_preset_grid(
        &mut self,
        ui: &mut Ui,
        shared: &mut SharedPaneState,
        kind: crate::tools::BrushKind,
    ) {
        let presets = bundled_brushes();
        if presets.is_empty() { return; }

        // Build preview TextureHandles from GPU-rendered pixel data when available.
        if self.brush_preview_textures.len() != presets.len() {
            if let Ok(previews) = shared.brush_preview_pixels.try_lock() {
                if previews.len() == presets.len() {
                    self.brush_preview_textures.clear();
                    for (idx, (w, h, pixels)) in previews.iter().enumerate() {
                        let image = egui::ColorImage::from_rgba_premultiplied(
                            [*w as usize, *h as usize],
                            pixels,
                        );
                        let handle = ui.ctx().load_texture(
                            format!("brush_preview_{}", presets[idx].name),
                            image,
                            egui::TextureOptions::LINEAR,
                        );
                        self.brush_preview_textures.push(handle);
                    }
                }
            }
        }

        // Read picker state into locals to avoid multiple &mut self borrows.
        let mut expanded = self.brush_picker_expanded.get(&kind).copied().unwrap_or(false);
        let selected = shared.raster_settings.brush(kind).preset;

        let gap = 3.0;
        let cols = 2usize;
        let avail_w = ui.available_width();
        let cell_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).max(50.0);
        let cell_h = 80.0;

        if !expanded {
            // Collapsed: show just the currently selected preset as a single wide cell.
            let show_idx = selected.unwrap_or(0);
            if let Some(preset) = presets.get(show_idx) {
                let full_w = avail_w.max(50.0);
                let (rect, resp) = ui.allocate_exact_size(egui::vec2(full_w, cell_h), egui::Sense::click());
                let painter = ui.painter();
                let bg = if resp.hovered() {
                    crate::theme::color(ui.ctx(), "preset-bg-hover")
                } else {
                    crate::theme::color(ui.ctx(), "preset-bg-selected")
                };
                painter.rect_filled(rect, 4.0, bg);
                painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.5, crate::theme::color(ui.ctx(), "preset-border-selected")), egui::StrokeKind::Middle);
                let preview_rect = egui::Rect::from_min_size(
                    rect.min + egui::vec2(4.0, 4.0),
                    egui::vec2(rect.width() - 8.0, cell_h - 22.0),
                );
                if let Some(tex) = self.brush_preview_textures.get(show_idx) {
                    painter.image(tex.id(), preview_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        crate::theme::color(ui.ctx(), "preset-preview-tint"));
                }
                painter.text(egui::pos2(rect.center().x, rect.max.y - 9.0),
                    egui::Align2::CENTER_CENTER, preset.name,
                    egui::FontId::proportional(9.5), crate::theme::color(ui.ctx(), "preset-text-selected"));
                if resp.clicked() { expanded = true; }
            }
        } else {
            // Expanded: full grid; clicking a preset selects it and collapses.
            for (row_idx, chunk) in presets.chunks(cols).enumerate() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    for (col_idx, preset) in chunk.iter().enumerate() {
                        let idx = row_idx * cols + col_idx;
                        let is_sel = selected == Some(idx);
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(cell_w, cell_h), egui::Sense::click());
                        let painter = ui.painter();
                        let bg = if is_sel {
                            crate::theme::color(ui.ctx(), "preset-bg-selected")
                        } else if resp.hovered() {
                            crate::theme::color(ui.ctx(), "preset-bg-hover")
                        } else {
                            crate::theme::color(ui.ctx(), "preset-bg")
                        };
                        painter.rect_filled(rect, 4.0, bg);
                        if is_sel {
                            painter.rect_stroke(rect, 4.0, egui::Stroke::new(1.5, crate::theme::color(ui.ctx(), "preset-border-selected")), egui::StrokeKind::Middle);
                        }
                        let preview_rect = egui::Rect::from_min_size(
                            rect.min + egui::vec2(4.0, 4.0),
                            egui::vec2(cell_w - 8.0, cell_h - 22.0),
                        );
                        if let Some(tex) = self.brush_preview_textures.get(idx) {
                            painter.image(tex.id(), preview_rect,
                                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                crate::theme::color(ui.ctx(), "preset-preview-tint"));
                        }
                        painter.text(egui::pos2(rect.center().x, rect.max.y - 9.0),
                            egui::Align2::CENTER_CENTER, preset.name,
                            egui::FontId::proportional(9.5),
                            if is_sel { crate::theme::color(ui.ctx(), "preset-text-selected") } else { crate::theme::color(ui.ctx(), "preset-text") });
                        if resp.clicked() {
                            expanded = false;
                            shared.raster_settings.brush_mut(kind).apply_preset(idx, &preset.settings);
                            // If the user was on a preset-backed tool (Pencil/Pen/Airbrush)
                            // and manually picked a different brush, revert to the generic tool.
                            if kind == crate::tools::BrushKind::Paint
                                && matches!(*shared.selected_tool, Tool::Pencil | Tool::Pen | Tool::Airbrush)
                            {
                                *shared.selected_tool = Tool::Draw;
                            }
                        }
                    }
                });
                ui.add_space(gap);
            }
        }

        // The selected preset lives on the slot itself (written by apply_preset above); only the
        // expand/collapse state is panel-local.
        self.brush_picker_expanded.insert(kind, expanded);
    }

    // Transform section: deferred to Phase 2 (DCEL elements don't have instance transforms)

    /// Render shape properties section (fill/stroke)
    fn render_shape_section(
        &mut self,
        ui: &mut Ui,
        path: &NodePath,
        shared: &mut SharedPaneState,
        info: &SelectionInfo,
    ) {
        // Clone IDs and values we need before borrowing shared mutably
        let layer_id = match info.layer_id {
            Some(id) => id,
            None => return,
        };
        let time = *shared.playback_time;
        let face_ids: Vec<lightningbeam_core::vector_graph::FillId> = shared.selection.selected_fills()
            .iter().map(|fid| lightningbeam_core::vector_graph::FillId(fid.0)).collect();
        let edge_ids: Vec<lightningbeam_core::vector_graph::EdgeId> = shared.selection.selected_edges()
            .iter().map(|eid| lightningbeam_core::vector_graph::EdgeId(eid.0)).collect();

        // Image-fill state for the selected fills + the document's image assets, for
        // the picker below. Gathered now (immutable read) before `shared` is borrowed mut.
        let image_assets: Vec<(Uuid, String)> = {
            let doc = shared.action_executor.document();
            let mut v: Vec<(Uuid, String)> = doc.image_assets.iter()
                .map(|(id, a)| (*id, a.name.clone())).collect();
            v.sort_by(|a, b| a.1.cmp(&b.1));
            v
        };
        let current_image_fill: Option<Uuid> = {
            let doc = shared.action_executor.document();
            match doc.get_layer(&layer_id) {
                Some(lightningbeam_core::layer::AnyLayer::Vector(vl)) => vl
                    .graph_at_time(time)
                    .and_then(|g| face_ids.first().map(|&fid| g.fill(fid).image_fill))
                    .flatten(),
                _ => None,
            }
        };

        egui::CollapsingHeader::new("Shape")
            .id_salt(("shape", path))
            .default_open(self.shape_section_open)
            .show(ui, |ui| {
                self.shape_section_open = true;
                ui.add_space(4.0);

                // Fill — determine current fill type. `image_fill` takes render priority,
                // so when set it's the active type (overriding colour/gradient underneath);
                // switching to None/Solid/Gradient clears it.
                let has_image = current_image_fill.is_some();
                let has_gradient = matches!(&info.fill_gradient, Some(Some(_)));
                let has_solid = matches!(&info.fill_color, Some(Some(_)));
                let fill_is_none = matches!(&info.fill_color, Some(None))
                    && matches!(&info.fill_gradient, Some(None));
                let fill_mixed = info.fill_color.is_none() && info.fill_gradient.is_none();

                // Fill type toggle row: None | Solid | Gradient | Image
                ui.horizontal(|ui| {
                    ui.label("Fill:");
                    if fill_mixed {
                        ui.label("--");
                    } else {
                        if ui.selectable_label(fill_is_none && !has_image, "None").clicked() {
                            if has_image {
                                shared.pending_actions.push(Box::new(
                                    SetImageFillAction::new(layer_id, time, face_ids.clone(), None)));
                            }
                            shared.pending_actions.push(Box::new(
                                SetFillPaintAction::solid(layer_id, time, face_ids.clone(), None)));
                        }
                        if ui.selectable_label(has_solid && !has_image, "Solid").clicked() {
                            if has_image {
                                shared.pending_actions.push(Box::new(
                                    SetImageFillAction::new(layer_id, time, face_ids.clone(), None)));
                            }
                            if !has_solid {
                                let color = info.fill_color.flatten()
                                    .unwrap_or(ShapeColor::rgba(0, 0, 0, 255));
                                shared.pending_actions.push(Box::new(
                                    SetFillPaintAction::solid(layer_id, time, face_ids.clone(), Some(color))));
                            }
                        }
                        if ui.selectable_label(has_gradient && !has_image, "Gradient").clicked() {
                            if has_image {
                                shared.pending_actions.push(Box::new(
                                    SetImageFillAction::new(layer_id, time, face_ids.clone(), None)));
                            }
                            if !has_gradient {
                                let grad = info.fill_gradient.clone().flatten().unwrap_or_default();
                                shared.pending_actions.push(Box::new(
                                    SetFillPaintAction::gradient(layer_id, time, face_ids.clone(), Some(grad))));
                            }
                        }
                        // Image tab — only offered if there are imported image assets.
                        if !image_assets.is_empty() || has_image {
                            if ui.selectable_label(has_image, "Image").clicked() && !has_image {
                                if let Some((aid, _)) = image_assets.first() {
                                    shared.pending_actions.push(Box::new(
                                        SetImageFillAction::new(layer_id, time, face_ids.clone(), Some(*aid))));
                                }
                            }
                        }
                    }
                });

                // Solid fill color editor
                if !fill_mixed && has_solid && !has_image {
                    if let Some(Some(color)) = info.fill_color {
                        ui.horizontal(|ui| {
                            let mut rgba = [color.r, color.g, color.b, color.a];
                            if crate::widgets::color_swatch::color_button(ui, "shape_fill", &mut rgba) {
                                let new_color = ShapeColor::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
                                let action = SetFillPaintAction::solid(
                                    layer_id, time, face_ids.clone(), Some(new_color),
                                );
                                shared.pending_actions.push(Box::new(action));
                            }
                        });
                    }
                }

                // Gradient fill editor
                if !fill_mixed && has_gradient && !has_image {
                    if let Some(Some(mut grad)) = info.fill_gradient.clone() {
                        if gradient_stop_editor(ui, &mut grad, &mut self.selected_shape_gradient_stop) {
                            let action = SetFillPaintAction::gradient(
                                layer_id, time, face_ids.clone(), Some(grad),
                            );
                            shared.pending_actions.push(Box::new(action));
                        }
                    }
                }

                // Image fill editor — pick which asset (active Image type).
                if has_image {
                    ui.horizontal(|ui| {
                        ui.label("Image:");
                        let selected_text = current_image_fill
                            .and_then(|id| image_assets.iter().find(|(aid, _)| *aid == id))
                            .map(|(_, n)| n.clone())
                            .unwrap_or_else(|| "(missing)".to_string());
                        egui::ComboBox::from_id_salt(("image_fill", path))
                            .selected_text(selected_text)
                            .show_ui(ui, |ui| {
                                for (aid, name) in &image_assets {
                                    if ui.selectable_label(current_image_fill == Some(*aid), name).clicked() {
                                        shared.pending_actions.push(Box::new(
                                            SetImageFillAction::new(layer_id, time, face_ids.clone(), Some(*aid)),
                                        ));
                                    }
                                }
                            });
                    });
                }

                // Stroke color
                ui.horizontal(|ui| {
                    ui.label("Stroke:");
                    match info.stroke_color {
                        Some(Some(color)) => {
                            let mut rgba = [color.r, color.g, color.b, color.a];
                            if crate::widgets::color_swatch::color_button(ui, "shape_stroke", &mut rgba) {
                                let new_color = ShapeColor::rgba(rgba[0], rgba[1], rgba[2], rgba[3]);
                                let action = SetShapePropertiesAction::set_stroke_color(
                                    layer_id, time, edge_ids.clone(), Some(new_color),
                                );
                                shared.pending_actions.push(Box::new(action));
                            }
                        }
                        Some(None) => {
                            ui.label("None");
                        }
                        None => {
                            ui.label("--");
                        }
                    }
                });

                // Stroke width
                ui.horizontal(|ui| {
                    ui.label("Stroke Width:");
                    match info.stroke_width {
                        Some(mut width) => {
                            if ui.add(
                                DragValue::new(&mut width)
                                    .speed(0.1)
                                    .range(0.1..=100.0),
                            ).changed() {
                                let action = SetShapePropertiesAction::set_stroke_width(
                                    layer_id, time, edge_ids.clone(), width,
                                );
                                shared.pending_actions.push(Box::new(action));
                            }
                        }
                        None => {
                            ui.label("--");
                        }
                    }
                });

                ui.add_space(4.0);
            });
    }

    /// Render document settings section (shown when nothing is focused)
    fn render_document_section(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState) {
        egui::CollapsingHeader::new("Document")
            .id_salt(("document", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);

                // Extract all needed values up front, then drop the borrow before closures
                // that need mutable access to shared or self.
                let (mut width, mut height, mut duration, mut framerate, layer_count, background_color, mut hdr_mode) = {
                    let document = shared.action_executor.document();
                    (document.width, document.height, document.duration, document.framerate,
                     document.root.children.len(), document.background_color, document.hdr_output_mode)
                };

                // Canvas width
                ui.horizontal(|ui| {
                    ui.label("Width:");
                    if ui
                        .add(DragValue::new(&mut width).speed(1.0).range(1.0..=10000.0))
                        .changed()
                    {
                        let action = SetDocumentPropertiesAction::set_width(width);
                        shared.pending_actions.push(Box::new(action));
                    }
                });

                // Canvas height
                ui.horizontal(|ui| {
                    ui.label("Height:");
                    if ui
                        .add(DragValue::new(&mut height).speed(1.0).range(1.0..=10000.0))
                        .changed()
                    {
                        let action = SetDocumentPropertiesAction::set_height(height);
                        shared.pending_actions.push(Box::new(action));
                    }
                });

                // Duration
                ui.horizontal(|ui| {
                    ui.label("Duration:");
                    if ui
                        .add(
                            DragValue::new(&mut duration)
                                .speed(0.1)
                                .range(0.1..=3600.0)
                                .suffix("s"),
                        )
                        .changed()
                    {
                        let action = SetDocumentPropertiesAction::set_duration(duration);
                        shared.pending_actions.push(Box::new(action));
                    }
                });

                // Framerate
                ui.horizontal(|ui| {
                    ui.label("Framerate:");
                    let fps_response = ui.add(
                        DragValue::new(&mut framerate)
                            .speed(1.0)
                            .range(1.0..=120.0)
                            .suffix(" fps"),
                    );

                    if fps_response.gained_focus() || fps_response.drag_started() {
                        if self.fps_drag_start.is_none() {
                            self.fps_drag_start = Some(framerate);
                        }
                    }

                    if fps_response.changed() {
                        // Live preview: update document directly
                        shared.action_executor.document_mut().framerate = framerate;
                    }

                    if fps_response.drag_stopped() || fps_response.lost_focus() {
                        if let Some(start_fps) = self.fps_drag_start.take() {
                            let new_fps = shared.action_executor.document().framerate;
                            let timeline_mode = shared.action_executor.document().timeline_mode;
                            if (start_fps - new_fps).abs() > 1e-9
                                && timeline_mode == lightningbeam_core::document::TimelineMode::Frames
                            {
                                use lightningbeam_core::actions::ChangeFpsAction;
                                // Revert live-preview so the action owns it
                                shared.action_executor.document_mut().framerate = start_fps;
                                let action = ChangeFpsAction::new(
                                    start_fps,
                                    new_fps,
                                    shared.action_executor.document(),
                                );
                                shared.pending_actions.push(Box::new(action));
                            } else if (start_fps - new_fps).abs() > 1e-9 {
                                // Not in Frames mode — use simple property action (no stretching)
                                shared.action_executor.document_mut().framerate = start_fps;
                                let action = SetDocumentPropertiesAction::set_framerate(new_fps);
                                shared.pending_actions.push(Box::new(action));
                            }
                        }
                    }
                });

                // Background color (with alpha)
                ui.horizontal(|ui| {
                    ui.label("Background:");
                    let bg = background_color;
                    let mut color = [bg.r, bg.g, bg.b, bg.a];
                    if crate::widgets::color_swatch::color_button(ui, "document_background", &mut color) {
                        let action = SetDocumentPropertiesAction::set_background_color(
                            ShapeColor::rgba(color[0], color[1], color[2], color[3]),
                        );
                        shared.pending_actions.push(Box::new(action));
                    }
                });

                // HDR output mode (how super-white video highlights map to SDR output)
                ui.horizontal(|ui| {
                    use lightningbeam_core::document::HdrOutputMode;
                    ui.label("HDR output:");
                    egui::ComboBox::from_id_salt(("hdr_output_mode", path))
                        .selected_text(hdr_mode.name())
                        .show_ui(ui, |ui| {
                            let mut changed = false;
                            changed |= ui.selectable_value(&mut hdr_mode, HdrOutputMode::Clip, HdrOutputMode::Clip.name()).changed();
                            changed |= ui.selectable_value(&mut hdr_mode, HdrOutputMode::HighlightRolloff, HdrOutputMode::HighlightRolloff.name()).changed();
                            if changed {
                                let action = SetDocumentPropertiesAction::set_hdr_output_mode(hdr_mode);
                                shared.pending_actions.push(Box::new(action));
                            }
                        });
                });

                // Layer count (read-only)
                ui.horizontal(|ui| {
                    ui.label("Layers:");
                    ui.label(format!("{}", layer_count));
                });

                ui.add_space(4.0);
            });
    }

    /// Render the onion-skinning view settings (global; not tied to selection).
    fn render_onion_section(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState) {
        egui::CollapsingHeader::new("Onion Skin")
            .id_salt(("onion", path))
            .default_open(shared.onion_skin.enabled)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.checkbox(&mut shared.onion_skin.enabled, "Enabled");
                ui.add_enabled_ui(shared.onion_skin.enabled, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Frames before:");
                        ui.add(DragValue::new(&mut shared.onion_skin.frames_before).range(0..=5));
                    });
                    ui.horizontal(|ui| {
                        ui.label("Frames after:");
                        ui.add(DragValue::new(&mut shared.onion_skin.frames_after).range(0..=5));
                    });
                    ui.add(egui::Slider::new(&mut shared.onion_skin.opacity, 0.0..=1.0).text("Opacity"));
                });
                ui.add_space(4.0);
            });
    }

    /// Render layer info section
    fn render_layer_section(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState, layer_ids: &[Uuid]) {
        use lightningbeam_core::actions::{set_layer_properties::LayerProperty, SetLayerPropertiesAction};
        use lightningbeam_core::layer::AudioLayerType;

        egui::CollapsingHeader::new("Layer")
            .id_salt(("layer_info", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);

                if layer_ids.len() != 1 {
                    ui.label(format!("{} layers selected", layer_ids.len()));
                    ui.add_space(4.0);
                    return;
                }
                let layer_id = layer_ids[0];

                // Snapshot the current values, then drop the document borrow before mutating shared.
                let Some((type_name, is_audio, name, opacity, volume, muted, soloed, locked)) = ({
                    let document = shared.action_executor.document();
                    document.get_layer(&layer_id).map(|layer| {
                        let type_name = match layer {
                            AnyLayer::Vector(_) => "Vector",
                            AnyLayer::Audio(a) => match a.audio_layer_type {
                                AudioLayerType::Midi => "MIDI",
                                AudioLayerType::Sampled => "Audio",
                            },
                            AnyLayer::Video(_) => "Video",
                            AnyLayer::Effect(_) => "Effect",
                            AnyLayer::Group(_) => "Group",
                            AnyLayer::Raster(_) => "Raster",
                            AnyLayer::Text(_) => "Text",
                        };
                        (
                            type_name,
                            matches!(layer, AnyLayer::Audio(_)),
                            layer.name().to_string(),
                            layer.opacity(),
                            layer.volume(),
                            layer.muted(),
                            layer.soloed(),
                            layer.locked(),
                        )
                    })
                }) else {
                    return;
                };

                // Camera: the layer's row in the timeline has these too, but not on phones
                let camera = match shared.action_executor.document().get_layer(&layer_id) {
                    Some(AnyLayer::Video(video)) => Some(video.camera_enabled),
                    _ => None,
                };
                if let Some(enabled) = camera {
                    ui.horizontal(|ui| {
                        let mut on = enabled;
                        if ui.checkbox(&mut on, "Camera").changed() {
                            shared.pending_actions.push(Box::new(SetLayerPropertiesAction::new(
                                layer_id,
                                LayerProperty::CameraEnabled(on),
                            )));
                        }
                        let can_switch = lightningbeam_core::webcam::CAN_CHOOSE_CAMERA && shared.camera_count > 1;
                        if enabled && can_switch && !*shared.is_recording && ui.button("Switch camera").clicked() {
                            *shared.switch_camera = true;
                        }
                    });
                }

                // Name (editable; commits on Enter / focus loss).
                if self.layer_name_edit.as_ref().map(|(id, _)| *id) != Some(layer_id) {
                    self.layer_name_edit = Some((layer_id, name.clone()));
                }
                ui.horizontal(|ui| {
                    ui.label("Name:");
                    let buf = &mut self.layer_name_edit.as_mut().unwrap().1;
                    let resp = ui.text_edit_singleline(buf);
                    let commit = resp.lost_focus()
                        && (ui.input(|i| i.key_pressed(egui::Key::Enter)) || !resp.has_focus());
                    if commit {
                        let new_name = buf.trim().to_string();
                        if !new_name.is_empty() && new_name != name {
                            shared.pending_actions.push(Box::new(SetLayerPropertiesAction::new(
                                layer_id,
                                LayerProperty::Name(new_name),
                            )));
                        }
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Type:");
                    ui.label(type_name);
                });

                // Opacity slider (single-undo: live-preview while dragging, commit on release).
                ui.horizontal(|ui| {
                    ui.label("Opacity:");
                    let mut op = opacity;
                    let r = ui.add(egui::Slider::new(&mut op, 0.0..=1.0).show_value(false));
                    ui.label(format!("{:.0}%", op * 100.0));
                    if (r.drag_started() || r.gained_focus()) && self.layer_opacity_drag_start.is_none() {
                        self.layer_opacity_drag_start = Some(opacity);
                    }
                    if r.changed() {
                        if let Some(l) = shared.action_executor.document_mut().get_layer_mut(&layer_id) {
                            l.set_opacity(op);
                        }
                    }
                    if r.drag_stopped() || r.lost_focus() {
                        if let Some(start) = self.layer_opacity_drag_start.take() {
                            if (start - op).abs() > 1e-6 {
                                if let Some(l) = shared.action_executor.document_mut().get_layer_mut(&layer_id) {
                                    l.set_opacity(start); // revert so the action owns the change
                                }
                                shared.pending_actions.push(Box::new(SetLayerPropertiesAction::new(
                                    layer_id,
                                    LayerProperty::Opacity(op),
                                )));
                            }
                        }
                    }
                });

                if is_audio {
                    ui.horizontal(|ui| {
                        ui.label("Volume:");
                        let mut vol = volume;
                        let r = ui.add(egui::Slider::new(&mut vol, 0.0..=1.0).show_value(false));
                        ui.label(format!("{:.0}%", vol * 100.0));
                        if (r.drag_started() || r.gained_focus()) && self.layer_volume_drag_start.is_none() {
                            self.layer_volume_drag_start = Some(volume);
                        }
                        if r.changed() {
                            if let Some(l) = shared.action_executor.document_mut().get_layer_mut(&layer_id) {
                                l.set_volume(vol);
                            }
                        }
                        if r.drag_stopped() || r.lost_focus() {
                            if let Some(start) = self.layer_volume_drag_start.take() {
                                if (start - vol).abs() > 1e-6 {
                                    if let Some(l) = shared.action_executor.document_mut().get_layer_mut(&layer_id) {
                                        l.set_volume(start);
                                    }
                                    shared.pending_actions.push(Box::new(SetLayerPropertiesAction::new(
                                        layer_id,
                                        LayerProperty::Volume(vol),
                                    )));
                                }
                            }
                        }
                    });
                }

                // Toggles: mute / solo (audio) / lock.
                ui.horizontal(|ui| {
                    if is_audio {
                        if ui.selectable_label(muted, "Mute").clicked() {
                            shared.pending_actions.push(Box::new(SetLayerPropertiesAction::new(
                                layer_id,
                                LayerProperty::Muted(!muted),
                            )));
                        }
                        if ui.selectable_label(soloed, "Solo").clicked() {
                            shared.pending_actions.push(Box::new(SetLayerPropertiesAction::new(
                                layer_id,
                                LayerProperty::Soloed(!soloed),
                            )));
                        }
                    }
                    if ui.selectable_label(locked, "Lock").clicked() {
                        shared.pending_actions.push(Box::new(SetLayerPropertiesAction::new(
                            layer_id,
                            LayerProperty::Locked(!locked),
                        )));
                    }
                });

                ui.add_space(4.0);
            });
    }

    /// Render a raster-layer section: shows the active keyframe's canvas dimensions and, when they
    /// differ from the document, a Scale/Expand-Crop mode toggle + a "Layer to document size" button.
    /// Driven by the *active* layer (not selection focus), since painting doesn't focus the layer.
    fn render_raster_layer_section(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState, layer_id: Uuid) {
        use lightningbeam_core::raster_layer::RasterResizeMode;

        // Pull the values, then drop the document borrow before mutating `shared`.
        let time = *shared.playback_time;
        let dims = {
            let document = shared.action_executor.document();
            match document.get_layer(&layer_id) {
                Some(AnyLayer::Raster(rl)) => rl
                    .keyframe_at(time)
                    .map(|kf| (kf.width, kf.height, document.width as u32, document.height as u32)),
                _ => None,
            }
        };
        let Some((kf_w, kf_h, doc_w, doc_h)) = dims else { return };

        egui::CollapsingHeader::new("Raster Layer")
            .id_salt(("raster_layer", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Size:");
                    ui.label(format!("{} × {}", kf_w, kf_h));
                });

                if kf_w != doc_w || kf_h != doc_h {
                    ui.horizontal(|ui| {
                        ui.label("Mode:");
                        ui.selectable_value(&mut self.raster_resize_mode, RasterResizeMode::Scale, "Scale");
                        ui.selectable_value(&mut self.raster_resize_mode, RasterResizeMode::Canvas, "Expand/Crop");
                    });
                    if ui.button(format!("Layer to document size ({} × {})", doc_w, doc_h)).clicked() {
                        let store = lightningbeam_core::raster_store::RasterStore::new(shared.container_path.clone());
                        let action = lightningbeam_core::actions::ResizeRasterLayerAction::new(
                            layer_id, doc_w, doc_h, self.raster_resize_mode, store,
                        );
                        shared.pending_actions.push(Box::new(action));
                    }
                }
                ui.add_space(4.0);
            });
    }

    /// Render the armature section for an active group layer: "Add Armature" when the group has no
    /// skeleton, or the bone count + "Remove Armature" when it does. Rigging (drawing/posing bones)
    /// happens on the stage with the Bone tool; this just toggles the skeleton on the group.
    fn render_group_armature_section(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState, layer_id: Uuid) {
        // Only for group layers; snapshot bone count, then drop the borrow before mutating shared.
        let bone_count = {
            let document = shared.action_executor.document();
            match document.get_layer(&layer_id) {
                Some(AnyLayer::Group(g)) => Some(g.skeleton.as_ref().map(|s| s.bones.len())),
                _ => None,
            }
        };
        let Some(bone_count) = bone_count else { return };

        egui::CollapsingHeader::new("Armature")
            .id_salt(("armature", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);
                match bone_count {
                    None => {
                        ui.label("This group has no armature.");
                        if ui.button("Add Armature").clicked() {
                            shared.pending_actions.push(Box::new(
                                lightningbeam_core::actions::SetArmatureAction::add(layer_id),
                            ));
                        }
                        ui.label(
                            egui::RichText::new("Then use the Bone tool to draw bones on the stage.")
                                .weak()
                                .small(),
                        );
                    }
                    Some(n) => {
                        ui.label(format!("{} bone{}", n, if n == 1 { "" } else { "s" }));
                        if ui.button("Remove Armature").clicked() {
                            shared.pending_actions.push(Box::new(
                                lightningbeam_core::actions::SetArmatureAction::remove(layer_id),
                            ));
                        }
                    }
                }
                ui.add_space(4.0);
            });
    }

    /// Render the skinning-weights section for an active raster layer that lives inside an armature
    /// group: a "Weight paint" mode toggle and a bone picker (each bone shown in its depth colour).
    /// While the mode is on, the raster brush tools paint the picked bone's influence; the stage
    /// shows a heatmap. Only appears when the raster is a descendant of a group with a skeleton.
    fn render_skinning_weights_section(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState, layer_id: Uuid) {
        // The active layer must be a raster inside an armature group. Collect the group's bones
        // (id, name, depth) for the picker, then drop the document borrow before mutating shared.
        let bones: Vec<(Uuid, String, usize)> = {
            let document = shared.action_executor.document();
            if !matches!(document.get_layer(&layer_id), Some(AnyLayer::Raster(_))) {
                return;
            }
            let mut found = Vec::new();
            for layer in document.all_layers() {
                if let AnyLayer::Group(g) = layer {
                    if let Some(skel) = &g.skeleton {
                        if group_subtree_contains(g, layer_id) {
                            for b in &skel.bones {
                                let mut depth = 0usize;
                                let mut cur = b.parent;
                                while let Some(pid) = cur {
                                    depth += 1;
                                    if depth > skel.bones.len() { break; }
                                    cur = skel.bone(pid).and_then(|p| p.parent);
                                }
                                found.push((b.id, b.name.clone(), depth));
                            }
                            break;
                        }
                    }
                }
            }
            found
        };
        if bones.is_empty() {
            return;
        }

        egui::CollapsingHeader::new("Skinning Weights")
            .id_salt(("skinning_weights", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);
                let mut wp = shared.raster_settings.weight_paint;
                if ui.checkbox(&mut wp, "Weight paint mode").changed() {
                    shared.raster_settings.weight_paint = wp;
                }
                ui.label(
                    egui::RichText::new("Paint tools add influence, Erase removes it.")
                        .weak()
                        .small(),
                );
                ui.add_space(2.0);
                ui.label("Bone:");
                for (bid, name, depth) in &bones {
                    let selected = shared.raster_settings.weight_paint_bone == Some(*bid);
                    ui.horizontal(|ui| {
                        let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                        ui.painter().rect_filled(rect, 2.0, crate::panes::stage::bone_depth_color(*depth));
                        if ui.selectable_label(selected, name).clicked() {
                            shared.raster_settings.weight_paint_bone = Some(*bid);
                            shared.raster_settings.weight_paint = true;
                        }
                    });
                }
                ui.add_space(4.0);
            });
    }

    /// Render a text-layer section: edit the text content, font, size, color,
    /// alignment, and box size of the active text layer. Driven by the *active*
    /// layer so it appears whenever a text layer is selected.
    fn render_text_layer_section(&mut self, ui: &mut Ui, path: &NodePath, shared: &mut SharedPaneState, layer_id: Uuid) {
        use lightningbeam_core::text_layer::TextAlign;
        use lightningbeam_core::actions::{ResizeTextBoxAction, SetTextContentAction};

        // Snapshot current values, then drop the document borrow before mutating shared.
        let snapshot = {
            let document = shared.action_executor.document();
            match document.get_layer(&layer_id) {
                Some(AnyLayer::Text(tl)) => {
                    Some((tl.content.clone(), tl.box_origin, tl.box_width, tl.box_height))
                }
                _ => None,
            }
        };
        let Some((content0, origin, w0, h0)) = snapshot else { return };

        self.font_previews.receive(ui.ctx());
        let font_previews = &mut self.font_previews;

        egui::CollapsingHeader::new("Text")
            .id_salt(("text_layer", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);
                let mut content = content0.clone();
                let mut content_changed = false;

                ui.label("Text:");
                if ui
                    .add(egui::TextEdit::multiline(&mut content.text).desired_rows(2).desired_width(f32::INFINITY))
                    .changed()
                {
                    content_changed = true;
                }

                ui.horizontal(|ui| {
                    ui.label("Size:");
                    if ui
                        .add(egui::DragValue::new(&mut content.font_size).range(1.0..=2000.0).speed(0.5))
                        .changed()
                    {
                        content_changed = true;
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Color:");
                    // content.color is sRGB-encoded RGBA in 0..1 (matches peniko Color::new).
                    let mut rgba = content.color.map(|c| (c * 255.0).round() as u8);
                    if crate::widgets::color_swatch::color_button(ui, "text_color", &mut rgba) {
                        content.color = rgba.map(|c| c as f32 / 255.0);
                        content_changed = true;
                    }
                });

                ui.horizontal(|ui| {
                    ui.label("Align:");
                    for (label, a) in [("L", TextAlign::Left), ("C", TextAlign::Center), ("R", TextAlign::Right), ("J", TextAlign::Justify)] {
                        if ui.selectable_label(content.align == a, label).clicked() {
                            content.align = a;
                            content_changed = true;
                        }
                    }
                });

                // Font family picker (bundled families first, then system; embedded fonts
                // register under their own names on load).
                ui.horizontal(|ui| {
                    ui.label("Font:");
                    let current_label = if content.font_family.is_empty() {
                        "(Default)".to_string()
                    } else {
                        content.font_family.clone()
                    };
                    egui::ComboBox::from_id_salt(("text_font", path))
                        .selected_text(current_label)
                        .show_ui(ui, |ui| {
                            if ui.selectable_label(content.font_family.is_empty(), "(Default)").clicked() {
                                content.font_family.clear();
                                content_changed = true;
                            }
                            for fam in lightningbeam_core::fonts::families() {
                                let row = font_previews.row(ui, &fam, content.font_family == fam);
                                if row.clicked() {
                                    content.font_family = fam.clone();
                                    content_changed = true;
                                }
                            }
                        });
                    // Missing-font indicator.
                    if !content.font_family.is_empty()
                        && !lightningbeam_core::fonts::family_available(&content.font_family)
                    {
                        ui.colored_label(crate::theme::color(ui.ctx(), "warning-text"), "⚠ missing");
                    }
                });

                // Box size.
                let mut bw = w0;
                let mut bh = h0;
                let mut box_changed = false;
                ui.horizontal(|ui| {
                    ui.label("Box:");
                    if ui.add(egui::DragValue::new(&mut bw).range(1.0..=100000.0).speed(1.0)).changed() {
                        box_changed = true;
                    }
                    ui.label("×");
                    if ui.add(egui::DragValue::new(&mut bh).range(1.0..=100000.0).speed(1.0)).changed() {
                        box_changed = true;
                    }
                });

                ui.add_space(4.0);

                if content_changed {
                    shared.pending_actions.push(Box::new(SetTextContentAction::new(layer_id, content)));
                }
                if box_changed {
                    shared.pending_actions.push(Box::new(ResizeTextBoxAction::new(layer_id, origin, bw, bh)));
                }
            });
    }

    /// Render clip instance info section
    fn render_clip_instance_section(&self, ui: &mut Ui, path: &NodePath, shared: &SharedPaneState, clip_ids: &[Uuid]) {
        let document = shared.action_executor.document();

        egui::CollapsingHeader::new("Clip Instance")
            .id_salt(("clip_instance_info", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);

                if clip_ids.len() == 1 {
                    // Find the clip instance across all layers
                    let ci_id = clip_ids[0];
                    let mut found = false;

                    for layer in document.all_layers() {
                        let instances: &[lightningbeam_core::clip::ClipInstance] = match layer {
                            AnyLayer::Vector(l) => &l.clip_instances,
                            AnyLayer::Audio(l) => &l.clip_instances,
                            AnyLayer::Video(l) => &l.clip_instances,
                            AnyLayer::Effect(l) => &l.clip_instances,
                            AnyLayer::Group(_) => &[],
                            AnyLayer::Raster(_) => &[],
                            AnyLayer::Text(_) => &[],
                        };
                        if let Some(ci) = instances.iter().find(|c| c.id == ci_id) {
                            found = true;

                            if let Some(name) = &ci.name {
                                ui.horizontal(|ui| {
                                    ui.label("Name:");
                                    ui.label(name.as_str());
                                });
                            }

                            // Show clip name based on type
                            let clip_name = document.get_vector_clip(&ci.clip_id).map(|c| c.name.as_str())
                                .or_else(|| document.get_video_clip(&ci.clip_id).map(|c| c.name.as_str()))
                                .or_else(|| document.get_audio_clip(&ci.clip_id).map(|c| c.name.as_str()));
                            if let Some(name) = clip_name {
                                ui.horizontal(|ui| {
                                    ui.label("Clip:");
                                    ui.label(name);
                                });
                            }

                            ui.horizontal(|ui| {
                                ui.label("Start:");
                                ui.label(format!("{:.2}s", document.tempo_map().beats_to_seconds(ci.effective_start()).seconds_to_f64()));
                            });

                            let clip_dur = document.clip_trim_duration(&ci.clip_id)
                                .unwrap_or_else(|| lightningbeam_core::clip::ClipDuration::Seconds(
                                    daw_backend::Seconds(
                                        (ci.trim_end.unwrap_or(daw_backend::ContentTime(1.0)) - ci.trim_start).raw(),
                                    ),
                                ));
                            let total_dur = ci.total_duration(clip_dur, document.tempo_map());
                            let total_dur_secs = (document.tempo_map().beats_to_seconds(ci.effective_start() + total_dur)
                                - document.tempo_map().beats_to_seconds(ci.effective_start())).seconds_to_f64();
                            ui.horizontal(|ui| {
                                ui.label("Duration:");
                                ui.label(format!("{:.2}s", total_dur_secs));
                            });

                            if ci.trim_start > daw_backend::ContentTime::ZERO {
                                ui.horizontal(|ui| {
                                    ui.label("Trim Start:");
                                    // Content time in the clip's own domain: seconds for sampled
                                    // audio/video/vector, beats for MIDI. Label it accordingly.
                                    let unit = match clip_dur {
                                        lightningbeam_core::clip::ClipDuration::Beats(_) => "beats",
                                        lightningbeam_core::clip::ClipDuration::Seconds(_) => "s",
                                    };
                                    ui.label(format!("{:.2}{}", ci.trim_start.raw(), unit));
                                });
                            }

                            if ci.playback_speed != 1.0 {
                                ui.horizontal(|ui| {
                                    ui.label("Speed:");
                                    ui.label(format!("{:.2}x", ci.playback_speed));
                                });
                            }

                            break;
                        }
                    }

                    if !found {
                        ui.label("Clip instance not found");
                    }
                } else {
                    ui.label(format!("{} clip instances selected", clip_ids.len()));
                }

                ui.add_space(4.0);
            });
    }

    /// Render MIDI note info section
    fn render_notes_section(
        &self,
        ui: &mut Ui,
        path: &NodePath,
        shared: &SharedPaneState,
        layer_id: Uuid,
        midi_clip_id: u32,
        indices: &[usize],
    ) {
        egui::CollapsingHeader::new("Notes")
            .id_salt(("notes_info", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);

                // Show layer name
                let document = shared.action_executor.document();
                if let Some(layer) = document.get_layer(&layer_id) {
                    ui.horizontal(|ui| {
                        ui.label("Layer:");
                        ui.label(layer.name());
                    });
                }

                if indices.len() == 1 {
                    // Single note — show details if we can resolve from the event cache
                    if let Some(events) = shared.midi_event_cache.get(&midi_clip_id) {
                        // Resolve note-on/off pairs to (time, note, vel, dur) tuples
                        let mut notes: Vec<(f64, u8, u8, f64)> = Vec::new();
                        let mut pending: std::collections::HashMap<u8, (f64, u8)> = std::collections::HashMap::new();
                        for event in events {
                            if event.is_note_on() {
                                pending.insert(event.data1, (event.timestamp.beats_to_f64(), event.data2));
                            } else if event.is_note_off() {
                                if let Some((start, v)) = pending.remove(&event.data1) {
                                    notes.push((start, event.data1, v, event.timestamp.beats_to_f64() - start));
                                }
                            }
                        }
                        notes.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));

                        let idx = indices[0];
                        if idx < notes.len() {
                            let (time, note, vel, dur) = notes[idx];
                            let note_name = midi_note_name(note);
                            ui.horizontal(|ui| {
                                ui.label("Note:");
                                ui.label(format!("{} ({})", note_name, note));
                            });
                            ui.horizontal(|ui| {
                                ui.label("Time:");
                                ui.label(format!("{:.3}s", time));
                            });
                            ui.horizontal(|ui| {
                                ui.label("Duration:");
                                ui.label(format!("{:.3}s", dur));
                            });
                            ui.horizontal(|ui| {
                                ui.label("Velocity:");
                                ui.label(format!("{}", vel));
                            });
                        }
                    }
                } else {
                    ui.label(format!("{} notes selected", indices.len()));
                }

                ui.add_space(4.0);
            });
    }

    /// Render node graph info section
    fn render_nodes_section(&self, ui: &mut Ui, path: &NodePath, node_indices: &[u32]) {
        egui::CollapsingHeader::new("Nodes")
            .id_salt(("nodes_info", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);

                ui.label(format!(
                    "{} node{} selected",
                    node_indices.len(),
                    if node_indices.len() == 1 { "" } else { "s" }
                ));

                ui.add_space(4.0);
            });
    }

    /// Render asset info section
    fn render_asset_section(&self, ui: &mut Ui, path: &NodePath, shared: &SharedPaneState, asset_ids: &[Uuid]) {
        let document = shared.action_executor.document();

        egui::CollapsingHeader::new("Asset")
            .id_salt(("asset_info", path))
            .default_open(true)
            .show(ui, |ui| {
                ui.add_space(4.0);

                if asset_ids.len() == 1 {
                    let id = asset_ids[0];

                    if let Some(clip) = document.get_vector_clip(&id) {
                        ui.horizontal(|ui| {
                            ui.label("Name:");
                            ui.label(&clip.name);
                        });
                        ui.horizontal(|ui| {
                            ui.label("Type:");
                            ui.label("Vector");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Size:");
                            ui.label(format!("{:.0} x {:.0}", clip.width, clip.height));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Duration:");
                            ui.label(format!("{:.2}s", clip.duration));
                        });
                    } else if let Some(clip) = document.get_video_clip(&id) {
                        ui.horizontal(|ui| {
                            ui.label("Name:");
                            ui.label(&clip.name);
                        });
                        ui.horizontal(|ui| {
                            ui.label("Type:");
                            ui.label("Video");
                        });
                        ui.horizontal(|ui| {
                            ui.label("Size:");
                            ui.label(format!("{:.0} x {:.0}", clip.width, clip.height));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Duration:");
                            ui.label(format!("{:.2}s", clip.duration));
                        });
                        ui.horizontal(|ui| {
                            ui.label("Frame Rate:");
                            ui.label(format!("{:.1} fps", clip.frame_rate));
                        });
                    } else if let Some(clip) = document.get_audio_clip(&id) {
                        ui.horizontal(|ui| {
                            ui.label("Name:");
                            ui.label(&clip.name);
                        });
                        let type_name = match &clip.clip_type {
                            lightningbeam_core::clip::AudioClipType::Sampled { .. } => "Audio (Sampled)",
                            lightningbeam_core::clip::AudioClipType::Midi { .. } => "Audio (MIDI)",
                            lightningbeam_core::clip::AudioClipType::Recording => "Audio (Recording)",
                        };
                        ui.horizontal(|ui| {
                            ui.label("Type:");
                            ui.label(type_name);
                        });
                        ui.horizontal(|ui| {
                            ui.label("Duration:");
                            ui.label(format!("{:.2}s", clip.content_duration().to_seconds(document.tempo_map()).seconds_to_f64()));
                        });
                    } else {
                        // Could be an image asset or effect — show ID
                        ui.label(format!("Asset {}", id));
                    }
                } else {
                    ui.label(format!("{} assets selected", asset_ids.len()));
                }

                ui.add_space(4.0);
            });
    }
}

/// Convert MIDI note number to note name (e.g. 60 -> "C4")
fn midi_note_name(note: u8) -> String {
    const NAMES: [&str; 12] = ["C", "C#", "D", "D#", "E", "F", "F#", "G", "G#", "A", "A#", "B"];
    let octave = (note as i32 / 12) - 1;
    let name = NAMES[note as usize % 12];
    format!("{}{}", name, octave)
}

impl PaneRenderer for InfopanelPane {
    fn render_content(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        path: &NodePath,
        shared: &mut SharedPaneState,
    ) {
        // Background
        // On a wallpaper (Sailfish's ambience) the panel sits on it
        if !crate::mobile::has_wallpaper(ui.ctx()) {
            let bg = shared.theme.bg_color(&["#infopanel", ".pane-content"], ui.ctx(), egui::Color32::from_rgb(30, 35, 40));
            ui.painter().rect_filled(rect, 0.0, bg);
        }

        // Create scrollable area for content
        let content_rect = rect.shrink(8.0);
        let mut content_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(content_rect)
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );

        egui::ScrollArea::vertical()
            .id_salt(("infopanel_scroll", path))
            .show(&mut content_ui, |ui| {
                ui.set_min_width(content_rect.width() - 16.0);

                // 1. Tool options section (always shown if tool has options)
                // On mobile they have their own place, see `render_tool_settings`
                if !shared.is_mobile {
                    self.render_tool_section(ui, path, shared);
                }

                // 2. Focus-driven content
                // Clone focus to avoid borrow issues with shared
                let focus = shared.focus.clone();
                match &focus {
                    FocusSelection::Layers(ids) => {
                        self.render_layer_section(ui, path, shared, ids);
                    }
                    FocusSelection::ClipInstances(ids) => {
                        self.render_clip_instance_section(ui, path, shared, ids);
                    }
                    FocusSelection::Geometry { .. } => {
                        let info = self.gather_selection_info(shared);
                        if info.dcel_count > 0 {
                            self.render_shape_section(ui, path, shared, &info);
                        }
                        // Selection count
                        if info.dcel_count > 0 {
                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(4.0);
                            ui.label(format!(
                                "{} object{} selected",
                                info.dcel_count,
                                if info.dcel_count == 1 { "" } else { "s" }
                            ));
                        }
                    }
                    FocusSelection::Notes { layer_id, midi_clip_id, indices } => {
                        self.render_notes_section(ui, path, shared, *layer_id, *midi_clip_id, indices);
                    }
                    FocusSelection::Nodes(indices) => {
                        self.render_nodes_section(ui, path, indices);
                    }
                    FocusSelection::Assets(ids) => {
                        self.render_asset_section(ui, path, shared, ids);
                    }
                    FocusSelection::None => {
                        // Fallback: check if there's a DCEL selection even without focus
                        let info = self.gather_selection_info(shared);
                        if info.dcel_count > 0 {
                            self.render_shape_section(ui, path, shared, &info);
                            ui.add_space(8.0);
                            ui.separator();
                            ui.add_space(4.0);
                            ui.label(format!(
                                "{} object{} selected",
                                info.dcel_count,
                                if info.dcel_count == 1 { "" } else { "s" }
                            ));
                        } else {
                            self.render_document_section(ui, path, shared);
                        }
                    }
                }

                // Active raster layer's size + "to document size" — shown whenever a raster layer is
                // active (independent of selection focus, since painting doesn't focus the layer).
                if let Some(active_id) = *shared.active_layer_id {
                    self.render_raster_layer_section(ui, path, shared, active_id);
                    self.render_text_layer_section(ui, path, shared, active_id);
                    self.render_group_armature_section(ui, path, shared, active_id);
                    self.render_skinning_weights_section(ui, path, shared, active_id);
                }

                // Onion-skinning view settings, for the layers the stage draws ghosts of: the active
                // layer, if it's drawn frame by frame
                let drawn = shared.active_layer_id.and_then(|id| shared.action_executor.document().get_layer(&id)).is_some_and(|layer| {
                    matches!(layer, lightningbeam_core::layer::AnyLayer::Vector(_) | lightningbeam_core::layer::AnyLayer::Raster(_))
                });
                if drawn {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);
                    self.render_onion_section(ui, path, shared);
                }
            });
    }

    fn name(&self) -> &str {
        "Info Panel"
    }
}

fn active_is_raster(shared: &SharedPaneState) -> bool {
    shared.active_layer_id
        .and_then(|id| shared.action_executor.document().get_layer(&id))
        .is_some_and(|l| matches!(l, AnyLayer::Raster(_)))
}

fn has_vector_options(tool: Tool) -> bool {
    matches!(
        tool,
        Tool::Select | Tool::BezierEdit | Tool::Draw | Tool::Rectangle | Tool::Ellipse | Tool::Line | Tool::Polygon
    )
}

fn is_raster_transform(shared: &SharedPaneState) -> bool {
    active_is_raster(shared)
        && matches!(*shared.selected_tool, Tool::Transform)
        && shared.selection.raster_floating.is_some()
}

/// What to call the selected tool's options, if it has any
fn tool_options_label(shared: &SharedPaneState) -> Option<&'static str> {
    let tool = *shared.selected_tool;
    if is_raster_transform(shared) {
        return Some("Raster Transform");
    }
    let has_options = if active_is_raster(shared) {
        if let Some(def) = crate::tools::raster_tool_def(&tool) {
            return Some(def.header_label());
        }
        matches!(tool, Tool::Select | Tool::Rectangle | Tool::Ellipse | Tool::Line | Tool::Polygon)
    } else {
        has_vector_options(tool)
    };
    let has_options = has_options || matches!(
        tool,
        Tool::PaintBucket | Tool::RegionSelect | Tool::MagicWand | Tool::QuickSelect
        | Tool::Warp | Tool::Liquify | Tool::Gradient | Tool::Eyedropper
    );
    has_options.then_some("Tool Options")
}

/// Whether the active layer can be drawn on with the stroke and fill colors
pub fn tool_has_colors(shared: &SharedPaneState) -> bool {
    match shared.active_layer_id.and_then(|id| shared.action_executor.document().get_layer(&id)) {
        None | Some(AnyLayer::Vector(_) | AnyLayer::Raster(_)) => true,
        Some(_) => false,
    }
}

/// Whether [`InfopanelPane::render_tool_settings`] has anything to show
pub fn has_tool_settings(shared: &SharedPaneState) -> bool {
    tool_has_colors(shared)
        || tool_options_label(shared).is_some()
        || shared.active_layer_id
            .and_then(|id| shared.action_executor.document().get_layer(&id))
            .is_some_and(|l| matches!(l, AnyLayer::Text(_)))
}

fn render_stroke_width_row(ui: &mut Ui, shared: &mut SharedPaneState) {
    ui.horizontal(|ui| {
        ui.label("Stroke Width:");
        let response = if shared.is_mobile {
            ui.add(egui::Slider::new(shared.stroke_width, 0.1..=100.0).logarithmic(true).max_decimals(1))
        } else {
            ui.add(DragValue::new(shared.stroke_width).speed(0.1).range(0.1..=100.0))
        };
        if response.dragged() {
            shared.raster_settings.size_preview = Some(*shared.stroke_width as f32 / 2.0);
        }
    });
}

/// Whether the selected tool's changes have to be applied
pub fn tool_has_apply(shared: &SharedPaneState) -> bool {
    is_raster_transform(shared) || (active_is_raster(shared) && matches!(*shared.selected_tool, Tool::Warp | Tool::Liquify))
}

/// Finish or undo what the tool has done so far. On mobile they're next to the settings' title.
pub fn render_apply_buttons(ui: &mut Ui, shared: &mut SharedPaneState) {
    use crate::tools::ToolRequest;
    ui.horizontal(|ui| {
        if ui.button("Apply").on_hover_text("Enter").clicked() {
            shared.raster_settings.tool_request = Some(ToolRequest::Apply);
        }
        if ui.button("Cancel").on_hover_text("Esc").clicked() {
            shared.raster_settings.tool_request = Some(ToolRequest::Cancel);
        }
    });
}

/// The FG/BG selector shared by every tool that reads or writes a color (brush, paint bucket,
/// eyedropper, …), so the choice is made the same way and in the same place regardless of tool.
/// The wording stays neutral because the eyedropper *writes* to the chosen swatch while the
/// painting tools *read* from it.
fn render_color_slot_row(ui: &mut Ui, use_fg: &mut bool) {
    ui.horizontal(|ui| {
        ui.label("Color:");
        ui.selectable_value(use_fg, true, "FG")
            .on_hover_text("Foreground (stroke) color");
        ui.selectable_value(use_fg, false, "BG")
            .on_hover_text("Background (fill) color");
    });
}

/// Whether any descendant of `group` (recursively through sub-groups) is `layer_id`.
fn group_subtree_contains(group: &lightningbeam_core::layer::GroupLayer, layer_id: uuid::Uuid) -> bool {
    fn contains(layer: &AnyLayer, id: uuid::Uuid) -> bool {
        layer.id() == id || layer.children().iter().any(|ch| contains(ch, id))
    }
    group.children.iter().any(|ch| contains(ch, layer_id))
}
