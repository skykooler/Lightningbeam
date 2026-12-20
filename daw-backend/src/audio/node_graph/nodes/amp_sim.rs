use crate::audio::midi::MidiEvent;
use crate::audio::node_graph::{AudioNode, NodeCategory, NodePort, Parameter, ParameterUnit, SignalType};
use crate::audio::node_graph::preset::{EmbeddedNamModel, NamEmbed};
use nam_ffi::NamModel;
use std::path::Path;

const PARAM_INPUT_GAIN: u32 = 0;
const PARAM_OUTPUT_GAIN: u32 = 1;
const PARAM_MIX: u32 = 2;
/// NAM A2 slimmable quality (0 = fastest, 1 = best). No effect on A1 models.
const PARAM_QUALITY: u32 = 3;

/// Guitar amp simulator node using Neural Amp Modeler (.nam) models.
pub struct AmpSimNode {
    name: String,
    input_gain: f32,
    output_gain: f32,
    mix: f32,
    quality: f32,

    model: Option<NamModel>,
    model_path: Option<String>,
    /// The `.nam` file's bytes, kept so the model can be embedded in a project or preset.
    /// `None` for bundled models.
    model_bytes: Option<std::sync::Arc<Vec<u8>>>,
    /// Attribution JSON (TONE3000 creator/license), carried through save and load.
    model_info: Option<String>,

    // Mono scratch buffers for NAM processing (NAM is mono-only)
    mono_in: Vec<f32>,
    mono_out: Vec<f32>,

    inputs: Vec<NodePort>,
    outputs: Vec<NodePort>,
    parameters: Vec<Parameter>,
}

impl AmpSimNode {
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();

        let inputs = vec![NodePort::new("Audio In", SignalType::Audio, 0)];
        let outputs = vec![NodePort::new("Audio Out", SignalType::Audio, 0)];

        let parameters = vec![
            Parameter::new(PARAM_INPUT_GAIN, "Input Gain", 0.0, 4.0, 1.0, ParameterUnit::Generic),
            Parameter::new(PARAM_OUTPUT_GAIN, "Output Gain", 0.0, 4.0, 1.0, ParameterUnit::Generic),
            Parameter::new(PARAM_MIX, "Mix", 0.0, 1.0, 1.0, ParameterUnit::Generic),
            Parameter::new(PARAM_QUALITY, "Quality", 0.0, 1.0, 1.0, ParameterUnit::Generic),
        ];

