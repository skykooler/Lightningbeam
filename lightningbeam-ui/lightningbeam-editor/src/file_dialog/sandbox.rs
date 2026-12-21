//! Files on phones, where apps have their own folders and can't write anywhere else.

use super::platform::{data_dir, documents_dir};
use std::path::{Path, PathBuf};

pub fn exports_dir() -> Option<PathBuf> {
    let dir = documents_dir().join("Exports");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// iOS can give the app's folder a new path when the app is updated, and Android when its data is moved
pub fn relocate(path: PathBuf) -> PathBuf {
    if path.exists() {
        return path;
    }
    let mut parts = path.components();
    match parts.by_ref().find(|part| part.as_os_str() == "Documents") {
        Some(_) => documents_dir().join(parts.as_path()),
        None => path,
    }
}

/// `dir/name`, or `dir/name 2` and so on if that's taken
pub fn unused_path(dir: &Path, name: &Path) -> PathBuf {
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let extension = name.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut path = dir.join(name);
    let mut number = 2;
    while path.exists() {
        path = dir.join(format!("{stem} {number}{extension}"));
        number += 1;
    }
    path
}

/// What to call a file that the user named `text`, or `None` if it can't be used as a name
pub fn file_name(text: &str, extension: Option<&str>) -> Option<String> {
    let name = text.trim();
    if name.is_empty() || name.starts_with('.') || name.contains(['/', ':']) {
        return None;
    }
    Some(match extension {
        Some(e) if !name.to_lowercase().ends_with(&format!(".{}", e.to_lowercase())) => format!("{name}.{e}"),
        _ => name.to_owned(),
    })
}

/// What to say if [`file_name`] has none
pub const NAME_RULES: &str = "Enter a name that doesn't start with a dot or contain a slash or colon.";

pub fn export_path(path: PathBuf) -> PathBuf {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) => unused_path(dir, Path::new(name)),
        _ => path,
    }
}

static SESSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn all_imports_dir() -> PathBuf {
    data_dir().join("imports")
}

/// This session's
pub fn imports_dir() -> PathBuf {
    all_imports_dir().join(SESSION.get().map_or("", String::as_str))
}

pub fn recordings_dir() -> Option<PathBuf> {
    std::fs::create_dir_all(imports_dir()).ok()?;
    Some(imports_dir())
}

pub fn start_session(id: &str, needed: &[String]) {
    let _ = SESSION.set(id.to_owned());
    for entry in std::fs::read_dir(all_imports_dir()).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == id || needed.contains(&name) {
            continue;
        }
        if entry.path().is_dir() {
            delete_imports(&name);
        } else if needed.is_empty() {
            // From before sessions had folders, so any of them may need it
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

pub fn delete_imports(session: &str) {
    if !session.is_empty() {
        let _ = std::fs::remove_dir_all(all_imports_dir().join(session));
    }
}

pub fn imports_size(session: &str) -> u64 {
    let files = std::fs::read_dir(all_imports_dir().join(session)).into_iter().flatten().flatten();
    files.filter_map(|file| file.metadata().ok()).filter(|m| m.is_file()).map(|m| m.len()).sum()
}
