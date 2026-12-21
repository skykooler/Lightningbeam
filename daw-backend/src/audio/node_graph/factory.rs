//! The presets that come with the app, and references to their samples. The app's folder differs between
//! computers, and on iOS changes with every update, so files refer to these samples as `factory:<path>`,
//! relative to the presets' folder.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub const FACTORY_PREFIX: &str = "factory:";

/// The folder with the factory presets
pub fn factory_presets_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        [
            // Installed location (Linux packages / AppImage)
            Some(PathBuf::from("/usr/share/lightningbeam-editor/presets")),
            // Next to the binary (AppImage / portable / iOS)
            std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("presets"))),
            // Development
            Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/assets/instruments")),
        ]
        .into_iter()
        .flatten()
        .filter_map(|dir| dir.canonicalize().ok())
        .find(|dir| dir.is_dir())
    })
    .as_deref()
}

/// How to refer to a file in something that's saved
pub(super) fn to_reference(path: &str) -> String {
    match factory_presets_dir().and_then(|dir| Path::new(path).strip_prefix(dir).ok()) {
        Some(relative) => format!("{FACTORY_PREFIX}{}", relative.to_string_lossy().replace('\\', "/")),
        None => path.to_string(),
    }
}

/// The path of a file referred to with `to_reference`, if it's a factory one
pub(super) fn resolve(reference: &str) -> Option<PathBuf> {
    Some(factory_presets_dir()?.join(reference.strip_prefix(FACTORY_PREFIX)?))
}