        Self {
            name,
            input_gain: 1.0,
            output_gain: 1.0,
            mix: 1.0,
            quality: 1.0,
            model: None,
            model_path: None,
            model_bytes: None,
            model_info: None,
            mono_in: Vec::new(),
            mono_out: Vec::new(),
            inputs,
            outputs,
            parameters,
        }
    }

    /// Make `model` the node's model. `bytes` (the `.nam` file) and `info` (attribution JSON) are
    /// kept so the model can be embedded in a project or preset later, even if the original file
    /// is moved or deleted. Bundled models pass `None`: they ship with the app.
    fn install(&mut self, mut model: NamModel, path: String, bytes: Option<Vec<u8>>, info: Option<String>) {
        model.set_max_buffer_size(1024);
        model.set_quality_scale(self.quality);
        self.model = Some(model);
        self.model_path = Some(path);
        self.model_bytes = bytes.map(std::sync::Arc::new);
        self.model_info = info;
    }

    /// Load a .nam model file. Call from the audio thread via command dispatch.
    pub fn load_model(&mut self, path: &str) -> Result<(), String> {
        let model_path = Path::new(path);
        let model = NamModel::from_file(model_path).map_err(|e| format!("{}", e))?;
        let bytes = std::fs::read(model_path).ok();
        self.install(model, path.to_string(), bytes, None);
        Ok(())
    }

    /// Load a bundled NAM model by name (e.g. "BossSD1").
    pub fn load_bundled_model(&mut self, name: &str) -> Result<(), String> {
        let model = super::bundled_models::load_bundled_model(name)
            .ok_or_else(|| format!("Unknown bundled model: {}", name))??;
        self.install(model, format!("bundled:{}", name), None, None);
        Ok(())
    }

    /// Load a .nam model from in-memory bytes (used when loading from a .lbins bundle).
    /// `zip_path` is the ZIP-relative path stored back in `model_path` for serialization.
    pub fn load_model_from_bytes(&mut self, zip_path: &str, bytes: &[u8]) -> Result<(), String> {
        let basename = std::path::Path::new(zip_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(zip_path);
        let model = nam_ffi::NamModel::from_bytes(basename, bytes).map_err(|e| format!("{}", e))?;
        self.install(model, zip_path.to_string(), Some(bytes.to_vec()), None);
        Ok(())
    }

    /// Load a model embedded in a project or preset. `model_ref` is the path or reference the node
    /// had when it was saved; it is kept so the node still reads the same afterwards.
    ///
    /// For a TONE3000 reference the model is also put back into the local model store, so the
    /// picker, tooltips and the "missing" check all see it on a machine that never downloaded it.
    pub fn load_embedded(&mut self, model_ref: &str, bytes: Vec<u8>, info: Option<String>) -> Result<(), String> {
        use crate::audio::node_graph::nam_cache;

        let model = NamModel::from_bytes(model_ref, &bytes).map_err(|e| format!("{}", e))?;
        if nam_cache::parse_ref(model_ref).is_some() {
            if let Err(e) = nam_cache::restore(model_ref, &bytes, info.as_deref()) {
                eprintln!("[AmpSim] Could not restore {model_ref} into the model store: {e}");
            }
        }
        self.install(model, model_ref.to_string(), Some(bytes), info);
        Ok(())
    }

    /// Load a TONE3000 model by reference (`tone3000:<tone>/<model>`) from the local store.
    ///
    /// The reference is kept as the node's model path even if the model is not available
    /// (or fails to load), so saving the project doesn't lose it. In that case the node
    /// has no model, passes audio through, and `is_model_missing()` returns true.
    pub fn load_tone3000_model(&mut self, reference: &str) -> Result<(), String> {
        use crate::audio::node_graph::nam_cache;

        self.model = None;
        self.model_bytes = None;
        self.model_info = None;
        self.model_path = Some(reference.to_string());

        if nam_cache::parse_ref(reference).is_none() {
            return Err(format!("Invalid TONE3000 model reference: {}", reference));
        }
        let path = nam_cache::resolve(reference)
            .ok_or_else(|| format!("TONE3000 model not downloaded: {}", reference))?;
        let model = NamModel::from_file(&path).map_err(|e| format!("{}", e))?;
        let bytes = std::fs::read(&path).ok();
        self.install(model, reference.to_string(), bytes, nam_cache::read_info_json(reference));
        Ok(())
    }

    /// The model file (and attribution) to store in a preset or project, if this node's model may
    /// be embedded under `mode`. Bundled models never are; TONE3000 ones only for [`NamEmbed::All`].
    pub fn embedded_model(&self, mode: NamEmbed) -> Option<EmbeddedNamModel> {
        use base64::{engine::general_purpose::STANDARD, Engine as _};
        if mode == NamEmbed::None {
            return None;
        }
        let path = self.model_path.as_deref()?;
        if path.starts_with("bundled:") {
            return None;
        }
        if mode == NamEmbed::Shareable && path.starts_with(crate::audio::node_graph::nam_cache::TONE3000_PREFIX) {
            return None;
        }
        let bytes = self.model_bytes.as_ref()?;
        Some(EmbeddedNamModel { data_base64: STANDARD.encode(bytes.as_slice()), info: self.model_info.clone() })
    }

    /// Load a model from any supported path form: `bundled:<name>`, `tone3000:<tone>/<model>`,
    /// or a filesystem path.
    pub fn load_model_ref(&mut self, model_ref: &str) -> Result<(), String> {
        if let Some(name) = model_ref.strip_prefix("bundled:") {
            self.load_bundled_model(name)
        } else if model_ref.starts_with(crate::audio::node_graph::nam_cache::TONE3000_PREFIX) {
            self.load_tone3000_model(model_ref)
        } else {
            self.load_model(model_ref)
        }
    }

    /// True if the node references a model (e.g. a TONE3000 one) that isn't loaded.
    pub fn is_model_missing(&self) -> bool {
        self.model_path.is_some() && self.model.is_none()
    }

    /// Get the loaded model path (for preset serialization).
    pub fn model_path(&self) -> Option<&str> {
        self.model_path.as_deref()
    }
}

