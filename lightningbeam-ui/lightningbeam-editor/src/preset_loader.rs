//! Loads instrument presets into tracks. Their samples can take seconds to decode, so that happens on a
//! thread, and the audio thread only swaps the finished graph in.

use daw_backend::audio::node_graph::{StoredGraph, TrackGraph};
use eframe::egui;
use lightningbeam_core::action::{Action, BackendContext, GraphToLoad};
use lightningbeam_core::document::Document;
use lightningbeam_core::layer::LayerTrait;
use std::collections::{HashMap, VecDeque};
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

enum Source {
    Preset(PathBuf),
    /// A track's earlier sound, for undo or redo
    Stored(StoredGraph),
}

struct Request {
    number: u64,
    layer_id: Uuid,
    /// Identifies the preset in the browser
    preset_id: String,
    source: Source,
    sample_rate: u32,
}

struct Loaded {
    number: u64,
    layer_id: Uuid,
    preset_id: String,
    result: Result<LoadedGraph, String>,
}

enum LoadedGraph {
    Preset(TrackGraph, String),
    Stored(TrackGraph),
}

/// Undos and redos that wait for a sound to load
struct WaitingSteps {
    layer_id: Uuid,
    /// The action executor's epoch when they were asked for: they're void once anything else is done
    epoch: u64,
    /// Whether each is an undo. The first is the one that needs the sound.
    steps: VecDeque<bool>,
}

/// Something to do now that a sound has loaded
pub enum Finished {
    Preset(LoadPresetAction),
    /// Do these undos (true) and redos, the first with this sound, or without if it couldn't be loaded
    Steps { graph: Option<TrackGraph>, epoch: u64, steps: VecDeque<bool> },
}

