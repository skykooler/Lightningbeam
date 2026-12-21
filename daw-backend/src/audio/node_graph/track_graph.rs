//! A track's whole graph as one thing, to load it outside the audio thread, swap it with the track's
//! current one, and keep that for undo.

use super::nodes::{AmpSimNode, MultiSamplerNode, SimpleSamplerNode, SubtrackInputsNode, VoiceAllocatorNode};
use super::{AudioGraph, GraphPreset};
use std::path::Path;
use std::sync::Arc;

/// The largest number of frames the graphs process at once
const BUFFER_SIZE: usize = 8192;

pub struct TrackGraph {
    pub graph: Box<AudioGraph>,
    /// The track's `graph_is_default`
    pub is_default: bool,
}

impl std::fmt::Debug for TrackGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrackGraph").field("is_default", &self.is_default).finish_non_exhaustive()
    }
}

impl TrackGraph {
    /// Load a `.json` or `.lbins` preset with its samples and models, which can take seconds. `id` is what
    /// [`AudioGraph::loaded_preset`] will be. Also returns the preset's name.
    pub fn load_preset(path: &Path, id: String, sample_rate: u32) -> Result<(Self, String), String> {
        let (preset, assets) = if path.extension().is_some_and(|ext| ext == "lbins") {
            let (preset, assets) = super::lbins::load_lbins(path)?;
            (preset, Some(assets))
        } else {
            let json = std::fs::read_to_string(path).map_err(|e| format!("Failed to read preset file: {e}"))?;
            (GraphPreset::from_json(&json).map_err(|e| format!("Failed to parse preset: {e}"))?, None)
        };
        let base = if assets.is_some() { None } else { path.parent() };
        let mut graph = AudioGraph::from_preset(&preset, sample_rate, BUFFER_SIZE, base, assets.as_ref())?;
        graph.set_loaded_preset(Some(id));
        Ok((Self { graph: Box::new(graph), is_default: true }, preset.metadata.name))
    }
}

/// A graph that isn't in use, for undo. Decoded samples can take hundreds of MB, so if they can be read from
/// their files again, only their paths are kept.
pub enum StoredGraph {
    Loaded(TrackGraph),
    Saved { preset: Arc<GraphPreset>, is_default: bool },
}

impl StoredGraph {
    pub fn new(track_graph: TrackGraph) -> Self {
        if can_reload(&track_graph.graph) {
            Self::Saved { preset: Arc::new(track_graph.graph.to_preset_without_samples()), is_default: track_graph.is_default }
        } else {
            Self::Loaded(track_graph)
        }
    }

    /// Something to call `load` on elsewhere, if that has to read files. This one stays usable.
    pub fn to_load(&self) -> Option<Self> {
        match self {
            Self::Loaded(_) => None,
            Self::Saved { preset, is_default } => Some(Self::Saved { preset: preset.clone(), is_default: *is_default }),
        }
    }

    /// The graph's [`AudioGraph::loaded_preset`]
    pub fn loaded_preset(&self) -> Option<&str> {
        match self {
            Self::Loaded(track_graph) => track_graph.graph.loaded_preset(),
            Self::Saved { preset, .. } => preset.loaded_preset.as_deref(),
        }
    }

    /// Load it again if needed. Its nodes have the same ids as before.
    pub fn load(self, sample_rate: u32) -> Result<TrackGraph, (Self, String)> {
        match self {
            Self::Loaded(track_graph) => Ok(track_graph),
            Self::Saved { preset, is_default } => match AudioGraph::restore(&preset, sample_rate, BUFFER_SIZE) {
                Ok(graph) => Ok(TrackGraph { graph: Box::new(graph), is_default }),
                Err(e) => Err((Self::Saved { preset, is_default }, e)),
            },
        }
    }
}

