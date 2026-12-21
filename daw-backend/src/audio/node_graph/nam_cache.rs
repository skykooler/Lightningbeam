//! Local store of NAM models downloaded from TONE3000.
//!
//! An AmpSim node refers to such a model by a *reference* of the form
//! `tone3000:<tone_id>/<model_id>` and resolves it against this directory. The downloader (in
//! the editor) fills it; this module only maps references to files and never touches the network.
//!
//! The user's project file also embeds the model (so it opens anywhere, offline, even if TONE3000
//! is gone), and loading such a project `restore`s the model here. TONE3000's terms forbid
//! redistribution, so models are embedded only in the user's own project — never in presets,
//! `.lbins` bundles or exports (see `NamEmbed`).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// Prefix of a TONE3000 model reference stored in a node's model path.
pub const TONE3000_PREFIX: &str = "tone3000:";

static CACHE_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Set the cache directory. Only the first call has any effect; the editor
/// should call this at startup, before any project is loaded.
pub fn set_cache_dir(dir: PathBuf) {
    let _ = CACHE_DIR.set(dir);
}

/// The cache directory: the one passed to [`set_cache_dir`], else an
/// XDG-style default under the user's cache directory.
pub fn cache_dir() -> PathBuf {
    CACHE_DIR.get_or_init(default_cache_dir).clone()
}

/// Default location. This is the user's *data* directory, not a cache directory: projects
/// depend on these files, and cache cleaners must not delete them.
fn default_cache_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from)
    } else if cfg!(any(target_os = "macos", target_os = "ios")) {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"))
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
    };
    base.unwrap_or_else(std::env::temp_dir)
        .join("lightningbeam")
        .join("nam-tone3000")
}

/// Attribution file stored next to a model: `<model_id>.json`.
pub fn info_path(tone_id: &str, model_id: &str) -> PathBuf {
    cache_dir().join(tone_id).join(format!("{model_id}.json"))
}

/// The attribution JSON for a reference, as written when the model was downloaded.
pub fn read_info_json(reference: &str) -> Option<String> {
    let (tone, model) = parse_ref(reference)?;
    std::fs::read_to_string(info_path(tone, model)).ok()
}

/// Put a model (e.g. restored from a project) into the cache so the rest of the app, which looks
/// models up by reference, finds it. Never overwrites an existing file.
pub fn restore(reference: &str, bytes: &[u8], info_json: Option<&str>) -> std::io::Result<()> {
    let Some((tone, model)) = parse_ref(reference) else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a tone3000 reference"));
    };
    let path = path_for(tone, model);
    if !path.exists() {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, bytes)?;
    }
    if let Some(info) = info_json {
        let info_file = info_path(tone, model);
        if !info_file.exists() {
            std::fs::write(info_file, info)?;
        }
    }
    Ok(())
}

/// Parse `tone3000:<tone_id>/<model_id>` into `(tone_id, model_id)`.
/// Ids must be non-empty and made only of `[A-Za-z0-9_-]`, so a reference read
/// from a project file can never escape the cache directory.
pub fn parse_ref(reference: &str) -> Option<(&str, &str)> {
    let rest = reference.strip_prefix(TONE3000_PREFIX)?;
    let (tone, model) = rest.split_once('/')?;
    let ok = |s: &str| {
        !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    (ok(tone) && ok(model)).then_some((tone, model))
}

/// Build a reference string for a tone/model pair.
pub fn make_ref(tone_id: &str, model_id: &str) -> String {
    format!("{TONE3000_PREFIX}{tone_id}/{model_id}")
}

/// Where the `.nam` file for a reference lives (it may not exist yet).
pub fn path_for(tone_id: &str, model_id: &str) -> PathBuf {
    cache_dir().join(tone_id).join(format!("{model_id}.nam"))
}

/// The cached file for a reference, if the reference is valid and the file exists.
pub fn resolve(reference: &str) -> Option<PathBuf> {
    let (tone, model) = parse_ref(reference)?;
    let path = path_for(tone, model);
    Path::new(&path).is_file().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_refs() {
        assert_eq!(parse_ref("tone3000:123/456"), Some(("123", "456")));
        assert_eq!(parse_ref(&make_ref("a-b_c", "9")), Some(("a-b_c", "9")));
    }

    #[test]
    fn rejects_bad_refs() {
        for bad in [
            "bundled:BossSD1",
            "tone3000:",
            "tone3000:123",
            "tone3000:123/",
            "tone3000:/456",
            "tone3000:../etc/passwd",
            "tone3000:1/../2",
            "tone3000:1/2/3",
            "tone3000:1\\2/3",
        ] {
            assert_eq!(parse_ref(bad), None, "{bad}");
        }
    }
}
