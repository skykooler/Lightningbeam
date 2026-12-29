//! Files on Sailfish OS. There's no system file picker that an app outside Qt can show, so this
//! has its own: a list of folders and files, starting from the home folder or the memory card.
//! Projects are kept in Documents › Lightningbeam, which the Files app shows; imported files are
//! copied into the app's own folder, as on other phones.

use super::sandbox::{imports_dir, unused_path};
use super::{prompts, FileDialog, PendingFile};
use eframe::egui;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/home/defaultuser"))
}

/// Where projects are kept
pub fn documents_dir() -> PathBuf {
    home().join("Documents").join("Lightningbeam")
}

/// For what the user doesn't need to see
pub fn data_dir() -> PathBuf {
    home().join(".local/share/lightningbeam")
}

/// What a picked file is for
#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    /// Copied into the app's folder
    Import,
    /// Opened where it is if it's in Documents › Lightningbeam, or copied there
    Project,
    /// A folder for [`save_copy`] to copy `0` into
    CopyTo,
}

struct Picker {
    purpose: Purpose,
    title: String,
    /// Lowercase, without dots; empty for any file
    extensions: Vec<String>,
    folder: PathBuf,
    answer: Option<Sender<Option<PathBuf>>>,
    /// For `CopyTo`
    copying: Option<PathBuf>,
}

thread_local! {
    static PICKER: RefCell<Option<Picker>> = const { RefCell::new(None) };
}

fn show_picker(options: FileDialog, purpose: Purpose, copying: Option<PathBuf>) -> PendingFile {
    let (answer, file) = PendingFile::new();
    let extensions = options.filters.iter().flat_map(|(_, e)| e.iter().map(|e| e.to_lowercase())).collect();
    let folder = match purpose {
        Purpose::Project => documents_dir(),
        _ => options.directory.filter(|d| d.is_dir()).unwrap_or_else(home),
    };
    let _ = std::fs::create_dir_all(documents_dir());
    let title = options.title.unwrap_or_else(|| match purpose {
        Purpose::Import => "Choose a File".to_owned(),
        Purpose::Project => "Open a Project".to_owned(),
        Purpose::CopyTo => "Save a Copy in…".to_owned(),
    });
    PICKER.set(Some(Picker { purpose, title, extensions, folder, answer: Some(answer), copying }));
    file
}

pub fn pick_file(options: FileDialog) -> PendingFile {
    show_picker(options, Purpose::Import, None)
}

pub fn pick_project(options: FileDialog) -> PendingFile {
    show_picker(options, Purpose::Project, None)
}

pub fn pick_folder(_options: FileDialog) -> PendingFile {
    PendingFile::new().1
}

pub fn save_file(options: FileDialog) -> PendingFile {
    let (answer, file) = PendingFile::new();
    let name = PathBuf::from(options.file_name.unwrap_or_else(|| "Untitled".to_owned()));
    let extension = name.extension().map(|e| e.to_string_lossy().into_owned());
    let _ = std::fs::create_dir_all(documents_dir());
    prompts::ask_name(name.file_stem().unwrap_or_default().to_string_lossy().into_owned(), extension, answer);
    file
}

pub fn offer_export(path: &Path) {
    prompts::offer_export(path.to_owned());
}

/// Sailfish has no share screen an app outside Qt can open
pub const CAN_SHARE: bool = false;

pub fn share(_path: &Path) {}

/// Let the user put a copy of a file in another folder
pub fn save_copy(path: &Path) {
    let file = show_picker(FileDialog::new(), Purpose::CopyTo, Some(path.to_owned()));
    // Nothing waits for the answer; the copy is made when a folder is chosen
    drop(file);
}

pub fn transfers() -> Vec<(u64, f32)> {
    Vec::new()
}

pub fn cancel_transfer(_id: u64) {}

pub fn download(_source: &str) -> Result<(u64, PendingFile), String> {
    Err("It's on the phone it was imported on.".to_owned())
}

/// Copy `from` to `to` on another thread, then answer with `to`
fn copy_then_answer(from: PathBuf, to: PathBuf, answer: Option<Sender<Option<PathBuf>>>) {
    std::thread::spawn(move || {
        let copied = std::fs::create_dir_all(to.parent().unwrap_or(Path::new("/"))).and_then(|_| std::fs::copy(&from, &to));
        let result = match copied {
            Ok(_) => Some(to),
            Err(e) => {
                crate::notifications::notify_error("Couldn't Copy the File", &e.to_string());
                None
            }
        };
        if let Some(answer) = answer {
            let _ = answer.send(result);
        }
        crate::system::request_repaint();
    });
}