impl AudioNode for AmpSimNode {
    fn category(&self) -> NodeCategory {
        NodeCategory::Effect
    }

    fn inputs(&self) -> &[NodePort] {
        &self.inputs
    }

    fn outputs(&self) -> &[NodePort] {
        &self.outputs
    }

    fn parameters(&self) -> &[Parameter] {
        &self.parameters
    }

    fn set_parameter(&mut self, id: u32, value: f32) {
        match id {
            PARAM_INPUT_GAIN => self.input_gain = value.clamp(0.0, 4.0),
            PARAM_OUTPUT_GAIN => self.output_gain = value.clamp(0.0, 4.0),
            PARAM_MIX => self.mix = value.clamp(0.0, 1.0),
            PARAM_QUALITY => {
                self.quality = value.clamp(0.0, 1.0);
                if let Some(ref mut model) = self.model {
                    model.set_quality_scale(self.quality);
                }
            }
            _ => {}
        }
    }

    fn get_parameter(&self, id: u32) -> f32 {
        match id {
            PARAM_INPUT_GAIN => self.input_gain,
            PARAM_OUTPUT_GAIN => self.output_gain,
            PARAM_MIX => self.mix,
            PARAM_QUALITY => self.quality,
            _ => 0.0,
        }
    }

    fn process(
        &mut self,
        inputs: &[&[f32]],
        outputs: &mut [&mut [f32]],
        _midi_inputs: &[&[MidiEvent]],
        _midi_outputs: &mut [&mut Vec<MidiEvent>],
        _sample_rate: u32,
    ) {
        if inputs.is_empty() || outputs.is_empty() {
            return;
        }

        let input = inputs[0];
        let output = &mut outputs[0];

        let frames = input.len() / 2;
        let output_frames = output.len() / 2;
        let frames_to_process = frames.min(output_frames);

        if let Some(ref mut model) = self.model {
            // Ensure scratch buffers are large enough
            if self.mono_in.len() < frames_to_process {
                self.mono_in.resize(frames_to_process, 0.0);
                self.mono_out.resize(frames_to_process, 0.0);
            }

            // Deinterleave stereo to mono (average L+R) and apply input gain
            for frame in 0..frames_to_process {
                let left = input[frame * 2];
                let right = input[frame * 2 + 1];
                self.mono_in[frame] = (left + right) * 0.5 * self.input_gain;
            }

            // Process through NAM model
            model.process(
                &self.mono_in[..frames_to_process],
                &mut self.mono_out[..frames_to_process],
            );

            // Apply output gain, mix wet/dry, copy mono back to stereo
            for frame in 0..frames_to_process {
                let dry = (input[frame * 2] + input[frame * 2 + 1]) * 0.5;
                let wet = self.mono_out[frame] * self.output_gain;
                let mixed = dry * (1.0 - self.mix) + wet * self.mix;
                output[frame * 2] = mixed;
                output[frame * 2 + 1] = mixed;
            }
        } else {
            // No model loaded — pass through unchanged
            let samples = frames_to_process * 2;
            output[..samples].copy_from_slice(&input[..samples]);
        }
    }

    fn reset(&mut self) {
        // No persistent filter state to reset
    }

