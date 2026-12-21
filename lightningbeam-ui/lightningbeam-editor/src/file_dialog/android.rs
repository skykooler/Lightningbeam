//! Files on Android. Its pickers aren't connected yet, so for now projects can be saved, under names that
//! aren't taken, and opened again from the recent ones.

use super::sandbox::unused_path;
use super::{FileDialog, PendingFile};
use std::path::{Path, PathBuf};

/// `system::android::prepare_files` sets it to the app's folder
fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Where projects are kept
pub fn documents_dir() -> PathBuf {
    home().join("Documents")
}

/// For what the user doesn't need to see
pub fn data_dir() -> PathBuf {
    home().join(".local/share/lightningbeam")
}

fn not_yet() -> PendingFile {
    crate::notifications::show_in_app("Not available yet", "Choosing files doesn't work on Android yet.");
    PendingFile::new().1
}

pub fn pick_file(_options: FileDialog) -> PendingFile {
    not_yet()
}

pub fn pick_project(_options: FileDialog) -> PendingFile {
    not_yet()
}

pub fn pick_folder(_options: FileDialog) -> PendingFile {
    not_yet()
}

pub fn save_file(options: FileDialog) -> PendingFile {
    let (answer, file) = PendingFile::new();
    let name = options.file_name.unwrap_or_else(|| "Untitled".to_owned());
    let dir = documents_dir();
    let path = std::fs::create_dir_all(&dir).map(|()| unused_path(&dir, Path::new(&name)));
    let _ = answer.send(path.ok());
    file
}

pub fn offer_export(_path: &Path) {}

pub fn transfers() -> Vec<(u64, f32)> {
    Vec::new()
}

pub fn cancel_transfer(_id: u64) {}

pub fn download(_source: &str) -> Result<(u64, PendingFile), String> {
    Err("It's in the photo library of the phone it was imported on.".to_owned())
}