/// Whether `to_preset_without_samples` keeps everything
fn can_reload(graph: &AudioGraph) -> bool {
    let readable = |path: Option<&str>| path.is_some_and(|path| Path::new(path).is_absolute() && Path::new(path).is_file());
    graph.node_indices().filter_map(|idx| graph.get_node(idx)).all(|node| {
        let node = node.as_any();
        if let Some(sampler) = node.downcast_ref::<SimpleSamplerNode>() {
            sampler.sample_len() == 0 || readable(sampler.get_sample_path())
        } else if let Some(sampler) = node.downcast_ref::<MultiSamplerNode>() {
            sampler.get_layers_info().iter().all(|layer| readable(layer.file_path.as_deref()))
        } else if let Some(voices) = node.downcast_ref::<VoiceAllocatorNode>() {
            can_reload(voices.template_graph())
        } else if let Some(amp) = node.downcast_ref::<AmpSimNode>() {
            // Its model may only exist inside the project
            amp.model_path().is_none()
        } else {
            // Which tracks its ports belong to isn't saved
            !node.is::<SubtrackInputsNode>()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::node_graph::nodes::create_node;
    use petgraph::stable_graph::NodeIndex;

    const RATE: u32 = 48000;

    fn graph(kinds: &[&str]) -> AudioGraph {
        let mut graph = AudioGraph::new(RATE, BUFFER_SIZE);
        for kind in kinds {
            graph.add_node(create_node(kind, RATE, BUFFER_SIZE).unwrap());
        }
        graph
    }

    fn ids(graph: &AudioGraph) -> Vec<usize> {
        graph.node_indices().map(|idx| idx.index()).collect()
    }

    fn store_and_load(graph: AudioGraph) -> (bool, TrackGraph) {
        let stored = StoredGraph::new(TrackGraph { graph: Box::new(graph), is_default: false });
        let saved = matches!(stored, StoredGraph::Saved { .. });
        (saved, stored.load(RATE).map_err(|(_, e)| e).unwrap())
    }

    #[test]
    fn restored_nodes_keep_their_ids() {
        let mut g = graph(&["MidiInput", "Gain", "Oscillator", "Gain", "AudioOutput"]);
        g.connect(NodeIndex::new(2), 0, NodeIndex::new(3), 0).unwrap();
        g.set_output_node(Some(NodeIndex::new(4)));
        g.get_node_mut(NodeIndex::new(3)).unwrap().set_parameter(0, 0.25);
        g.set_loaded_preset(Some("factory:a.json".into()));
        g.remove_node(NodeIndex::new(0));
        g.remove_node(NodeIndex::new(1));
        let (saved, restored) = store_and_load(g);
        assert!(saved);
        assert!(!restored.is_default);
        assert_eq!(ids(&restored.graph), [2, 3, 4]);
        assert_eq!(restored.graph.get_node(NodeIndex::new(3)).unwrap().get_parameter(0), 0.25);
        assert_eq!(restored.graph.to_preset("").connections.len(), 1);
        assert_eq!(restored.graph.to_preset("").output_node, Some(4));
        assert_eq!(restored.graph.loaded_preset(), Some("factory:a.json"));
    }

    #[test]
    fn samples_without_a_file_stay_loaded() {
        let mut g = graph(&["SimpleSampler"]);
        let sampler = g.get_node_mut(NodeIndex::new(0)).unwrap().as_any_mut().downcast_mut::<SimpleSamplerNode>().unwrap();
        sampler.set_sample(vec![0.5; 200_000], RATE as f32);
        let (saved, restored) = store_and_load(g);
        assert!(!saved);
        let sampler = restored.graph.get_node(NodeIndex::new(0)).unwrap().as_any().downcast_ref::<SimpleSamplerNode>().unwrap();
        assert_eq!(sampler.sample_len(), 200_000);
    }

    /// The factory presets load, and come back the same after being stored
    #[test]
    fn factory_presets_survive_undo() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/assets/instruments");
        for (path, has_samples) in [("synthesizers/bass.json", false), ("orchestral/timpani/timpani.json", true)] {
            let (loaded, name) = TrackGraph::load_preset(&dir.join(path), format!("factory:{path}"), RATE).unwrap();
            assert!(!name.is_empty());
            let json = |g: &AudioGraph| serde_json::to_value(g.to_preset_without_samples()).unwrap();
            let before = json(&loaded.graph);
            assert_eq!(before.to_string().contains(".mp3"), has_samples);
            let stored = StoredGraph::new(loaded);
            assert!(matches!(stored, StoredGraph::Saved { .. }), "{path}");
            let restored = stored.load(RATE).map_err(|(_, e)| e).unwrap();
            assert!(restored.is_default);
            assert_eq!(json(&restored.graph), before, "{path}");
        }
    }

    fn layers(graph: &AudioGraph) -> Vec<(Option<String>, usize)> {
        let mut found = Vec::new();
        for node in graph.node_indices().filter_map(|idx| graph.get_node(idx)) {
            if let Some(voices) = node.as_any().downcast_ref::<VoiceAllocatorNode>() {
                found.extend(layers(voices.template_graph()));
            } else if let Some(sampler) = node.as_any().downcast_ref::<MultiSamplerNode>() {
                found.extend(sampler.get_layers_info().iter().enumerate().map(|(i, info)| (info.file_path.clone(), sampler.layer_len(i))));
            }
        }
        found
    }

    fn save_and_open(graph: &AudioGraph) -> (String, AudioGraph) {
        let json = graph.to_preset_embedding("", super::super::preset::NamEmbed::All).to_json().unwrap();
        let graph = AudioGraph::from_preset(&GraphPreset::from_json(&json).unwrap(), RATE, BUFFER_SIZE, None, None).unwrap();
        (json, graph)
    }

    /// The app's folder moves when it's updated on iOS, and whenever the AppImage starts
    #[test]
    fn projects_find_factory_samples_after_the_app_moves() {
        let dir = super::super::factory_presets_dir().unwrap();
        let (loaded, _) = TrackGraph::load_preset(&dir.join("brass/trombone-section/trombone-section.json"), "".into(), RATE).unwrap();
        let before = layers(&loaded.graph);
        assert_eq!(before.len(), 18);
        let json = loaded.graph.to_preset_embedding("", super::super::preset::NamEmbed::All).to_json().unwrap();
        assert!(!json.contains(dir.to_str().unwrap()) && !json.contains("data_base64"));
        assert_eq!(json.matches("factory:brass/trombone-section/samples/").count(), 18);
        // As before format 1.1.0
        let moved = json.replace("factory:", "/tmp/.mount_LightnXyZ/usr/bin/presets/");
        let same = AudioGraph::from_preset(&GraphPreset::from_json(&json).unwrap(), RATE, BUFFER_SIZE, None, None).unwrap();
        assert_eq!(layers(&same), before);
        let opened = AudioGraph::from_preset(&GraphPreset::from_json(&moved).unwrap(), RATE, BUFFER_SIZE, None, None).unwrap();
        assert_eq!(layers(&opened), before);
    }

    #[test]
    fn projects_keep_large_samples_without_a_file_and_missing_ones() {
        let mut graph = graph(&["MultiSampler"]);
        let sampler = graph.get_node_mut(NodeIndex::new(0)).unwrap().as_any_mut().downcast_mut::<MultiSamplerNode>().unwrap();
        let once = super::super::nodes::LoopMode::OneShot;
        sampler.add_layer(None, vec![0.5; 200_000], 44100.0, 0, 60, 48, 0, 127, None, None, once);
        sampler.add_layer(Some("/missing.wav".into()), Vec::new(), 44100.0, 61, 127, 72, 0, 127, None, None, once);
        let expected = [(None, 200_000), (Some("/missing.wav".to_string()), 0)];
        let (_, opened) = save_and_open(&graph);
        assert_eq!(layers(&opened), expected);
        assert_eq!(layers(&save_and_open(&opened).1), expected);
    }

    /// Not a check: how long the largest preset takes. Run with --ignored --nocapture
    #[test]
    #[ignore]
    fn time_largest_preset() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/assets/instruments/guitar/acoustic-guitar/acoustic-guitar.json");
        let start = std::time::Instant::now();
        let (loaded, _) = TrackGraph::load_preset(&path, String::new(), RATE).unwrap();
        println!("left load {:?}", start.elapsed());
        let start = std::time::Instant::now();
        let stored = StoredGraph::new(loaded);
        println!("left store {:?}", start.elapsed());
        let start = std::time::Instant::now();
        let _ = stored.load(RATE);
        println!("left restore {:?}", start.elapsed());
    }
}
