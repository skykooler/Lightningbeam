//! The presets that come with the app, and references to their samples. The app's folder differs between
//! computers and kinds of package, and changes at every start of the AppImage and every update on iOS. So
//! projects and presets refer to these samples as `factory:<path>`, relative to the presets' folder.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const FACTORY_PREFIX: &str = "factory:";

/// The folder with the factory presets
pub fn factory_presets_dir() -> Option<&'static Path> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        [
            // Installed location (Linux packages / AppImage)
            Some(PathBuf::from("/usr/share/lightningbeam-editor/presets")),
            // Next to the binary (AppImage / portable / iOS)
            std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join("presets"))),
            // Where the app unpacks them (Android)
            cfg!(target_os = "android").then(|| std::env::var_os("HOME").map(|home| Path::new(&home).join("presets"))).flatten(),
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

/// How to refer to a sample file in something that's saved
pub(super) fn to_reference(path: &str) -> String {
    match factory_presets_dir().and_then(|dir| Path::new(path).strip_prefix(dir).ok()) {
        Some(relative) => format!("{FACTORY_PREFIX}{}", relative.to_string_lossy().replace('\\', "/")),
        None => path.to_string(),
    }
}

pub(super) fn is_factory_sample(path: &str) -> bool {
    to_reference(path).starts_with(FACTORY_PREFIX)
}

/// The path of the sample file that `reference` is to. Up to format 1.0.0, projects had absolute paths of
/// factory samples: if there's nothing there, this finds where the sample is now.
pub(super) fn find_sample(reference: &str) -> String {
    let Some(dir) = factory_presets_dir() else { return reference.to_string() };
    if let Some(relative) = reference.strip_prefix(FACTORY_PREFIX) {
        return dir.join(relative).to_string_lossy().into_owned();
    }
    if !Path::new(reference).exists() {
        // They're all at <category>/<preset>/samples/<name>, on any system
        let parts: Vec<&str> = reference.split(['/', '\\']).collect();
        if let [.., category, preset, "samples", name] = parts.as_slice() {
            let found = dir.join(category).join(preset).join("samples").join(name);
            if found.is_file() {
                return found.to_string_lossy().into_owned();
            }
        }
    }
    reference.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every sample that has been in a release. Projects refer to them, so they can't be renamed, moved or
    /// removed. Add new ones to the list.
    const SAMPLES: &str = include_str!("factory_samples.txt");

    #[test]
    fn released_samples_are_still_there() {
        let dir = factory_presets_dir().unwrap();
        for sample in SAMPLES.lines() {
            assert!(dir.join(sample).is_file(), "{sample} is gone, which silences notes in projects that use it");
        }
        let mut found = Vec::new();
        let mut dirs = vec![dir.to_path_buf()];
        while let Some(next) = dirs.pop() {
            for path in std::fs::read_dir(next).unwrap().map(|entry| entry.unwrap().path()) {
                if path.is_dir() {
                    dirs.push(path);
                } else if !path.extension().is_some_and(|ext| ext == "json" || ext == "md") {
                    found.push(path.strip_prefix(dir).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        for sample in found {
            assert!(SAMPLES.lines().any(|line| line == sample), "add {sample} to factory_samples.txt");
            // For `find_sample`
            assert!(matches!(sample.split('/').collect::<Vec<_>>()[..], [_, _, "samples", _]), "{sample} isn't in <category>/<preset>/samples");
        }
    }

    #[test]
    fn factory_samples_are_found_from_any_install() {
        let expected = factory_presets_dir().unwrap().join("brass/trombone-section/samples/A2.mp3");
        for root in [
            "/usr/share/lightningbeam-editor/presets/",
            "/tmp/.mount_LightnXyZ/usr/bin/presets/",
            "/private/var/containers/Bundle/Application/0A9EA957/Lightningbeam.app/presets/",
            "/home/someone/lightningbeam/src/assets/instruments/",
            FACTORY_PREFIX,
        ] {
            assert_eq!(Path::new(&find_sample(&format!("{root}brass/trombone-section/samples/A2.mp3"))), expected);
        }
        assert_eq!(Path::new(&find_sample(r"C:\Program Files\Lightningbeam\presets\brass\trombone-section\samples\A2.mp3")), expected);
        assert_eq!(to_reference(expected.to_str().unwrap()), "factory:brass/trombone-section/samples/A2.mp3");
        for other in ["/home/someone/A2.mp3", "/home/someone/mine/samples/A2.mp3", "A2.mp3", ""] {
            assert_eq!(find_sample(other), other);
            assert!(!is_factory_sample(other));
        }
    }
}
