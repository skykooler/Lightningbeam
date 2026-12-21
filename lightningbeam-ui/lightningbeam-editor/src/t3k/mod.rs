//! TONE3000 integration for the amp node: browse window, thumbnail cache, logo textures and
//! lookups of already-downloaded models.
//!
//! Terms that shape this module (https://www.tone3000.com/api/terms):
//! * models are only downloaded when the user picks one, never prefetched or bundled;
//! * projects store a `tone3000:<tone>/<model>` reference, never the model (see `nam_cache`);
//! * creator and license travel with every downloaded model (the `.json` sidecar);
//! * downloads and thumbnails are deleted on request when the user signs out.
//!
//! Mobile: the window has a full-screen touch layout. On iOS the sign-in page opens in a sheet over
//! the app, because an app that's sent to the background to show Safari can't answer the loopback
//! redirect. Tokens are in the Keychain there.

mod logo;
mod thumbs;
mod window;

pub use logo::mark_texture;
pub use window::Tone3000Window;

use daw_backend::audio::node_graph::nam_cache;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tone3000::CachedModelInfo;

/// The shared API client (tokens are shared by every window).
pub fn client() -> Arc<tone3000::Client> {
    static CLIENT: OnceLock<Arc<tone3000::Client>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            #[cfg(target_os = "ios")]
            let store = tone3000::TokenStore::keychain();
            #[cfg(not(target_os = "ios"))]
            let store = tone3000::TokenStore::new(
                tone3000::default_token_path()
                    .unwrap_or_else(|| std::env::temp_dir().join("lightningbeam-tone3000-tokens.json")),
            );
            Arc::new(tone3000::Client::new(tone3000::Config::lightningbeam(), store))
        })
        .clone()
}

// ------------------------------------------------- does the project use TONE3000 models?

static PROJECT_HAS_MODELS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether any amp in the open project uses a TONE3000 model. Kept fresh by a background poll
/// (`poll_project_models`), so it is cheap to read every frame. Decides whether "Save a Copy
/// Without TONE3000 Models" is offered.
pub fn project_has_tone3000_models() -> bool {
    PROJECT_HAS_MODELS.load(Ordering::Relaxed)
}

/// Poll state for [`poll_project_models`].
#[derive(Default)]
pub struct ProjectModelsPoll {
    last: Option<std::time::Instant>,
    in_flight: Arc<std::sync::atomic::AtomicBool>,
}

/// Ask the audio engine, at most every couple of seconds and off the UI thread, how many amps use a
/// TONE3000 model. `try_lock` means it never waits behind a save or another query.
pub fn poll_project_models(
    poll: &mut ProjectModelsPoll,
    controller: Option<&Arc<Mutex<daw_backend::EngineController>>>,
) {
    const EVERY: std::time::Duration = std::time::Duration::from_secs(2);
    let Some(controller) = controller else {
        PROJECT_HAS_MODELS.store(false, Ordering::Relaxed);
        return;
    };
    if poll.in_flight.load(Ordering::Relaxed) || poll.last.is_some_and(|t| t.elapsed() < EVERY) {
        return;
    }
    poll.last = Some(std::time::Instant::now());
    poll.in_flight.store(true, Ordering::Relaxed);
    let (controller, busy) = (controller.clone(), poll.in_flight.clone());
    std::thread::spawn(move || {
        if let Ok(mut c) = controller.try_lock() {
            if let Ok(n) = c.count_tone3000_models() {
                PROJECT_HAS_MODELS.store(n > 0, Ordering::Relaxed);
            }
        }
        busy.store(false, Ordering::Relaxed);
    });
}

// ------------------------------------------------------------------ cache bookkeeping

static GENERATION: AtomicU64 = AtomicU64::new(1);

/// Bumped whenever downloaded models appear or disappear, so UI caches can refresh.
pub fn cache_generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

fn bump_generation() {
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// Thumbnails are genuine cache (regenerable, bounded), so they live in the platform cache dir,
/// e.g. `~/.cache/lightningbeam/tone3000-thumbs`; the models themselves are user data.
pub(crate) fn thumbs_dir() -> PathBuf {
    directories::ProjectDirs::from("", "", "lightningbeam")
        .map(|d| d.cache_dir().to_path_buf())
        .unwrap_or_else(std::env::temp_dir)
        .join("tone3000-thumbs")
}

fn sidecar_path(model_file: &Path) -> PathBuf {
    model_file.with_extension("json")
}

/// A model in the local cache, with its attribution if the sidecar is readable.
#[derive(Clone, Debug)]
pub struct CachedModel {
    pub reference: String,
    pub info: Option<CachedModelInfo>,
}

impl CachedModel {
    /// Short name for the node's model button.
    pub fn display_name(&self) -> String {
        self.info.as_ref().map(display_name).unwrap_or_else(|| self.reference.clone())
    }
}

/// Make UI lookups of the model store (`model_status`, `list_cached`) re-read it. Call after
/// something outside the UI changed the store, e.g. the backend restoring models from a project.
pub fn refresh_model_store_view() {
    bump_generation();
}

/// Label and TONE3000 reference for an amp node's saved model path (`bundled:<name>`,
/// `tone3000:<tone>/<model>` or a file path). The node editor uses this to restore a node's
/// display when it is rebuilt from backend state (e.g. reopening the editor), since only the path
/// survives in the backend.
pub fn model_display(path: &str) -> (String, Option<String>) {
    if let Some(name) = path.strip_prefix("bundled:") {
        return (name.to_string(), None);
    }
    if let Some((tone, _)) = nam_cache::parse_ref(path) {
        let name = model_status(path)
            .info
            .as_ref()
            .map(display_name)
            .unwrap_or_else(|| format!("TONE3000 #{tone}"));
        return (name, Some(path.to_string()));
    }
    let name = Path::new(path)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string());
    (name, None)
}