impl Picker {
    fn finish(&mut self, chosen: Option<PathBuf>) {
        let answer = self.answer.take();
        let Some(chosen) = chosen else {
            if let Some(answer) = answer {
                let _ = answer.send(None);
            }
            return;
        };
        match self.purpose {
            Purpose::Import => {
                let to = unused_path(&imports_dir(), Path::new(chosen.file_name().unwrap_or_default()));
                copy_then_answer(chosen, to, answer);
            }
            Purpose::Project if chosen.starts_with(documents_dir()) => {
                if let Some(answer) = answer {
                    let _ = answer.send(Some(chosen));
                }
            }
            Purpose::Project => {
                // .beam files are databases that are saved in place, so keep them where they're safe
                let to = unused_path(&documents_dir(), Path::new(chosen.file_name().unwrap_or_default()));
                copy_then_answer(chosen, to, answer);
            }
            Purpose::CopyTo => {
                if let Some(from) = self.copying.take() {
                    let to = unused_path(&chosen, Path::new(from.file_name().unwrap_or_default()));
                    copy_then_answer(from, to, answer);
                }
            }
        }
    }

    fn wanted(&self, path: &Path) -> bool {
        if self.purpose == Purpose::CopyTo {
            return false;
        }
        let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        self.extensions.is_empty() || self.extensions.contains(&extension)
    }

    /// True once it's closed
    fn show(&mut self, ctx: &egui::Context) -> bool {
        let mut chosen = None;
        let mut closed = false;
        crate::mobile::show_modal(ctx, egui::Modal::new(egui::Id::new("sailfish_file_picker")), |ui| {
            ui.set_width(crate::mobile::dialog_width(ctx, 520.0));
            ui.heading(&self.title);
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let mut places = vec![("Home", home()), ("Projects", documents_dir())];
                // Memory cards are mounted here
                for card in std::fs::read_dir("/run/media").into_iter().flatten().flatten() {
                    for mount in std::fs::read_dir(card.path()).into_iter().flatten().flatten() {
                        places.push(("Memory card", mount.path()));
                    }
                }
                for (name, place) in places {
                    if ui.selectable_label(self.folder == place, name).clicked() {
                        self.folder = place;
                    }
                }
            });
            ui.label(egui::RichText::new(self.folder.to_string_lossy()).weak());
            ui.add_space(4.0);

            let mut entries: Vec<(bool, PathBuf)> = std::fs::read_dir(&self.folder)
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
                .map(|e| (e.path().is_dir(), e.path()))
                .filter(|(is_dir, path)| *is_dir || self.wanted(path))
                .collect();
            // Folders first, then by name
            entries.sort_by_key(|(is_dir, path)| (!is_dir, path.file_name().unwrap_or_default().to_string_lossy().to_lowercase()));

            let row = egui::vec2(ui.available_width(), 44.0);
            egui::ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.55).show(ui, |ui| {
                if let Some(parent) = self.folder.parent().filter(|_| self.folder != home()) {
                    if ui.add_sized(row, egui::Button::new("⬆  Up").frame(false)).clicked() {
                        self.folder = parent.to_owned();
                    }
                }
                if entries.is_empty() {
                    ui.label("Nothing here to choose.");
                }
                for (is_dir, path) in entries {
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let text = if is_dir { format!("📁  {name}") } else { format!("📄  {name}") };
                    let button = egui::Button::new(text).frame(false).wrap_mode(egui::TextWrapMode::Truncate);
                    if ui.add_sized(row, button).clicked() {
                        if is_dir {
                            self.folder = path;
                        } else {
                            chosen = Some(path);
                        }
                    }
                }
            });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if self.purpose == Purpose::CopyTo && ui.button("Save Here").clicked() {
                    chosen = Some(self.folder.clone());
                }
                if ui.button("Cancel").clicked() {
                    closed = true;
                }
            });
        });
        if chosen.is_some() || closed {
            self.finish(chosen);
            ctx.request_repaint();
            return true;
        }
        false
    }
}

/// Shows the picker, if one is open. True if it was.
pub fn show(ctx: &egui::Context) -> bool {
    let Some(mut picker) = PICKER.take() else { return false };
    if !picker.show(ctx) {
        PICKER.set(Some(picker));
    }
    true
}
