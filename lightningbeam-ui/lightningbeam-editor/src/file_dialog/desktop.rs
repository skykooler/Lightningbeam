//! The system's own file dialogs, through `rfd`. They block, so the answer is always ready.

use super::{FileDialog, PendingFile};
use std::path::{Path, PathBuf};

fn answered(path: Option<PathBuf>) -> PendingFile {
    let (tx, file) = PendingFile::new();
    let _ = tx.send(path);
    file
}

fn dialog(options: FileDialog) -> rfd::FileDialog {
    let mut dialog = rfd::FileDialog::new();
    if let Some(title) = options.title {
        dialog = dialog.set_title(title);
    }
    for (name, extensions) in &options.filters {
        dialog = dialog.add_filter(name, extensions);
    }
    if let Some(name) = options.file_name {
        dialog = dialog.set_file_name(name);
    }
    if let Some(directory) = options.directory {
        dialog = dialog.set_directory(directory);
    }
    dialog
}

pub fn pick_file(options: FileDialog) -> PendingFile {
    answered(dialog(options).pick_file())
}

pub fn pick_project(options: FileDialog) -> PendingFile {
    pick_file(options)
}

pub fn save_file(options: FileDialog) -> PendingFile {
    answered(dialog(options).save_file())
}

pub fn pick_folder(options: FileDialog) -> PendingFile {
    answered(dialog(options).pick_folder())
}

pub fn exports_dir() -> Option<PathBuf> {
    None
}

pub fn export_path(path: PathBuf) -> PathBuf {
    path
}

pub fn offer_export(_path: &Path) {}

pub fn transfers() -> Vec<(u64, f32)> {
    Vec::new()
}

pub fn cancel_transfer(_id: u64) {}

pub fn download(_source: &str) -> Result<(u64, PendingFile), String> {
    Err("It's in the photo library of the phone it was imported on.".to_owned())
}

pub fn recordings_dir() -> Option<PathBuf> {
    None
}

pub fn start_session(_id: &str, _needed: &[String]) {}

pub fn delete_imports(_session: &str) {}

pub fn imports_size(_session: &str) -> u64 {
    0
}

pub fn relocate(path: PathBuf) -> PathBuf {
    path
}
