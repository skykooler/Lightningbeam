//! Loads instrument presets into tracks. Their samples can take seconds to decode, so that happens on a
//! thread, and the audio thread only swaps the finished graph in.

use daw_backend::audio::node_graph::{StoredGraph, TrackGraph};
use eframe::egui;
use lightningbeam_core::action::{Action, BackendContext};
use lightningbeam_core::document::Document;
use lightningbeam_core::layer::LayerTrait;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// A preset that a layer is waiting for
#[derive(Clone)]
pub struct LoadingPreset {
    number: u64,
    /// Identifies the preset in the browser
    pub id: String,
    pub name: String,
}

/// The last preset asked for, for each layer that's waiting for one
type Pending = Arc<Mutex<HashMap<Uuid, LoadingPreset>>>;

struct Request {
    number: u64,
    layer_id: Uuid,
    /// Identifies the preset in the browser
    preset_id: String,
    path: PathBuf,
    sample_rate: u32,
}

struct Loaded {
    number: u64,
    layer_id: Uuid,
    preset_id: String,
    result: Result<(TrackGraph, String), String>,
}

pub struct PresetLoader {
    requests: Sender<Request>,
    loaded: Receiver<Loaded>,
    pending: Pending,
    last_number: u64,
    /// The preset that last failed to load, and why
    pub error: Option<(String, String)>,
}

impl PresetLoader {
    pub fn new(ctx: &egui::Context) -> Self {
        let (requests, request_rx) = channel::<Request>();
        let (loaded_tx, loaded) = channel();
        let pending = Pending::default();
        let (ctx, latest) = (ctx.clone(), pending.clone());
        std::thread::spawn(move || {
            for Request { number, layer_id, preset_id, path, sample_rate } in request_rx {
                // Skip those already replaced by another choice
                if latest.lock().unwrap().get(&layer_id).is_none_or(|latest| latest.number != number) {
                    continue;
                }
                let result = TrackGraph::load_preset(&path, preset_id.clone(), sample_rate);
                if loaded_tx.send(Loaded { number, layer_id, preset_id, result }).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self { requests, loaded, pending, last_number: 0, error: None }
    }

    /// Load a preset into a layer's track, instead of any it's still waiting for
    pub fn load(&mut self, layer_id: Uuid, preset_id: String, name: String, path: PathBuf, sample_rate: u32) {
        self.error = None;
        self.last_number += 1;
        self.pending.lock().unwrap().insert(layer_id, LoadingPreset { number: self.last_number, id: preset_id.clone(), name });
        let _ = self.requests.send(Request { number: self.last_number, layer_id, preset_id, path, sample_rate });
    }

    /// The preset a layer is waiting for
    pub fn loading(&self, layer_id: &Uuid) -> Option<LoadingPreset> {
        self.pending.lock().unwrap().get(layer_id).cloned()
    }

    /// The actions that put presets that have finished loading in their tracks. Call every frame.
    pub fn finished(&mut self) -> Vec<LoadPresetAction> {
        let mut actions = Vec::new();
        while let Ok(Loaded { number, layer_id, preset_id, result }) = self.loaded.try_recv() {
            let mut pending = self.pending.lock().unwrap();
            if pending.get(&layer_id).is_none_or(|latest| latest.number != number) {
                continue;
            }
            pending.remove(&layer_id);
            match result {
                Ok((graph, name)) => actions.push(LoadPresetAction {
                    layer_id,
                    name,
                    other: Some(StoredGraph::Loaded(graph)),
                    old_layer_name: None,
                }),
                Err(e) => {
                    eprintln!("Couldn't load preset {preset_id}: {e}");
                    self.error = Some((preset_id, e));
                }
            }
        }
        actions
    }
}

/// Replaces a track's sound with a preset's
pub struct LoadPresetAction {
    layer_id: Uuid,
    /// The preset's name
    name: String,
    /// The graph that's not in the track: the preset's before this is done, the track's old one after
    other: Option<StoredGraph>,
    /// The layer's name, if it was changed to the preset's
    old_layer_name: Option<String>,
}

impl LoadPresetAction {
    fn swap(&mut self, backend: &mut BackendContext) -> Result<(), String> {
        let track_id = *backend.layer_to_track_map.get(&self.layer_id).ok_or("Track not found")?;
        let controller = backend.audio_controller.as_mut().ok_or("Audio controller not available")?;
        let graph = match self.other.take().ok_or("The other sound is gone")?.load(controller.sample_rate()) {
            Ok(graph) => graph,
            Err((stored, e)) => {
                self.other = Some(stored);
                return Err(e);
            }
        };
        self.other = Some(StoredGraph::new(controller.swap_graph(track_id, graph)?));
        Ok(())
    }
}

impl Action for LoadPresetAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        // Name the layer after its sound, unless the user has named it
        if let Some(layer) = document.get_layer_mut(&self.layer_id) {
            if !layer.has_custom_name() {
                self.old_layer_name = Some(layer.name().to_string());
                layer.set_name(self.name.clone());
            }
        }
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        if let (Some(name), Some(layer)) = (self.old_layer_name.take(), document.get_layer_mut(&self.layer_id)) {
            layer.set_name(name);
        }
        Ok(())
    }

    fn description(&self) -> String {
        format!("Load preset {}", self.name)
    }

    fn replaces_node_graph(&self) -> bool {
        true
    }

    fn execute_backend(&mut self, backend: &mut BackendContext, _document: &Document) -> Result<(), String> {
        self.swap(backend)
    }

    fn rollback_backend(&mut self, backend: &mut BackendContext, _document: &Document) -> Result<(), String> {
        self.swap(backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(loader: &mut PresetLoader, layer: &Uuid) -> Vec<LoadPresetAction> {
        let mut actions = Vec::new();
        for _ in 0..500 {
            actions.extend(loader.finished());
            if loader.loading(layer).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        actions
    }

    #[test]
    fn only_the_last_choice_is_loaded_and_errors_are_kept() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../src/assets/instruments");
        let mut loader = PresetLoader::new(&egui::Context::default());
        let layer = Uuid::new_v4();
        loader.load(layer, "organ".into(), "Organ".into(), dir.join("keyboards/organ.json"), 48000);
        loader.load(layer, "bass".into(), "Deep Bass".into(), dir.join("synthesizers/bass.json"), 48000);
        assert_eq!(loader.loading(&layer).map(|preset| preset.id).as_deref(), Some("bass"));
        let actions = wait(&mut loader, &layer);
        assert_eq!(actions.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Deep Bass"]);

        loader.load(layer, "missing".into(), "Missing".into(), dir.join("missing.json"), 48000);
        assert!(wait(&mut loader, &layer).is_empty());
        assert_eq!(loader.error.as_ref().map(|(id, _)| id.as_str()), Some("missing"));
    }
}