pub struct PresetLoader {
    requests: Sender<Request>,
    loaded: Receiver<Loaded>,
    pending: Pending,
    last_number: u64,
    waiting: Option<WaitingSteps>,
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
            for Request { number, layer_id, preset_id, source, sample_rate } in request_rx {
                // Skip those already replaced by another choice
                if latest.lock().unwrap().get(&layer_id).is_none_or(|latest| latest.number != number) {
                    continue;
                }
                let result = match source {
                    Source::Preset(path) => TrackGraph::load_preset(&path, preset_id.clone(), sample_rate)
                        .map(|(graph, name)| LoadedGraph::Preset(graph, name)),
                    Source::Stored(graph) => graph.load(sample_rate).map(LoadedGraph::Stored).map_err(|(_, e)| e),
                };
                if loaded_tx.send(Loaded { number, layer_id, preset_id, result }).is_err() {
                    break;
                }
                ctx.request_repaint();
            }
        });
        Self { requests, loaded, pending, last_number: 0, waiting: None, error: None }
    }

    /// Load a preset into a layer's track, instead of any it's still waiting for
    pub fn load(&mut self, layer_id: Uuid, preset_id: String, name: String, path: PathBuf, sample_rate: u32) {
        self.cancel_steps();
        self.request(layer_id, preset_id, name, Source::Preset(path), sample_rate);
    }

    fn request(&mut self, layer_id: Uuid, preset_id: String, name: String, source: Source, sample_rate: u32) {
        self.error = None;
        self.last_number += 1;
        self.pending.lock().unwrap().insert(layer_id, LoadingPreset { number: self.last_number, id: preset_id.clone(), name });
        let _ = self.requests.send(Request { number: self.last_number, layer_id, preset_id, source, sample_rate });
    }

    /// Load the sound that the first of these undos (true) or redos needs
    pub fn load_for_steps(&mut self, to_load: GraphToLoad, steps: VecDeque<bool>, epoch: u64, sample_rate: u32) {
        let GraphToLoad { layer_id, name, graph } = to_load;
        self.waiting = Some(WaitingSteps { layer_id, epoch, steps });
        let preset_id = graph.loaded_preset().unwrap_or_default().to_string();
        self.request(layer_id, preset_id, name, Source::Stored(graph), sample_rate);
    }

    /// If undos or redos are waiting, add one, or cancel the last if it's the opposite. Returns whether
    /// that was the case.
    pub fn add_step(&mut self, undo: bool, epoch: u64) -> bool {
        if self.waiting.as_ref().is_some_and(|waiting| waiting.epoch != epoch) {
            self.cancel_steps();
        }
        let Some(waiting) = &mut self.waiting else { return false };
        if waiting.steps.back() == Some(&!undo) {
            waiting.steps.pop_back();
            if waiting.steps.is_empty() {
                self.cancel_steps();
            }
        } else {
            waiting.steps.push_back(undo);
        }
        true
    }

    fn cancel_steps(&mut self) {
        if let Some(waiting) = self.waiting.take() {
            self.pending.lock().unwrap().remove(&waiting.layer_id);
        }
    }

    /// Forget everything that's loading. Returns whether there was anything.
    pub fn cancel_all(&mut self) -> bool {
        self.waiting = None;
        let mut pending = self.pending.lock().unwrap();
        let any = !pending.is_empty();
        pending.clear();
        any
    }

    pub fn is_loading(&self) -> bool {
        !self.pending.lock().unwrap().is_empty()
    }

    pub fn has_waiting_steps(&self) -> bool {
        self.waiting.is_some()
    }

    /// The preset a layer is waiting for
    pub fn loading(&self, layer_id: &Uuid) -> Option<LoadingPreset> {
        self.pending.lock().unwrap().get(layer_id).cloned()
    }

    /// What to do with the sounds that have finished loading. Call every frame.
    pub fn finished(&mut self, epoch: u64) -> Vec<Finished> {
        if self.waiting.as_ref().is_some_and(|waiting| waiting.epoch != epoch) {
            self.cancel_steps();
        }
        let mut finished = Vec::new();
        while let Ok(Loaded { number, layer_id, preset_id, result }) = self.loaded.try_recv() {
            let mut pending = self.pending.lock().unwrap();
            if pending.get(&layer_id).is_none_or(|latest| latest.number != number) {
                continue;
            }
            pending.remove(&layer_id);
            drop(pending);
            if let Some(WaitingSteps { epoch, steps, .. }) = self.waiting.take_if(|waiting| waiting.layer_id == layer_id) {
                let graph = match result {
                    Ok(LoadedGraph::Stored(graph)) => Some(graph),
                    _ => None,
                };
                finished.push(Finished::Steps { graph, epoch, steps });
                continue;
            }
            match result {
                Ok(LoadedGraph::Stored(_)) => {} // only asked for by steps
                Ok(LoadedGraph::Preset(graph, name)) => finished.push(Finished::Preset(LoadPresetAction {
                    layer_id,
                    name,
                    other: Some(StoredGraph::Loaded(graph)),
                    old_layer_name: None,
                })),
                Err(e) => {
                    eprintln!("Couldn't load preset {preset_id}: {e}");
                    self.error = Some((preset_id, e));
                }
            }
        }
        finished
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

    fn graph_to_load(&self) -> Option<GraphToLoad> {
        // Between undo and redo, the layer has its old name
        let name = self.old_layer_name.clone().unwrap_or_else(|| self.name.clone());
        Some(GraphToLoad { layer_id: self.layer_id, name, graph: self.other.as_ref()?.to_load()? })
    }

    fn set_loaded_graph(&mut self, graph: TrackGraph) {
        self.other = Some(StoredGraph::Loaded(graph));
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

    fn wait(loader: &mut PresetLoader, layer: &Uuid) -> Vec<Finished> {
        let mut actions = Vec::new();
        for _ in 0..500 {
            actions.extend(loader.finished(0));
            if loader.loading(layer).is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        actions
    }

    fn names(finished: &[Finished]) -> Vec<&str> {
        finished.iter().filter_map(|f| match f {
            Finished::Preset(action) => Some(action.name.as_str()),
            Finished::Steps { .. } => None,
        }).collect()
    }

    /// A bass that has to be loaded again
    fn stored(layer_id: Uuid) -> GraphToLoad {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../src/assets/instruments/synthesizers/bass.json");
        let (graph, name) = TrackGraph::load_preset(&path, "bass".into(), 48000).unwrap();
        GraphToLoad { layer_id, name, graph: StoredGraph::new(graph).to_load().unwrap() }
    }

    #[test]
    fn undos_wait_for_their_sound() {
        let mut loader = PresetLoader::new(&egui::Context::default());
        let layer = Uuid::new_v4();
        assert!(!loader.add_step(true, 0));
        loader.load_for_steps(stored(layer), [true].into(), 0, 48000);
        assert_eq!(loader.loading(&layer).map(|preset| preset.id).as_deref(), Some("bass"));
        assert!(loader.add_step(true, 0) && loader.add_step(true, 0) && loader.add_step(false, 0));
        match wait(&mut loader, &layer).as_slice() {
            [Finished::Steps { graph: Some(_), epoch: 0, steps }] => assert_eq!(steps, &[true, true]),
            _ => panic!("expected the steps"),
        }
        assert!(!loader.has_waiting_steps());
    }

    #[test]
    fn waiting_undos_are_canceled() {
        let mut loader = PresetLoader::new(&egui::Context::default());
        let layer = Uuid::new_v4();
        // By a redo
        loader.load_for_steps(stored(layer), [true].into(), 0, 48000);
        assert!(loader.add_step(false, 0));
        assert!(!loader.is_loading() && !loader.has_waiting_steps());
        // By another change to the project
        loader.load_for_steps(stored(layer), [true].into(), 0, 48000);
        assert!(loader.finished(1).is_empty());
        assert!(!loader.is_loading() && !loader.has_waiting_steps());
        // By choosing a preset
        loader.load_for_steps(stored(layer), [true].into(), 0, 48000);
        let organ = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../src/assets/instruments/keyboards/organ.json");
        loader.load(layer, "organ".into(), "Organ".into(), organ, 48000);
        assert!(!loader.has_waiting_steps());
        assert_eq!(names(&wait(&mut loader, &layer)), ["Organ"]);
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
        assert_eq!(names(&actions), ["Deep Bass"]);

        loader.load(layer, "missing".into(), "Missing".into(), dir.join("missing.json"), 48000);
        assert!(wait(&mut loader, &layer).is_empty());
        assert_eq!(loader.error.as_ref().map(|(id, _)| id.as_str()), Some("missing"));
    }
}