    fn node_type(&self) -> &str {
        "AmpSim"
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn clone_node(&self) -> Box<dyn AudioNode> {
        // Cannot clone the NAM model (C++ pointer), so clone without model.
        // The model will need to be reloaded via command if needed.
        Box::new(Self {
            name: self.name.clone(),
            input_gain: self.input_gain,
            output_gain: self.output_gain,
            mix: self.mix,
            quality: self.quality,
            model: None,
            model_path: self.model_path.clone(),
            model_bytes: self.model_bytes.clone(),
            model_info: self.model_info.clone(),
            mono_in: Vec::new(),
            mono_out: Vec::new(),
            inputs: self.inputs.clone(),
            outputs: self.outputs.clone(),
            parameters: self.parameters.clone(),
        })
    }

    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::node_graph::nam_cache;

    #[test]
    fn tone3000_ref_survives_missing_and_loads_from_cache() {
        let dir = std::env::temp_dir().join(format!("lb-nam-cache-test-{}", std::process::id()));
        nam_cache::set_cache_dir(dir.clone());
        // set_cache_dir is first-call-wins process-wide; use whatever is active.
        let root = nam_cache::cache_dir();

        let mut node = AmpSimNode::new("amp");
        let reference = nam_cache::make_ref("t1", "m1");

        // Not cached: error, but the reference is kept and the node reports missing.
        assert!(node.load_model_ref(&reference).is_err());
        assert_eq!(node.model_path(), Some(reference.as_str()));
        assert!(node.is_model_missing());

        // Invalid refs never touch the filesystem.
        assert!(node.load_model_ref("tone3000:../x/y").is_err());

        // Cached: loads.
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../vendor/NeuralAudio/deps/NeuralAmpModelerCore/example_models/A2.nam");
        let dst = root.join("t1").join("m1.nam");
        std::fs::create_dir_all(dst.parent().unwrap()).unwrap();
        std::fs::copy(&src, &dst).unwrap();
        node.load_model_ref(&reference).unwrap();
        assert!(!node.is_model_missing());
        assert_eq!(node.model_path(), Some(reference.as_str()));

        let _ = std::fs::remove_dir_all(root.join("t1"));
    }

    fn a2_file() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../vendor/NeuralAudio/deps/NeuralAmpModelerCore/example_models/A2.nam")
    }

