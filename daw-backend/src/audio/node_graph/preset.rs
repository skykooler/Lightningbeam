use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use super::nodes::LoopMode;

/// Sample data for preset serialization
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SampleData {
    #[serde(rename = "simple_sampler")]
    SimpleSampler {
        #[serde(skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        embedded_data: Option<EmbeddedSampleData>,
        /// MIDI note that plays the sample at its original pitch
        #[serde(default, skip_serializing_if = "Option::is_none")]
        root_note: Option<u8>,
    },
    #[serde(rename = "multi_sampler")]
    MultiSampler { layers: Vec<LayerData> },
}

/// Embedded sample data (base64-encoded for JSON compatibility)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddedSampleData {
    /// Base64-encoded audio samples (f32 little-endian)
    pub data_base64: String,
    /// Original sample rate
    pub sample_rate: u32,
}

/// A NAM model stored inside a preset or project (base64 of the `.nam` file), so it survives the
/// original file moving and, for projects, the model's source going away.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddedNamModel {
    /// Base64 of the `.nam` file.
    pub data_base64: String,
    /// Attribution/provenance JSON (creator, license, source URL...), kept opaque here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<String>,
}

/// Which amp models `AudioGraph::to_preset_embedding` stores inside the preset.
///
/// Bundled models are never embedded (they ship with the app).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamEmbed {
    /// Paths/references only. For anything that might be shared or that the UI re-reads.
    None,
    /// The user's own models (files they loaded), but never TONE3000 ones: their terms forbid
    /// redistribution. For presets the user chose to include models in.
    Shareable,
    /// Every non-bundled model, TONE3000 included. Only for the user's own project file,
    /// which is their archive.
    All,
}

/// Layer data for MultiSampler
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LayerData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedded_data: Option<EmbeddedSampleData>,
    pub key_min: u8,
    pub key_max: u8,
    pub root_key: u8,
    pub velocity_min: u8,
    pub velocity_max: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loop_start: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub loop_end: Option<usize>,
    #[serde(default = "default_loop_mode")]
    pub loop_mode: LoopMode,
}

fn default_loop_mode() -> LoopMode {
    LoopMode::OneShot
}

/// Serializable representation of a node graph preset
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GraphPreset {
    /// Preset metadata
    pub metadata: PresetMetadata,

    /// Nodes in the graph
    pub nodes: Vec<SerializedNode>,

    /// Connections between nodes
    pub connections: Vec<SerializedConnection>,

    /// Which node indices are MIDI targets
    pub midi_targets: Vec<u32>,

    /// Which node index is the audio output (None if not set)
    pub output_node: Option<u32>,

    /// Frontend-only group definitions (backend stores opaquely, does not interpret)
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<SerializedGroup>,

    /// Which preset the graph was loaded from (see `AudioGraph::loaded_preset`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loaded_preset: Option<String>,
}

/// Metadata about the preset
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresetMetadata {
    /// Preset name
    pub name: String,

    /// Description of what the preset sounds like
    #[serde(default)]
    pub description: String,

    /// Preset author
    #[serde(default)]
    pub author: String,

    /// Preset version (for compatibility)
    #[serde(default = "default_version")]
    pub version: u32,

    /// Tags for categorization (e.g., "bass", "lead", "pad")
    #[serde(default)]
    pub tags: Vec<String>,
}

fn default_version() -> u32 {
    1
}

/// Serialized keyframe for AutomationInput nodes
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializedKeyframe {
    pub time: f64,
    pub value: f32,
    pub interpolation: String,
    pub ease_out: (f32, f32),
    pub ease_in: (f32, f32),
}

/// Serialized node representation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializedNode {
    /// Unique ID (node index in the graph)
    pub id: u32,

    /// Node type (e.g., "Oscillator", "Filter", "ADSR")
    pub node_type: String,

    /// Parameter values (param_id -> value)
    pub parameters: HashMap<u32, f32>,

    /// UI position (for visual editor)
    #[serde(default)]
    pub position: (f32, f32),

    /// For VoiceAllocator nodes: the nested template graph
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_graph: Option<Box<GraphPreset>>,

    /// For sampler nodes: loaded sample data
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_data: Option<SampleData>,

    /// For Script nodes: BeamDSP source code
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script_source: Option<String>,

    /// For AmpSim nodes: path to the .nam model file
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nam_model_path: Option<String>,

    /// For AmpSim nodes: the model file itself, when embedded (see [`NamEmbed`]).
    /// Preferred over `nam_model_path` on load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nam_model_data: Option<EmbeddedNamModel>,

    /// For dynamic-port nodes (Mixer, SubtrackInputs): saved port count so ports
    /// round-trip correctly through save/load independent of connection order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub num_ports: Option<u32>,

    /// For SubtrackInputs: ordered port names (one per subtrack slot).
    /// Allows the UI to display actual track names on the node's output ports.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub port_names: Vec<String>,

    /// For AutomationInput nodes: user-visible display name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub automation_display_name: Option<String>,

    /// For AutomationInput nodes: saved keyframes
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub automation_keyframes: Vec<SerializedKeyframe>,
}

