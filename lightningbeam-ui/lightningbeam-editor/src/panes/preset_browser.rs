/// Instrument Browser pane — browse, search, load, and save instrument presets
///
/// Scans factory presets from `src/assets/instruments/` organized by category.
/// Presets are loaded into the currently selected track's audio graph.

use eframe::egui;
use std::path::PathBuf;
use super::{NodePath, PaneRenderer, SharedPaneState};

/// Metadata extracted from a preset file
struct PresetInfo {
    name: String,
    path: PathBuf,
    /// Which preset a track has is saved in the project, so this has no absolute path
    id: String,
    category: String,
    description: String,
    author: String,
    tags: Vec<String>,
    is_factory: bool,
}

/// State for the save-preset dialog
struct SaveDialogState {
    name: String,
    description: String,
    tags_str: String,
    /// Store the user's own amp models inside the preset (never TONE3000 ones).
    embed_models: bool,
}

impl Default for SaveDialogState {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            tags_str: String::new(),
            // On by default: a preset that points at a file in ~/Downloads silently breaks.
            embed_models: true,
        }
    }
}

pub struct PresetBrowserPane {
    presets: Vec<PresetInfo>,
    search_query: String,
    /// The id of the preset the active track was loaded from, and when that was looked up
    current: Option<String>,
    current_as_of: Option<(uuid::Uuid, u64, u64)>,
    selected_category: Option<String>,
    needs_reload: bool,
    save_dialog: Option<SaveDialogState>,
    /// Sorted unique category names extracted from presets
    categories: Vec<String>,
}

impl PresetBrowserPane {
    pub fn new() -> Self {
        Self {
            presets: Vec::new(),
            search_query: String::new(),
            current: None,
            current_as_of: None,
            selected_category: None,
            needs_reload: true,
            save_dialog: None,
            categories: Vec::new(),
        }
    }