    /// Put the A2 test model into the model store under `tone/model`, with attribution.
    fn cache_a2(tone: &str, model: &str) -> String {
        std::fs::create_dir_all(nam_cache::path_for(tone, model).parent().unwrap()).unwrap();
        std::fs::copy(a2_file(), nam_cache::path_for(tone, model)).unwrap();
        std::fs::write(nam_cache::info_path(tone, model), r#"{"creator":"someone","license":"CC BY"}"#).unwrap();
        nam_cache::make_ref(tone, model)
    }

    fn cleanup(tone: &str) {
        let _ = std::fs::remove_dir_all(nam_cache::cache_dir().join(tone));
    }

    #[test]
    fn embedding_rules_by_mode() {
        // The user's own model file: embeddable for sharing and for projects, never for plain exports.
        let mut own = AmpSimNode::new("own");
        own.load_model(a2_file().to_str().unwrap()).unwrap();
        assert!(own.embedded_model(NamEmbed::None).is_none());
        assert!(own.embedded_model(NamEmbed::Shareable).is_some());
        assert!(own.embedded_model(NamEmbed::All).is_some());

        // Bundled models ship with the app: never embedded.
        let mut bundled = AmpSimNode::new("bundled");
        bundled.load_bundled_model("BossSD1").unwrap();
        for mode in [NamEmbed::None, NamEmbed::Shareable, NamEmbed::All] {
            assert!(bundled.embedded_model(mode).is_none(), "{mode:?}");
        }

        // TONE3000: only the user's own project (All), and attribution comes along.
        let reference = cache_a2("910", "911");
        let mut t3k = AmpSimNode::new("t3k");
        t3k.load_model_ref(&reference).unwrap();
        assert!(t3k.embedded_model(NamEmbed::None).is_none());
        assert!(t3k.embedded_model(NamEmbed::Shareable).is_none(), "TONE3000 models must never be shareable");
        let all = t3k.embedded_model(NamEmbed::All).expect("projects keep TONE3000 models");
        assert!(all.info.as_deref().unwrap().contains("CC BY"));
        cleanup("910");
    }

    #[test]
    fn embedded_model_loads_without_the_file_and_restores_the_store() {
        let reference = cache_a2("920", "921");
        let mut a = AmpSimNode::new("a");
        a.load_model_ref(&reference).unwrap();
        let embedded = a.embedded_model(NamEmbed::All).unwrap();
        // A different machine: nothing in the store.
        cleanup("920");
        assert!(nam_cache::resolve(&reference).is_none());

        use base64::{engine::general_purpose::STANDARD, Engine as _};
        let mut b = AmpSimNode::new("b");
        b.load_embedded(&reference, STANDARD.decode(&embedded.data_base64).unwrap(), embedded.info.clone()).unwrap();
        assert!(!b.is_model_missing());
        assert_eq!(b.model_path(), Some(reference.as_str()));
        // The store was refilled, so the UI's lookups (picker, tooltip, missing check) work.
        assert!(nam_cache::resolve(&reference).is_some());
        assert!(nam_cache::read_info_json(&reference).unwrap().contains("someone"));
        // ...and re-saving keeps embedding it.
        assert!(b.embedded_model(NamEmbed::All).is_some());
        cleanup("920");
    }

    /// "Save a copy without TONE3000 models": only TONE3000 models are stripped, the reference is
    /// kept, the user's own model stays, and the recipient gets a "missing" amp, not a broken file.
    #[test]
    fn stripped_copy_keeps_own_models_and_references_but_no_tone3000_data() {
        use crate::audio::node_graph::preset::GraphPreset;
        use crate::audio::node_graph::AudioGraph;

        let reference = cache_a2("940", "941");
        let mut graph = AudioGraph::new(48_000, 512);
        let mut t3k = AmpSimNode::new("tone3000 amp");
        t3k.load_model_ref(&reference).unwrap();
        let mut own = AmpSimNode::new("own amp");
        own.load_model(a2_file().to_str().unwrap()).unwrap();
        let mut bundled = AmpSimNode::new("bundled amp");
        bundled.load_bundled_model("BossSD1").unwrap();
        graph.add_node(Box::new(t3k));
        graph.add_node(Box::new(own));
        graph.add_node(Box::new(bundled));

        // The live count drives whether the menu offers the option.
        assert_eq!(graph.count_tone3000_models(), 1);

        let mut project = graph.to_preset_embedding("project", NamEmbed::All);
        assert_eq!(project.nodes.iter().filter(|n| n.nam_model_data.is_some()).count(), 2, "tone3000 + own embedded");
        assert_eq!(project.strip_tone3000_models(), 1);
        assert_eq!(project.strip_tone3000_models(), 0, "idempotent");

        let copy = GraphPreset::from_json(&project.to_json().unwrap()).unwrap();
        let with_data = copy.nodes.iter().filter(|n| n.nam_model_data.is_some()).count();
        assert_eq!(with_data, 1, "only the user's own model keeps its data");
        let t3k_node = copy.nodes.iter().find(|n| n.nam_model_path.as_deref() == Some(reference.as_str())).unwrap();
        assert!(t3k_node.nam_model_data.is_none(), "reference kept, model data gone");
        assert!(!copy.to_json().unwrap().contains("someone"), "attribution JSON for the stripped model must not linger either");

        // The recipient's machine has nothing in the store: the amp is "missing", not an error.
        cleanup("940");
        let restored = AudioGraph::from_preset(&copy, 48_000, 512, None, None).unwrap();
        let amps: Vec<&AmpSimNode> = restored
            .node_indices()
            .filter_map(|i| restored.get_node(i).and_then(|n| n.as_any().downcast_ref::<AmpSimNode>()))
            .collect();
        assert_eq!(amps.len(), 3);
        assert_eq!(amps.iter().filter(|a| a.is_model_missing()).count(), 1);
        assert_eq!(restored.count_tone3000_models(), 1, "the reference survives, so it can be re-downloaded");
        cleanup("940");
    }

    /// The same through a whole `Project`, the way "Save a Copy Without TONE3000 Models" does it:
    /// `prepare_for_save` writes presets with models embedded, then the clone is stripped. The
    /// project JSON of the copy must contain no TONE3000 model data, while the live project is
    /// untouched and the count (which drives the menu item) sees the model.
    #[test]
    fn project_level_strip_removes_tone3000_data_from_the_saved_json_only() {
        use crate::audio::project::Project;
        use crate::audio::track::TrackNode;

        let reference = cache_a2("950", "951");
        let mut project = Project::new(48_000);
        let midi = project.add_midi_track("lead".to_string(), None);
        let audio = project.add_audio_track("guitar".to_string(), None);
        let mut t3k = AmpSimNode::new("amp");
        t3k.load_model_ref(&reference).unwrap();
        let mut own = AmpSimNode::new("own");
        own.load_model(a2_file().to_str().unwrap()).unwrap();
        if let Some(TrackNode::Midi(t)) = project.get_track_mut(midi) {
            t.instrument_graph.add_node(Box::new(t3k));
        }
        if let Some(TrackNode::Audio(t)) = project.get_track_mut(audio) {
            t.effects_graph.add_node(Box::new(own));
        }

        assert_eq!(project.count_tone3000_models(), 1, "only the TONE3000 amp counts");

        project.prepare_for_save();
        let mut copy = project.clone();
        let full_json = serde_json::to_string(&copy).unwrap();
        assert!(full_json.matches("data_base64").count() >= 2, "a normal save embeds both models");

        assert_eq!(copy.strip_tone3000_models(), 1);
        let copy_json = serde_json::to_string(&copy).unwrap();
        assert_eq!(copy_json.matches("data_base64").count(), full_json.matches("data_base64").count() - 1,
            "exactly the TONE3000 model's data is gone; the user's own model stays");
        assert!(copy_json.contains(&reference), "the reference stays so the recipient can re-download");
        assert!(!copy_json.contains("someone"), "its attribution JSON goes with it");

        // The live project still has everything.
        assert_eq!(project.count_tone3000_models(), 1);
        cleanup("950");
    }

    #[test]
    fn project_roundtrip_survives_the_model_disappearing_but_shared_presets_leak_nothing() {
        use crate::audio::node_graph::AudioGraph;

        let reference = cache_a2("930", "931");
        let mut graph = AudioGraph::new(48_000, 512);
        let mut node = AmpSimNode::new("amp");
        node.load_model_ref(&reference).unwrap();
        graph.add_node(Box::new(node));

        let project = graph.to_preset_embedding("project", NamEmbed::All);
        assert!(project.nodes.iter().any(|n| n.nam_model_data.is_some()));
        for leaky in [graph.to_preset("export"), graph.to_preset_embedding("shared", NamEmbed::Shareable)] {
            assert!(leaky.nodes.iter().all(|n| n.nam_model_data.is_none()), "TONE3000 model leaked into a shareable preset");
            let json = leaky.to_json().unwrap();
            assert!(!json.contains("data_base64"));
        }

        // A saved project is JSON text: go through serialization like a real save/load does.
        let project = crate::audio::node_graph::preset::GraphPreset::from_json(&project.to_json().unwrap()).unwrap();

        // TONE3000 went away and the cache is empty: the project still plays.
        cleanup("930");
        let restored = AudioGraph::from_preset(&project, 48_000, 512, None, None).unwrap();
        let amp = restored
            .node_indices()
            .find_map(|i| restored.get_node(i).and_then(|n| n.as_any().downcast_ref::<AmpSimNode>()))
            .expect("amp node restored");
        assert!(!amp.is_model_missing());
        assert_eq!(amp.model_path(), Some(reference.as_str()));
        cleanup("930");
    }
}
