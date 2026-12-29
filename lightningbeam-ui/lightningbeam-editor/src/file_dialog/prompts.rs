//! Prompts of our own: for a name to save under, and for what to do with a finished export.

use super::platform::{documents_dir, save_copy, share};
use super::sandbox::{file_name, NAME_RULES};
use eframe::egui;
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

pub struct NamePrompt {
    pub name: String,
    pub extension: Option<String>,
    pub answer: Sender<Option<PathBuf>>,
    message: Option<&'static str>,
    /// The file that would be replaced, while asking about that
    replacing: Option<PathBuf>,
    shown: bool,
}

thread_local! {
    static NAME: RefCell<Option<NamePrompt>> = const { RefCell::new(None) };
    static EXPORT: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// The answer is a path in the Documents folder
pub fn ask_name(name: String, extension: Option<String>, answer: Sender<Option<PathBuf>>) {
    let prompt = NamePrompt { name, extension, answer, message: None, replacing: None, shown: false };
    NAME.set(Some(prompt));
}

pub fn offer_export(path: PathBuf) {
    EXPORT.set(Some(path));
}

pub fn show(ctx: &egui::Context) {
    #[cfg(sailfish)]
    if super::platform::show(ctx) {
        return;
    }
    if let Some(mut prompt) = NAME.take() {
        match prompt.show(ctx) {
            Some(answer) => {
                let _ = prompt.answer.send(answer);
                ctx.request_repaint();
            }
            None => NAME.set(Some(prompt)),
        }
    } else if let Some(path) = EXPORT.take() {
        if !show_export(ctx, &path) {
            EXPORT.set(Some(path));
        }
    }
}

impl NamePrompt {
    /// The answer, once there is one
    fn show(&mut self, ctx: &egui::Context) -> Option<Option<PathBuf>> {
        let mut answer = None;
        crate::mobile::show_modal(ctx, egui::Modal::new(egui::Id::new("save_name_modal")), |ui| {
            ui.set_width(crate::mobile::dialog_width(ctx, 440.0));
            if let Some(path) = self.replacing.clone() {
                ui.heading(format!("Replace “{}”?", path.file_name().unwrap_or_default().to_string_lossy()));
                ui.add_space(6.0);
                ui.label("A file with that name already exists.");
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if ui.button("Replace").clicked() {
                        answer = Some(Some(path));
                    }
                    if ui.button("Cancel").clicked() {
                        self.replacing = None;
                        self.shown = false;
                    }
                });
                return;
            }

            ui.heading("Save As");
            ui.add_space(6.0);
            let field = egui::TextEdit::singleline(&mut self.name).desired_width(f32::INFINITY).show(ui);
            if !std::mem::replace(&mut self.shown, true) {
                field.response.request_focus();
                // So that typing replaces the name
                let mut state = field.state;
                let all = egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(self.name.chars().count()),
                );
                state.cursor.set_char_range(Some(all));
                state.store(ctx, field.response.id);
            }
            let entered = field.response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            ui.add_space(6.0);
            match self.message {
                Some(message) => ui.label(message),
                None => ui.label(format!("Saved in {}.", super::FOLDER)),
            };
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if ui.button("Save").clicked() || entered {
                    match file_name(&self.name, self.extension.as_deref()) {
                        None => {
                            self.message = Some(NAME_RULES);
                            self.shown = false;
                        }
                        Some(name) => {
                            let path = documents_dir().join(name);
                            self.message = None;
                            if path.exists() {
                                self.replacing = Some(path);
                            } else {
                                answer = Some(Some(path));
                            }
                        }
                    }
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(None);
                }
            });
        });
        answer
    }
}

/// True once it's closed
fn show_export(ctx: &egui::Context, path: &std::path::Path) -> bool {
    let mut done = false;
    crate::mobile::show_modal(ctx, egui::Modal::new(egui::Id::new("export_done_modal")), |ui| {
        ui.set_width(crate::mobile::dialog_width(ctx, 440.0));
        ui.heading("Export finished");
        ui.add_space(6.0);
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        ui.label(format!("“{name}” is in {} › Exports.", super::FOLDER));
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            #[cfg(sailfish)]
            let can_share = super::platform::CAN_SHARE;
            #[cfg(not(sailfish))]
            let can_share = true;
            if can_share && ui.button("Share…").clicked() {
                share(path);
            }
            if ui.button("Save a copy…").clicked() {
                save_copy(path);
            }
            if ui.button("Done").clicked() {
                done = true;
            }
        });
    });
    done
}