    /// Scan preset directories and populate the preset list
    fn scan_presets(&mut self) {
        self.presets.clear();
        self.categories.clear();

        // Factory presets: check installed location first, fall back to dev source tree
        let factory_dirs = [
            // Installed location (Linux packages / AppImage)
            PathBuf::from("/usr/share/lightningbeam-editor/presets"),
            // Next to the binary (AppImage / portable)
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join("presets")))
                .unwrap_or_default(),
            // Development: relative to CARGO_MANIFEST_DIR
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../src/assets/instruments"),
        ];

        for dir in &factory_dirs {
            if let Ok(factory_dir) = dir.canonicalize() {
                if factory_dir.is_dir() {
                    self.scan_directory(&factory_dir, &factory_dir, true);
                    break;
                }
            }
        }

        // User presets
        let user_dir = user_presets_dir();
        if user_dir.is_dir() {
            self.scan_directory(&user_dir, &user_dir, false);
        }

        // Sort presets alphabetically by name within each category
        self.presets.sort_by(|a, b| {
            a.category.cmp(&b.category).then(a.name.cmp(&b.name))
        });

        // Extract unique categories
        let mut cats: Vec<String> = self.presets.iter()
            .map(|p| p.category.clone())
            .collect();
        cats.sort();
        cats.dedup();
        self.categories = cats;

        self.needs_reload = false;
    }

    /// Recursively scan a directory for .json preset files
    fn scan_directory(&mut self, dir: &std::path::Path, base_dir: &std::path::Path, is_factory: bool) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                self.scan_directory(&path, base_dir, is_factory);
            } else {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if ext == "json" || ext == "lbins" {
                    if let Some(info) = self.load_preset_info(&path, base_dir, is_factory) {
                        self.presets.push(info);
                    }
                }
            }
        }
    }

    /// Load metadata from a preset file (.json or .lbins)
    fn load_preset_info(&self, path: &std::path::Path, base_dir: &std::path::Path, is_factory: bool) -> Option<PresetInfo> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        let preset = if ext == "lbins" {
            let (p, _assets) = daw_backend::audio::node_graph::lbins::load_lbins(path).ok()?;
            p
        } else {
            let contents = std::fs::read_to_string(path).ok()?;
            let p: daw_backend::audio::node_graph::GraphPreset =
                serde_json::from_str(&contents).ok()?;
            p
        };

        // Category = first directory component relative to base_dir
        let relative = path.strip_prefix(base_dir).ok()?;
        let category = relative.components().next()
            .and_then(|c| c.as_os_str().to_str())
            .unwrap_or("other")
            .to_string();

        let source = if is_factory { "factory" } else { "user" };
        let id = format!("{source}:{}", relative.to_string_lossy().replace('\\', "/"));

        Some(PresetInfo {
            name: preset.metadata.name,
            path: path.to_path_buf(),
            id,
            category,
            description: preset.metadata.description,
            author: preset.metadata.author,
            tags: preset.metadata.tags,
            is_factory,
        })
    }

    /// The search field, with an icon at its start
    fn render_search(&mut self, ui: &mut egui::Ui, width: f32) {
        use crate::mobile::icons;
        let height = ui.spacing().interact_size.y;
        let icon_size = (height * 0.5).clamp(12.0, 18.0);
        let response = ui.add_sized(
            [width, height],
            egui::TextEdit::singleline(&mut self.search_query)
                .margin(egui::Margin { left: (icon_size + 10.0) as i8, right: 4, top: 2, bottom: 2 })
                .vertical_align(egui::Align::Center),
        );
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::TextEdit, true, "Search presets"));
        ui.painter().text(
            egui::pos2(response.rect.left() + 5.0 + icon_size / 2.0, response.rect.center().y),
            egui::Align2::CENTER_CENTER,
            icons::SEARCH,
            icons::font(icon_size),
            ui.visuals().weak_text_color(),
        );
    }

    /// Get indices of presets matching the current search query and category filter
    fn filtered_indices(&self) -> Vec<usize> {
        let query = self.search_query.to_lowercase();
        self.presets.iter().enumerate()
            .filter(|(_, p)| {
                // Category filter
                if let Some(ref cat) = self.selected_category {
                    if &p.category != cat {
                        return false;
                    }
                }
                // Search filter
                if !query.is_empty() {
                    let name_match = p.name.to_lowercase().contains(&query);
                    let desc_match = p.description.to_lowercase().contains(&query);
                    let tag_match = p.tags.iter().any(|t| t.to_lowercase().contains(&query));
                    if !name_match && !desc_match && !tag_match {
                        return false;
                    }
                }
                true
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Load a preset into the active track
    fn load_preset(&self, preset_index: usize, shared: &mut SharedPaneState) {
        let preset = &self.presets[preset_index];
        if let (Some(layer_id), Some(controller)) = (*shared.active_layer_id, shared.audio_controller) {
            let sample_rate = controller.lock().unwrap().sample_rate();
            shared.preset_loader.load(layer_id, preset.id.clone(), preset.name.clone(), preset.path.clone(), sample_rate);
        }
    }

    /// Look up the active track's preset again if it may have changed
    fn update_current(&mut self, shared: &SharedPaneState) {
        let as_of = shared.active_layer_id.map(|id| (id, *shared.project_generation, *shared.graph_topology_generation));
        if as_of == self.current_as_of {
            return;
        }
        self.current_as_of = as_of;
        self.current = shared.active_layer_id
            .and_then(|id| shared.layer_to_track_map.get(&id))
            .zip(shared.audio_controller)
            .and_then(|(track_id, controller)| controller.lock().unwrap().query_loaded_preset(*track_id));
    }

    /// Render the save preset dialog
    fn render_save_dialog(&mut self, ui: &mut egui::Ui, shared: &mut SharedPaneState) {
        let dialog = match &mut self.save_dialog {
            Some(d) => d,
            None => return,
        };

        ui.add_space(8.0);
        ui.heading("Save Preset");
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            ui.label("Name:");
            ui.text_edit_singleline(&mut dialog.name);
        });

        ui.add_space(4.0);
        ui.label("Description:");
        ui.add(egui::TextEdit::multiline(&mut dialog.description)
            .desired_rows(3)
            .desired_width(f32::INFINITY));

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Tags:");
            ui.text_edit_singleline(&mut dialog.tags_str);
        });
        ui.label(egui::RichText::new("Comma-separated, e.g. bass, synth, warm")
            .small()
            .color(ui.visuals().weak_text_color()));

        ui.add_space(6.0);
        ui.checkbox(&mut dialog.embed_models, "Include my amp models in the preset")
            .on_hover_text("Stores the .nam files you loaded yourself inside the preset, so it works on other computers.");
        ui.label(
            egui::RichText::new("Models downloaded from TONE3000 are never included; TONE3000's terms don't allow redistributing them.")
                .small()
                .color(ui.visuals().weak_text_color()),
        );

        ui.add_space(8.0);
        let name_valid = !dialog.name.trim().is_empty();
        let mut do_save = false;
        let mut do_cancel = false;
        ui.horizontal(|ui| {
            if ui.add_enabled(name_valid, egui::Button::new("Save")).clicked() {
                do_save = true;
            }
            if ui.button("Cancel").clicked() {
                do_cancel = true;
            }
        });

        // Act after dialog borrow is released
        if do_save {
            self.do_save_preset(shared);
        } else if do_cancel {
            self.save_dialog = None;
        }
    }

    /// Execute the save action
    fn do_save_preset(&mut self, shared: &mut SharedPaneState) {
        let dialog = match self.save_dialog.take() {
            Some(d) => d,
            None => return,
        };

        let track_id = match shared.active_layer_id.and_then(|lid| shared.layer_to_track_map.get(&lid)) {
            Some(&tid) => tid,
            None => return,
        };

        let name = dialog.name.trim().to_string();
        let description = dialog.description.trim().to_string();
        let tags: Vec<String> = dialog.tags_str.split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();

        // Save to user presets directory
        let save_dir = user_presets_dir();
        if let Err(e) = std::fs::create_dir_all(&save_dir) {
            eprintln!("Failed to create presets directory: {}", e);
            return;
        }

        let filename = sanitize_filename(&name);
        let save_path = save_dir.join(format!("{}.json", filename));

        if let Some(audio_controller) = &shared.audio_controller {
            let mut controller = audio_controller.lock().unwrap();
            controller.graph_save_preset(
                track_id,
                save_path.to_string_lossy().to_string(),
                name,
                description,
                tags,
                dialog.embed_models,
            );
        }

        self.needs_reload = true;
    }
}