/// Name shown for a model: the tone title (the model name only if there is no title).
pub fn display_name(info: &CachedModelInfo) -> String {
    if info.tone_title.is_empty() { info.model_name.clone() } else { info.tone_title.clone() }
}

/// Record the attribution for a freshly downloaded model.
pub(crate) fn write_sidecar(info: &CachedModelInfo) -> std::io::Result<()> {
    let model = nam_cache::path_for(&info.tone_id.to_string(), &info.model_id.to_string());
    let json = serde_json::to_string_pretty(info).map_err(std::io::Error::other)?;
    std::fs::write(sidecar_path(&model), json)?;
    bump_generation();
    Ok(())
}

fn read_info(reference: &str) -> Option<CachedModelInfo> {
    let (tone, model) = nam_cache::parse_ref(reference)?;
    let text = std::fs::read_to_string(sidecar_path(&nam_cache::path_for(tone, model))).ok()?;
    serde_json::from_str(&text).ok()
}

/// What the UI needs to know about a `tone3000:` reference on a node.
#[derive(Clone, Debug)]
pub struct ModelStatus {
    /// The `.nam` file is in the cache (otherwise the node is silent until re-downloaded).
    pub present: bool,
    pub info: Option<CachedModelInfo>,
}

/// Status of a reference, memoized until the cache changes (safe to call every frame).
pub fn model_status(reference: &str) -> ModelStatus {
    static MEMO: Mutex<Option<(u64, HashMap<String, ModelStatus>)>> = Mutex::new(None);
    let gen = cache_generation();
    let mut guard = MEMO.lock().unwrap();
    let (memo_gen, map) = guard.get_or_insert_with(|| (gen, HashMap::new()));
    if *memo_gen != gen {
        *memo_gen = gen;
        map.clear();
    }
    map.entry(reference.to_string())
        .or_insert_with(|| ModelStatus { present: nam_cache::resolve(reference).is_some(), info: read_info(reference) })
        .clone()
}

/// Every model currently in the cache, sorted by name.
pub fn list_cached() -> Vec<CachedModel> {
    let mut out = Vec::new();
    let Ok(tones) = std::fs::read_dir(nam_cache::cache_dir()) else { return out };
    for tone in tones.flatten() {
        let Ok(files) = std::fs::read_dir(tone.path()) else { continue };
        for f in files.flatten() {
            let path = f.path();
            if path.extension().and_then(|e| e.to_str()) != Some("nam") {
                continue;
            }
            let (Some(t), Some(m)) = (
                tone.file_name().to_str().map(str::to_string),
                path.file_stem().and_then(|s| s.to_str()).map(str::to_string),
            ) else {
                continue;
            };
            let reference = nam_cache::make_ref(&t, &m);
            if nam_cache::parse_ref(&reference).is_some() {
                out.push(CachedModel { info: read_info(&reference), reference });
            }
        }
    }
    out.sort_by_key(|m| m.display_name().to_lowercase());
    out
}

/// Delete every downloaded model and cached thumbnail (used on sign-out when requested).
/// Only touches numeric tone directories inside the model cache and the thumbnail directory.
pub fn delete_downloads() {
    if let Ok(tones) = std::fs::read_dir(nam_cache::cache_dir()) {
        for tone in tones.flatten() {
            let numeric = tone.file_name().to_str().is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()));
            if numeric && tone.path().is_dir() {
                let _ = std::fs::remove_dir_all(tone.path());
            }
        }
    }
    thumbs::clear();
    bump_generation();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_display_restores_a_label_for_every_kind_of_saved_path() {
        // Bundled and file models: the name, no TONE3000 reference.
        assert_eq!(model_display("bundled:BossSD1"), ("BossSD1".to_string(), None));
        assert_eq!(model_display("/home/me/amps/My Amp.nam"), ("My Amp".to_string(), None));
        assert_eq!(model_display("relative.nam"), ("relative".to_string(), None));

        // TONE3000: the reference is kept (it is what drives the mark and tooltip)...
        let reference = nam_cache::make_ref("424242", "7");
        let (name, kept) = model_display(&reference);
        assert_eq!(kept.as_deref(), Some(reference.as_str()));
        // ...and with nothing known about it yet the label is still meaningful.
        assert_eq!(name, "TONE3000 #424242");

        // With attribution in the store, the tone's title is used.
        let dir = nam_cache::cache_dir().join("424242");
        std::fs::create_dir_all(&dir).unwrap();
        let info = CachedModelInfo {
            tone_id: 424242,
            model_id: 7,
            tone_title: "Marshall Silver Jubilee 2555 1987 - Drive".into(),
            model_name: "standard".into(),
            creator: "someone".into(),
            license: "CC BY".into(),
            tone_url: None,
            architecture_version: Some("2".into()),
        };
        std::fs::write(nam_cache::info_path("424242", "7"), serde_json::to_string(&info).unwrap()).unwrap();
        refresh_model_store_view(); // the memoized lookup above predates the file
        assert_eq!(model_display(&reference).0, "Marshall Silver Jubilee 2555 1987 - Drive");
        let _ = std::fs::remove_dir_all(dir);
        refresh_model_store_view();
    }

    #[test]
    fn display_name_prefers_tone_title() {
        let mut info = CachedModelInfo {
            tone_id: 1,
            model_id: 2,
            tone_title: "Plexi".into(),
            model_name: "Plexi standard".into(),
            creator: "bob".into(),
            license: "CC BY".into(),
            tone_url: None,
            architecture_version: Some("2".into()),
        };
        assert_eq!(display_name(&info), "Plexi");
        info.tone_title.clear();
        assert_eq!(display_name(&info), "Plexi standard");
    }
}