/// Serialized group definition (frontend-only visual grouping, stored opaquely by backend)
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SerializedGroup {
    pub id: u32,
    pub name: String,
    pub member_nodes: Vec<u32>,
    pub position: (f32, f32),
    pub boundary_inputs: Vec<SerializedBoundaryConnection>,
    pub boundary_outputs: Vec<SerializedBoundaryConnection>,
    /// Parent group ID for nested groups (None = top-level group)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_group_id: Option<u32>,
}

impl SerializedGroup {
    /// Forget nodes that were removed from the graph, dropping groups left empty.
    /// Node ids get reused, so a stale id would pull an unrelated node into the group.
    pub fn forget_nodes(groups: &mut Vec<SerializedGroup>, removed: &[u32]) {
        groups.retain_mut(|group| {
            let had_members = !group.member_nodes.is_empty();
            group.member_nodes.retain(|id| !removed.contains(id));
            for boundary in [&mut group.boundary_inputs, &mut group.boundary_outputs] {
                boundary.retain(|c| !removed.contains(&c.external_node) && !removed.contains(&c.internal_node));
            }
            !(had_members && group.member_nodes.is_empty())
        });
    }
}

/// Serialized boundary connection for group definitions
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SerializedBoundaryConnection {
    pub external_node: u32,
    pub external_port: usize,
    pub internal_node: u32,
    pub internal_port: usize,
    pub port_name: String,
    /// Signal type as string ("Audio", "Midi", "CV")
    pub data_type: String,
}

/// Serialized connection between nodes
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SerializedConnection {
    /// Source node ID
    pub from_node: u32,

    /// Source port index
    pub from_port: usize,

    /// Destination node ID
    pub to_node: u32,

    /// Destination port index
    pub to_port: usize,
}

impl GraphPreset {
    /// Remove the embedded model from every TONE3000 amp node, keeping the `tone3000:` reference
    /// (so whoever opens the result is offered a download instead of getting a silent amp).
    /// Recurses into VoiceAllocator templates. Returns how many models were removed.
    pub fn strip_tone3000_models(&mut self) -> usize {
        let mut removed = 0;
        for node in &mut self.nodes {
            let is_tone3000 = node
                .nam_model_path
                .as_deref()
                .is_some_and(|p| p.starts_with(crate::audio::node_graph::nam_cache::TONE3000_PREFIX));
            if is_tone3000 && node.nam_model_data.take().is_some() {
                removed += 1;
            }
            if let Some(template) = node.template_graph.as_mut() {
                removed += template.strip_tone3000_models();
            }
        }
        removed
    }

    /// Create a new preset with the given name
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            metadata: PresetMetadata {
                name: name.into(),
                description: String::new(),
                author: String::new(),
                version: 1,
                tags: Vec::new(),
            },
            nodes: Vec::new(),
            connections: Vec::new(),
            midi_targets: Vec::new(),
            output_node: None,
            groups: Vec::new(),
            loaded_preset: None,
        }
    }

    /// Serialize to JSON string
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Deserialize from JSON string
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(json)
    }

    /// Add a node to the preset
    pub fn add_node(&mut self, node: SerializedNode) {
        self.nodes.push(node);
    }

    /// Add a connection to the preset
    pub fn add_connection(&mut self, connection: SerializedConnection) {
        self.connections.push(connection);
    }
}

impl SerializedNode {
    /// Create a new serialized node
    pub fn new(id: u32, node_type: impl Into<String>) -> Self {
        Self {
            id,
            node_type: node_type.into(),
            parameters: HashMap::new(),
            position: (0.0, 0.0),
            template_graph: None,
            sample_data: None,
            script_source: None,
            nam_model_path: None,
            nam_model_data: None,
            num_ports: None,
            port_names: Vec::new(),
            automation_display_name: None,
            automation_keyframes: Vec::new(),
        }
    }

    /// Set a parameter value
    pub fn set_parameter(&mut self, param_id: u32, value: f32) {
        self.parameters.insert(param_id, value);
    }

    /// Set UI position
    pub fn set_position(&mut self, x: f32, y: f32) {
        self.position = (x, y);
    }
}