/// Get the user presets directory ($XDG_DATA_HOME/lightningbeam/presets or ~/.local/share/lightningbeam/presets)
fn user_presets_dir() -> PathBuf {
    if cfg!(target_os = "ios") {
        // The only place for app data that's writable, backed up and hidden from the Files app
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        home.join("Library/Application Support/lightningbeam/presets")
    } else if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        PathBuf::from(xdg).join("lightningbeam").join("presets")
    } else if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home).join(".local/share/lightningbeam/presets")
    } else {
        PathBuf::from("presets")
    }
}

/// Sanitize a string for use as a filename
fn sanitize_filename(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' || c == ' ' { c } else { '_' })
        .collect::<String>()
        .trim()
        .to_string()
}

impl PaneRenderer for PresetBrowserPane {
    fn render_header(&mut self, ui: &mut egui::Ui, shared: &mut SharedPaneState) -> bool {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let has_track = shared.active_layer_id
                .and_then(|lid| shared.layer_to_track_map.get(&lid))
                .is_some();
            if ui.add_enabled(has_track, egui::Button::new("Save")).clicked() {
                self.save_dialog = Some(SaveDialogState::default());
            }
        });
        true
    }

    fn render_content(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        _path: &NodePath,
        shared: &mut SharedPaneState,
    ) {
        if self.needs_reload {
            self.scan_presets();
        }

        // Background
        let bg_style = shared.theme.style(".pane-content", ui.ctx());
        let bg_color = bg_style.background_color().unwrap_or(egui::Color32::from_rgb(47, 47, 47));
        ui.painter().rect_filled(rect, 0.0, bg_color);

        let text_color = shared.theme.style(".text-primary", ui.ctx())
            .text_color.unwrap_or(egui::Color32::from_gray(246));
        let text_secondary = shared.theme.style(".text-secondary", ui.ctx())
            .text_color.unwrap_or(egui::Color32::from_gray(170));

        let content_rect = rect.shrink(4.0);
        let mut content_ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(content_rect)
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        let ui = &mut content_ui;

        // Save dialog takes over the content area
        if self.save_dialog.is_some() {
            self.render_save_dialog(ui, shared);
            return;
        }

        if shared.is_mobile {
            // The search field and the categories share a row
            ui.horizontal(|ui| {
                let category_width = (ui.available_width() * 0.4).min(180.0);
                let search_width = ui.available_width() - category_width - ui.spacing().item_spacing.x;
                self.render_search(ui, search_width);

                let selected = self.selected_category.as_deref().map_or("All".to_owned(), capitalize_first);
                egui::ComboBox::from_id_salt("preset_category")
                    .selected_text(selected)
                    .width(category_width)
                    .truncate()
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.selected_category, None, "All");
                        for cat in &self.categories {
                            ui.selectable_value(&mut self.selected_category, Some(cat.clone()), capitalize_first(cat));
                        }
                    });
            });
        } else {
            let width = ui.available_width().min(ui.spacing().text_edit_width);
            self.render_search(ui, width);
            ui.add_space(4.0);

            // Category chips
            ui.horizontal_wrapped(|ui| {
                let all_selected = self.selected_category.is_none();
                if ui.selectable_label(all_selected, "All").clicked() {
                    self.selected_category = None;
                }
                for cat in &self.categories.clone() {
                    let is_selected = self.selected_category.as_ref() == Some(cat);
                    let display = capitalize_first(cat);
                    if ui.selectable_label(is_selected, &display).clicked() {
                        if is_selected {
                            self.selected_category = None;
                        } else {
                            self.selected_category = Some(cat.clone());
                        }
                        }
                }
            });
        }

        ui.separator();

        // Preset list
        let filtered = self.filtered_indices();

        if filtered.is_empty() {
            ui.centered_and_justified(|ui| {
                ui.label(egui::RichText::new("No presets found")
                    .color(text_secondary));
            });
            return;
        }

        self.update_current(shared);
        let has_track = shared.active_layer_id.is_some_and(|id| shared.layer_to_track_map.contains_key(&id));
        let loading = shared.active_layer_id.and_then(|id| shared.preset_loader.loading(&id));
        let current = loading.as_ref().map(|preset| &preset.id).or(self.current.as_ref()).filter(|_| has_track);
        if !has_track {
            ui.label(egui::RichText::new("Select an audio or MIDI layer to load presets into").color(text_secondary));
        }

        let mut load_index = None;
        let mut delete_path = None;

        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for &idx in &filtered {
                let preset = &self.presets[idx];
                let is_current = current == Some(&preset.id);

                let response = ui.push_id(idx, |ui| {
                    let frame = egui::Frame::NONE
                        .inner_margin(egui::Margin::same(6))
                        .corner_radius(4.0);

                    let frame_response = frame.show(ui, |ui| {
                        ui.set_min_width(ui.available_width());

                        let name = ui.label(egui::RichText::new(&preset.name).strong().color(text_color));
                        if is_current && loading.is_some() {
                            let center = egui::pos2(ui.max_rect().right() - 12.0, name.rect.center().y);
                            egui::Spinner::new().paint_at(ui, egui::Rect::from_center_size(center, egui::Vec2::splat(16.0)));
                        }
                        if let Some((_, error)) = shared.preset_loader.error.as_ref().filter(|(id, _)| *id == preset.id) {
                            ui.label(egui::RichText::new(error).small().color(ui.visuals().error_fg_color));
                        }

                        if is_current {
                            if !preset.description.is_empty() {
                                ui.label(egui::RichText::new(&preset.description)
                                    .color(text_secondary)
                                    .small());
                            }

                            if !preset.tags.is_empty() {
                                ui.horizontal_wrapped(|ui| {
                                    for tag in &preset.tags {
                                        let tag_frame = egui::Frame::NONE
                                            .inner_margin(egui::Margin::symmetric(6, 2))
                                            .corner_radius(8.0)
                                            .fill(ui.visuals().selection.bg_fill.linear_multiply(0.3));
                                        tag_frame.show(ui, |ui| {
                                            ui.label(egui::RichText::new(tag).small().color(text_color));
                                        });
                                    }
                                });
                            }

                            if !preset.author.is_empty() || !preset.is_factory {
                                ui.horizontal(|ui| {
                                    if !preset.author.is_empty() {
                                        ui.label(egui::RichText::new(format!("by {}", preset.author))
                                            .small()
                                            .color(text_secondary));
                                    }
                                    if !preset.is_factory {
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if ui.small_button("Delete").clicked() {
                                                delete_path = Some(preset.path.clone());
                                            }
                                        });
                                    }
                                });
                            }
                        }
                    });

                    // Hover highlight and click-to-load (no ui.interact overlay)
                    let frame_rect = frame_response.response.rect;
                    let is_hovered = ui.rect_contains_pointer(frame_rect);
                    let can_load = has_track && !is_current;

                    let fill = if is_current {
                        ui.visuals().selection.bg_fill.linear_multiply(0.3)
                    } else if is_hovered && can_load {
                        ui.visuals().widgets.hovered.bg_fill.linear_multiply(0.3)
                    } else {
                        egui::Color32::TRANSPARENT
                    };
                    if fill != egui::Color32::TRANSPARENT {
                        ui.painter().rect_filled(frame_rect, 4.0, fill);
                    }

                    if is_hovered && can_load {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        if ui.input(|i| i.pointer.any_click()) {
                            load_index = Some(idx);
                        }
                    }
                });

                let rect = response.response.rect;
                ui.painter().line_segment(
                    [rect.left_bottom(), rect.right_bottom()],
                    egui::Stroke::new(0.5, ui.visuals().widgets.noninteractive.bg_stroke.color),
                );
            }
        });

        // Deferred actions after ScrollArea borrow is released
        if let Some(idx) = load_index {
            self.load_preset(idx, shared);
        }
        if let Some(path) = delete_path {
            if let Err(e) = std::fs::remove_file(&path) {
                eprintln!("Failed to delete preset: {e}");
            }
            self.needs_reload = true;
        }
    }

    fn name(&self) -> &str {
        "Instrument Browser"
    }
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().to_string() + chars.as_str(),
    }
}
