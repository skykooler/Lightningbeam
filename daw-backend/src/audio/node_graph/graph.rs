use super::node_trait::AudioNode;
use super::factory::{to_reference, FACTORY_PREFIX};
use super::types::{ConnectionError, SignalType};
use crate::audio::midi::MidiEvent;
use crate::time::Beats;
use petgraph::algo::has_path_connecting;
use petgraph::stable_graph::{NodeIndex, StableGraph};
use petgraph::visit::{EdgeRef, IntoEdgeReferences};
use petgraph::Direction;

/// Connection information between nodes
#[derive(Debug, Clone)]
pub struct Connection {
    pub from_port: usize,
    pub to_port: usize,
}

/// Wrapper for audio nodes in the graph
pub struct GraphNode {
    pub node: Box<dyn AudioNode>,
    /// Buffers for each audio/CV output port
    pub output_buffers: Vec<Vec<f32>>,
    /// Buffers for each MIDI output port
    pub midi_output_buffers: Vec<Vec<MidiEvent>>,
}

impl std::fmt::Debug for GraphNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphNode")
            .field("node", &"<AudioNode>")
            .field("output_buffers_len", &self.output_buffers.len())
            .field("midi_output_buffers_len", &self.midi_output_buffers.len())
            .finish()
    }
}

impl GraphNode {
    pub fn new(node: Box<dyn AudioNode>, buffer_size: usize) -> Self {
        let outputs = node.outputs();

        // Allocate buffers based on signal type
        // Audio signals are stereo (2 samples per frame), CV is mono (1 sample per frame)
        let mut output_buffers = Vec::new();
        let mut midi_output_buffers = Vec::new();

        for port in outputs.iter() {
            match port.signal_type {
                SignalType::Audio => {
                    output_buffers.push(vec![0.0; buffer_size * 2]); // Stereo (interleaved L/R)
                }
                SignalType::CV => {
                    output_buffers.push(vec![0.0; buffer_size]); // Mono
                }
                SignalType::Midi => {
                    output_buffers.push(vec![]); // Placeholder for indexing alignment
                    let mut midi_buf = Vec::new();
                    midi_buf.reserve(128); // Max 128 MIDI events per cycle
                    midi_output_buffers.push(midi_buf);
                }
            }
        }

        Self {
            node,
            output_buffers,
            midi_output_buffers,
        }
    }
}

/// Audio processing graph for instruments/effects
#[derive(Debug)]
pub struct AudioGraph {
    /// The audio graph (StableGraph allows node removal without index invalidation)
    graph: StableGraph<GraphNode, Connection>,

    /// MIDI input mapping (which nodes receive MIDI)
    midi_targets: Vec<NodeIndex>,

    /// Audio output node index (where we read final audio)
    output_node: Option<NodeIndex>,

    /// Sample rate
    sample_rate: u32,

    /// Buffer size for internal processing
    buffer_size: usize,

    /// Temporary buffers for node audio/CV inputs during processing
    input_buffers: Vec<Vec<f32>>,

    /// Temporary buffers for node MIDI inputs during processing
    midi_input_buffers: Vec<Vec<MidiEvent>>,

    /// UI positions for nodes (node_index -> (x, y))
    node_positions: std::collections::HashMap<u32, (f32, f32)>,

    /// Current playback time in beats (for automation nodes)
    playback_time: Beats,

    /// Project tempo (synced from Engine via SetTempo)
    bpm: f32,
    /// Beats per bar (time signature numerator)
    beats_per_bar: u32,

    /// Cached topological sort order (invalidated on graph mutation)
    topo_cache: Option<Vec<NodeIndex>>,

    /// Frontend-only group definitions (stored opaquely for persistence)
    frontend_groups: Vec<crate::audio::node_graph::preset::SerializedGroup>,

    /// Which preset this was loaded from, as the frontend named it (stored opaquely)
    loaded_preset: Option<String>,
}

/// Which samples to put in a serialized graph, instead of only the paths of their files
#[derive(Clone, Copy, PartialEq)]
enum EmbedSamples {
    None,
    /// Those with a small file, and small ones whose file can't be read
    Small,
    /// Those with a small file, and all whose file can't be read
    Unreadable,
}

impl AudioGraph {
    /// Create a new empty audio graph
    pub fn new(sample_rate: u32, buffer_size: usize) -> Self {
        Self {
            graph: StableGraph::new(),
            midi_targets: Vec::new(),
            output_node: None,
            sample_rate,
            buffer_size,
            // Pre-allocate input buffers with stereo size (2x) to accommodate Audio signals
            // CV signals will only use the first half
            input_buffers: vec![vec![0.0; buffer_size * 2]; 16],
            // Pre-allocate MIDI input buffers (max 128 events per port)
            midi_input_buffers: (0..16).map(|_| Vec::with_capacity(128)).collect(),
            node_positions: std::collections::HashMap::new(),
            playback_time: Beats::ZERO,
            bpm: 120.0,
            beats_per_bar: 4,
            topo_cache: None,
            frontend_groups: Vec::new(),
            loaded_preset: None,
        }
    }

    /// Set the project tempo and time signature for BeatNodes
    /// Use the tempo of the graph this one replaces
    pub fn copy_tempo(&mut self, other: &AudioGraph) {
        self.set_tempo(other.bpm, other.beats_per_bar);
    }

    /// Which preset this was loaded from, even if it has been changed since
    pub fn loaded_preset(&self) -> Option<&str> {
        self.loaded_preset.as_deref()
    }

    pub fn set_loaded_preset(&mut self, id: Option<String>) {
        self.loaded_preset = id;
    }

    pub fn set_tempo(&mut self, bpm: f32, beats_per_bar: u32) {
        self.bpm = bpm;
        self.beats_per_bar = beats_per_bar;
    }

    /// Add a node to the graph
    pub fn add_node(&mut self, node: Box<dyn AudioNode>) -> NodeIndex {
        let graph_node = GraphNode::new(node, self.buffer_size);
        self.topo_cache = None;
        self.graph.add_node(graph_node)
    }

    /// Get the number of nodes in the graph
    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    /// Set the UI position for a node
    pub fn set_node_position(&mut self, node: NodeIndex, x: f32, y: f32) {
        self.node_positions.insert(node.index() as u32, (x, y));
    }

    /// Get the UI position for a node
    pub fn get_node_position(&self, node: NodeIndex) -> Option<(f32, f32)> {
        self.node_positions.get(&(node.index() as u32)).copied()
    }

    /// Connect two nodes with type checking
    pub fn connect(
        &mut self,
        from: NodeIndex,
        from_port: usize,
        to: NodeIndex,
        to_port: usize,
    ) -> Result<(), ConnectionError> {
        // Check if this exact connection already exists
        if let Some(edge_idx) = self.graph.find_edge(from, to) {
            let existing_conn = &self.graph[edge_idx];
            if existing_conn.from_port == from_port && existing_conn.to_port == to_port {
                return Ok(()); // Connection already exists, don't create duplicate
            }
        }

        // Validate the connection
        self.validate_connection(from, from_port, to, to_port)?;

        // Remove any existing connection to the same input port (replace semantics).
        // The frontend UI enforces single-connection inputs, so when a new connection
        // targets the same port, the old one should be replaced.
        let edges_to_remove: Vec<_> = self.graph.edges_directed(to, petgraph::Direction::Incoming)
            .filter(|e| e.weight().to_port == to_port)
            .map(|e| e.id())
            .collect();
        for edge_id in edges_to_remove {
            self.graph.remove_edge(edge_id);
        }

        // Add the edge
        self.graph.add_edge(from, to, Connection { from_port, to_port });
        self.topo_cache = None;

        // Auto-grow MixerNode: always keep one spare port beyond the connected count
        let n_incoming = self.graph.edges_directed(to, petgraph::Direction::Incoming).count();
        if let Some(graph_node) = self.graph.node_weight_mut(to) {
            use crate::audio::node_graph::nodes::MixerNode;
            if let Some(mixer) = graph_node.node.as_any_mut().downcast_mut::<MixerNode>() {
                mixer.ensure_min_ports(n_incoming + 1);
            }
        }

        Ok(())
    }

    /// Disconnect two nodes
    pub fn disconnect(
        &mut self,
        from: NodeIndex,
        from_port: usize,
        to: NodeIndex,
        to_port: usize,
    ) {
        // Two nodes can have several connections between them
        let edge = self.graph.edges_directed(to, petgraph::Direction::Incoming)
            .find(|e| e.source() == from && e.weight().from_port == from_port && e.weight().to_port == to_port)
            .map(|e| e.id());
        let did_remove = edge.is_some();
        if let Some(edge) = edge {
            self.graph.remove_edge(edge);
            self.topo_cache = None;
        }

        // Shrink MixerNode back to n_remaining + 1 spare after a disconnect
        if did_remove {
            let n_remaining = self.graph.edges_directed(to, petgraph::Direction::Incoming).count();
            if let Some(graph_node) = self.graph.node_weight_mut(to) {
                use crate::audio::node_graph::nodes::MixerNode;
                if let Some(mixer) = graph_node.node.as_any_mut().downcast_mut::<MixerNode>() {
                    mixer.resize(n_remaining + 1);
                }
            }
        }
    }

    /// Remove a node from the graph
    pub fn remove_node(&mut self, node: NodeIndex) {
        self.graph.remove_node(node);
        self.topo_cache = None;

        // Update MIDI targets
        self.midi_targets.retain(|&idx| idx != node);

        // Update output node
        if self.output_node == Some(node) {
            self.output_node = None;
        }
    }

    /// Validate a connection is type-compatible and wouldn't create a cycle
    fn validate_connection(
        &self,
        from: NodeIndex,
        from_port: usize,
        to: NodeIndex,
        to_port: usize,
    ) -> Result<(), ConnectionError> {
        // Check nodes exist
        let from_node = self.graph.node_weight(from).ok_or(ConnectionError::InvalidPort)?;
        let to_node = self.graph.node_weight(to).ok_or(ConnectionError::InvalidPort)?;

        // Check ports are valid
        let from_outputs = from_node.node.outputs();
        let to_inputs = to_node.node.inputs();

        if from_port >= from_outputs.len() || to_port >= to_inputs.len() {
            return Err(ConnectionError::InvalidPort);
        }

        // Check signal types match
        let from_type = from_outputs[from_port].signal_type;
        let to_type = to_inputs[to_port].signal_type;

        if from_type != to_type {
            return Err(ConnectionError::TypeMismatch {
                expected: to_type,
                got: from_type,
            });
        }

        // Check for cycles: if there's already a path from 'to' to 'from',
        // then adding 'from' -> 'to' would create a cycle
        if has_path_connecting(&self.graph, to, from, None) {
            return Err(ConnectionError::WouldCreateCycle);
        }

        Ok(())
    }

    /// Set which node receives MIDI events
    pub fn set_midi_target(&mut self, node: NodeIndex, enabled: bool) {
        if enabled {
            if !self.midi_targets.contains(&node) {
                self.midi_targets.push(node);
            }
        } else {
            self.midi_targets.retain(|&idx| idx != node);
        }
    }

    /// Set the output node (where final audio is read from)
    pub fn set_output_node(&mut self, node: Option<NodeIndex>) {
        self.output_node = node;
    }

    /// Add a node to a VoiceAllocator's template graph
    pub fn add_node_to_voice_allocator_template(
        &mut self,
        voice_allocator_idx: NodeIndex,
        node: Box<dyn AudioNode>,
    ) -> Result<u32, String> {
        use crate::audio::node_graph::nodes::VoiceAllocatorNode;

        // Get the VoiceAllocator node
        if let Some(graph_node) = self.graph.node_weight_mut(voice_allocator_idx) {
            // We need to downcast to VoiceAllocatorNode
            // This is tricky with trait objects, so we'll need to use Any
            // For now, let's use a different approach - store the node pointer temporarily

            // Downcast to VoiceAllocatorNode using safe Any trait
            let va = graph_node.node.as_any_mut()
                .downcast_mut::<VoiceAllocatorNode>()
                .ok_or_else(|| "Node is not a VoiceAllocator".to_string())?;

            // Add node to template graph
            let node_idx = va.template_graph_mut().add_node(node);
            let node_id = node_idx.index() as u32;

            // Rebuild voice instances from template
            va.rebuild_voices();

            return Ok(node_id);
        }

        Err("VoiceAllocator node not found".to_string())
    }

    /// Connect nodes in a VoiceAllocator's template graph
    pub fn connect_in_voice_allocator_template(
        &mut self,
        voice_allocator_idx: NodeIndex,
        from_node: u32,
        from_port: usize,
        to_node: u32,
        to_port: usize,
    ) -> Result<(), String> {
        use crate::audio::node_graph::nodes::VoiceAllocatorNode;

        // Get the VoiceAllocator node
        if let Some(graph_node) = self.graph.node_weight_mut(voice_allocator_idx) {
            // Downcast to VoiceAllocatorNode using safe Any trait
            let va = graph_node.node.as_any_mut()
                .downcast_mut::<VoiceAllocatorNode>()
                .ok_or_else(|| "Node is not a VoiceAllocator".to_string())?;

            // Connect in template graph
            let from_idx = NodeIndex::new(from_node as usize);
            let to_idx = NodeIndex::new(to_node as usize);

            va.template_graph_mut().connect(from_idx, from_port, to_idx, to_port)
                .map_err(|e| format!("{:?}", e))?;

            // Rebuild voice instances from template
            va.rebuild_voices();

            return Ok(());
        }

        Err("VoiceAllocator node not found".to_string())
    }

    /// Disconnect two nodes in a VoiceAllocator's template graph
    pub fn disconnect_in_voice_allocator_template(
        &mut self,
        voice_allocator_idx: NodeIndex,
        from_node: u32,
        from_port: usize,
        to_node: u32,
        to_port: usize,
    ) -> Result<(), String> {
        use crate::audio::node_graph::nodes::VoiceAllocatorNode;

        if let Some(graph_node) = self.graph.node_weight_mut(voice_allocator_idx) {
            // Downcast to VoiceAllocatorNode using safe Any trait
            let va = graph_node.node.as_any_mut()
                .downcast_mut::<VoiceAllocatorNode>()
                .ok_or_else(|| "Node is not a VoiceAllocator".to_string())?;

            let from_idx = NodeIndex::new(from_node as usize);
            let to_idx = NodeIndex::new(to_node as usize);

            va.template_graph_mut().disconnect(from_idx, from_port, to_idx, to_port);
            va.rebuild_voices();

            return Ok(());
        }

        Err("VoiceAllocator node not found".to_string())
    }

    /// Remove a node from a VoiceAllocator's template graph
    pub fn remove_node_from_voice_allocator_template(
        &mut self,
        voice_allocator_idx: NodeIndex,
        node_id: u32,
    ) -> Result<(), String> {
        use crate::audio::node_graph::nodes::VoiceAllocatorNode;

        if let Some(graph_node) = self.graph.node_weight_mut(voice_allocator_idx) {
            // Downcast to VoiceAllocatorNode using safe Any trait
            let va = graph_node.node.as_any_mut()
                .downcast_mut::<VoiceAllocatorNode>()
                .ok_or_else(|| "Node is not a VoiceAllocator".to_string())?;

            let node_idx = NodeIndex::new(node_id as usize);
            va.template_graph_mut().remove_node(node_idx);
            va.rebuild_voices();

            return Ok(());
        }

        Err("VoiceAllocator node not found".to_string())
    }

    /// Set a parameter on a node in a VoiceAllocator's template graph
    pub fn set_parameter_in_voice_allocator_template(
        &mut self,
        voice_allocator_idx: NodeIndex,
        node_id: u32,
        param_id: u32,
        value: f32,
    ) -> Result<(), String> {
        use crate::audio::node_graph::nodes::VoiceAllocatorNode;

        if let Some(graph_node) = self.graph.node_weight_mut(voice_allocator_idx) {
            // Downcast to VoiceAllocatorNode using safe Any trait
            let va = graph_node.node.as_any_mut()
                .downcast_mut::<VoiceAllocatorNode>()
                .ok_or_else(|| "Node is not a VoiceAllocator".to_string())?;

            let node_idx = NodeIndex::new(node_id as usize);
            if let Some(template_node) = va.template_graph_mut().get_graph_node_mut(node_idx) {
                template_node.node.set_parameter(param_id, value);
            } else {
                return Err("Node not found in template".to_string());
            }

            va.rebuild_voices();

            return Ok(());
        }

        Err("VoiceAllocator node not found".to_string())
    }

    /// Set the position of a node in a VoiceAllocator's template graph
    pub fn set_position_in_voice_allocator_template(
        &mut self,
        voice_allocator_idx: NodeIndex,
        node_id: u32,
        x: f32,
        y: f32,
    ) {
        use crate::audio::node_graph::nodes::VoiceAllocatorNode;

        if let Some(graph_node) = self.graph.node_weight_mut(voice_allocator_idx) {
            // Downcast to VoiceAllocatorNode using safe Any trait
            if let Some(va) = graph_node.node.as_any_mut().downcast_mut::<VoiceAllocatorNode>() {
                let node_idx = NodeIndex::new(node_id as usize);
                va.template_graph_mut().set_node_position(node_idx, x, y);
            }
        }
    }

    /// Process the graph and produce audio output
    pub fn process(&mut self, output_buffer: &mut [f32], midi_events: &[MidiEvent], playback_time: Beats, playing: bool) {
        // Update playback time
        self.playback_time = playback_time;

        // Update playback time for all time-dependent nodes before processing
        use super::nodes::{ArpeggiatorNode, AutomationInputNode, BeatNode, SequencerNode, VoiceAllocatorNode};
        for node in self.graph.node_weights_mut() {
            if let Some(auto_node) = node.node.as_any_mut().downcast_mut::<AutomationInputNode>() {
                auto_node.set_playback_time(playback_time);
                auto_node.set_bpm(self.bpm as f64);
            } else if let Some(beat_node) = node.node.as_any_mut().downcast_mut::<BeatNode>() {
                beat_node.sync(playback_time, self.bpm, self.beats_per_bar, playing);
            } else if let Some(sequencer) = node.node.as_any_mut().downcast_mut::<SequencerNode>() {
                sequencer.sync(playing);
            } else if let Some(voices) = node.node.as_any_mut().downcast_mut::<VoiceAllocatorNode>() {
                voices.sync(playback_time, self.bpm, self.beats_per_bar, playing);
            } else if let Some(arp_node) = node.node.as_any_mut().downcast_mut::<ArpeggiatorNode>() {
                arp_node.sync(playback_time, self.bpm, playing);
            }
        }

        // Use the requested output buffer size for processing
        // process_size is stereo (interleaved L/R), frame_count is mono
        let process_size = output_buffer.len();
        let frame_count = process_size / 2;

        // Clear all output buffers (audio/CV and MIDI)
        for node in self.graph.node_weights_mut() {
            for buffer in &mut node.output_buffers {
                let len = buffer.len();
                buffer[..process_size.min(len)].fill(0.0);
            }
            for midi_buffer in &mut node.midi_output_buffers {
                midi_buffer.clear();
            }
        }

        // Distribute incoming MIDI events to target nodes' MIDI output buffers
        // This puts MIDI into the graph so it can flow through connections
        for &target_idx in &self.midi_targets {
            if let Some(node) = self.graph.node_weight_mut(target_idx) {
                // Find the first MIDI output port and add events there
                if !node.midi_output_buffers.is_empty() {
                    node.midi_output_buffers[0].extend_from_slice(midi_events);
                }
            }
        }

        // Topological sort for processing order (cached, recomputed only on graph mutation)
        if self.topo_cache.is_none() {
            self.topo_cache = Some(
                petgraph::algo::toposort(&self.graph, None)
                    .unwrap_or_else(|_| {
                        // If there's a cycle (shouldn't happen due to validation), just process in index order
                        self.graph.node_indices().collect()
                    })
            );
        }
        let topo_len = self.topo_cache.as_ref().unwrap().len();

        // Process nodes in topological order
        for topo_i in 0..topo_len {
            let node_idx = self.topo_cache.as_ref().unwrap()[topo_i];
            // Get input port information
            let inputs = self.graph[node_idx].node.inputs();
            let num_audio_cv_inputs = inputs.iter().filter(|p| p.signal_type != SignalType::Midi).count();
            let num_midi_inputs = inputs.iter().filter(|p| p.signal_type == SignalType::Midi).count();
            // Collect audio/CV input signal types for correct buffer sizing
            let audio_cv_input_types: Vec<SignalType> = inputs.iter()
                .filter(|p| p.signal_type != SignalType::Midi)
                .map(|p| p.signal_type)
                .collect();

            // Clear input buffers
            // - Audio inputs: fill with 0.0 (silence) when unconnected
            // - CV inputs: fill with NaN to indicate "no connection" (allows nodes to use parameter values)
            let mut audio_cv_idx = 0;
            for port in inputs.iter().filter(|p| p.signal_type != SignalType::Midi) {
                if audio_cv_idx < self.input_buffers.len() {
                    let fill_value = match port.signal_type {
                        SignalType::Audio => 0.0,  // Silence for audio
                        SignalType::CV => f32::NAN, // Sentinel for CV
                        SignalType::Midi => unreachable!(), // Already filtered out
                    };
                    self.input_buffers[audio_cv_idx].fill(fill_value);
                    audio_cv_idx += 1;
                }
            }

            // Clear MIDI input buffers
            for i in 0..num_midi_inputs {
                if i < self.midi_input_buffers.len() {
                    self.midi_input_buffers[i].clear();
                }
            }

            // Collect edge info into stack array to avoid heap allocation
            // (need to collect because we borrow graph immutably for source node data)
            const MAX_EDGES: usize = 32;
            let mut edge_info: [(NodeIndex, usize, usize); MAX_EDGES] = [(NodeIndex::new(0), 0, 0); MAX_EDGES];
            let mut edge_count = 0;
            for edge in self.graph.edges_directed(node_idx, Direction::Incoming) {
                if edge_count < MAX_EDGES {
                    edge_info[edge_count] = (edge.source(), edge.weight().from_port, edge.weight().to_port);
                    edge_count += 1;
                }
            }

            for ei in 0..edge_count {
                let (source_idx, from_port, to_port) = edge_info[ei];
                let source_node = &self.graph[source_idx];

                // Determine source port type
                if from_port < source_node.node.outputs().len() {
                    let source_port_type = source_node.node.outputs()[from_port].signal_type;

                    match source_port_type {
                        SignalType::Audio | SignalType::CV => {
                            // Map from global port index to audio/CV-only port index
                            // (input_buffers only contains audio/CV entries, not MIDI)
                            let audio_cv_port_idx = inputs.iter()
                                .take(to_port + 1)
                                .filter(|p| p.signal_type != SignalType::Midi)
                                .count().saturating_sub(1);

                            // Copy audio/CV data
                            if audio_cv_port_idx < num_audio_cv_inputs && from_port < source_node.output_buffers.len() {
                                let source_buffer = &source_node.output_buffers[from_port];
                                if audio_cv_port_idx < self.input_buffers.len() {
                                    for (dst, src) in self.input_buffers[audio_cv_port_idx].iter_mut().zip(source_buffer.iter()) {
                                        // If dst is NaN (unconnected), replace it; otherwise add (for mixing)
                                        if dst.is_nan() {
                                            *dst = *src;
                                        } else {
                                            *dst += src;
                                        }
                                    }
                                }
                            }
                        }
                        SignalType::Midi => {
                            // Copy MIDI events
                            // Map from global port index to MIDI-only port index
                            let midi_port_idx = inputs.iter()
                                .take(to_port + 1)
                                .filter(|p| p.signal_type == SignalType::Midi)
                                .count() - 1;

                            let source_midi_idx = source_node.node.outputs().iter()
                                .take(from_port + 1)
                                .filter(|p| p.signal_type == SignalType::Midi)
                                .count() - 1;

                            if midi_port_idx < self.midi_input_buffers.len() &&
                               source_midi_idx < source_node.midi_output_buffers.len() {
                                self.midi_input_buffers[midi_port_idx]
                                    .extend_from_slice(&source_node.midi_output_buffers[source_midi_idx]);
                            }
                        }
                    }
                }
            }

            // Prepare audio/CV input slices (Audio=stereo process_size, CV=mono frame_count)
            let input_slices: Vec<&[f32]> = (0..num_audio_cv_inputs)
                .map(|i| {
                    if i < self.input_buffers.len() {
                        let slice_size = match audio_cv_input_types.get(i) {
                            Some(&SignalType::Audio) => process_size,
                            _ => frame_count,
                        };
                        &self.input_buffers[i][..slice_size.min(self.input_buffers[i].len())]
                    } else {
                        &[][..]
                    }
                })
                .collect();

            // Prepare MIDI input slices
            let midi_input_slices: Vec<&[MidiEvent]> = (0..num_midi_inputs)
                .map(|i| {
                    if i < self.midi_input_buffers.len() {
                        &self.midi_input_buffers[i][..]
                    } else {
                        &[][..]
                    }
                })
                .collect();

            // Get mutable access to output buffers
            let node = &mut self.graph[node_idx];
            let outputs = node.node.outputs();
            let num_midi_outputs = outputs.iter().filter(|p| p.signal_type == SignalType::Midi).count();
            // Collect output signal types for correct buffer sizing
            let output_signal_types: Vec<SignalType> = outputs.iter().map(|p| p.signal_type).collect();

            // Create mutable slices for audio/CV outputs (Audio=stereo, CV=mono)
            let mut output_slices: Vec<&mut [f32]> = Vec::new();
            for (i, buf) in node.output_buffers.iter_mut().enumerate() {
                let signal_type = output_signal_types.get(i).copied().unwrap_or(SignalType::CV);
                if signal_type == SignalType::Midi { continue; }
                let slice_size = match signal_type {
                    SignalType::Audio => process_size,
                    _ => frame_count,
                };
                let len = buf.len();
                output_slices.push(&mut buf[..slice_size.min(len)]);
            }

            // Create mutable references for MIDI outputs
            let mut midi_output_refs: Vec<&mut Vec<MidiEvent>> = node.midi_output_buffers
                .iter_mut()
                .take(num_midi_outputs)
                .collect();

            // Process the node with both audio/CV and MIDI
            node.node.process(&input_slices, &mut output_slices, &midi_input_slices, &mut midi_output_refs, self.sample_rate);
        }

        // Mix output node's first output into the provided buffer
        if let Some(output_idx) = self.output_node {
            if let Some(output_node) = self.graph.node_weight(output_idx) {
                if !output_node.output_buffers.is_empty() {
                    let len = output_buffer.len().min(output_node.output_buffers[0].len());
                    for i in 0..len {
                        output_buffer[i] += output_node.output_buffers[0][i];
                    }
                }
            }
        }
    }

    /// Get node by index
    pub fn get_node(&self, idx: NodeIndex) -> Option<&dyn AudioNode> {
        self.graph.node_weight(idx).map(|n| &*n.node)
    }

    pub fn get_node_mut(&mut self, idx: NodeIndex) -> Option<&mut (dyn AudioNode + 'static)> {
        self.graph.node_weight_mut(idx).map(|n| &mut *n.node)
    }

    /// Get oscilloscope data from a specific node
    pub fn get_oscilloscope_data(&self, idx: NodeIndex, sample_count: usize) -> Option<Vec<f32>> {
        self.get_node(idx).and_then(|node| node.get_oscilloscope_data(sample_count))
    }

    /// Get oscilloscope CV data from a specific node
    pub fn get_oscilloscope_cv_data(&self, idx: NodeIndex, sample_count: usize) -> Option<Vec<f32>> {
        self.get_node(idx).and_then(|node| node.get_oscilloscope_cv_data(sample_count))
    }

    /// Get node by index (read-only)
    pub fn get_graph_node(&self, idx: NodeIndex) -> Option<&GraphNode> {
        self.graph.node_weight(idx)
    }

    /// Get node mutably by index
    /// Note: Due to lifetime constraints with trait objects, this returns a mutable reference
    /// to the GraphNode, from which you can access the node
    pub fn get_graph_node_mut(&mut self, idx: NodeIndex) -> Option<&mut GraphNode> {
        self.graph.node_weight_mut(idx)
    }

    /// Get all node indices
    pub fn node_indices(&self) -> impl Iterator<Item = NodeIndex> + '_ {
        self.graph.node_indices()
    }

    /// Reallocate a node's output buffers to match its current port list.
    ///
    /// Must be called after `SubtrackInputsNode::update_subtracks` changes the port count,
    /// since `GraphNode.output_buffers` was allocated at `add_node` time.
    pub fn reallocate_node_output_buffers(&mut self, idx: NodeIndex, buffer_size: usize) {
        if let Some(graph_node) = self.graph.node_weight_mut(idx) {
            let outputs = graph_node.node.outputs();
            graph_node.output_buffers.clear();
            for port in outputs.iter() {
                match port.signal_type {
                    super::types::SignalType::Audio => graph_node.output_buffers.push(vec![0.0; buffer_size * 2]),
                    super::types::SignalType::CV    => graph_node.output_buffers.push(vec![0.0; buffer_size]),
                    super::types::SignalType::Midi  => graph_node.output_buffers.push(vec![]),
                }
            }
            self.topo_cache = None;
        }
    }

    /// Remove all edges going OUT of a specific output port of a node.
    pub fn disconnect_output_port(&mut self, node: NodeIndex, port: usize) {
        let edges: Vec<_> = self.graph
            .edges_directed(node, petgraph::Direction::Outgoing)
            .filter(|e| e.weight().from_port == port)
            .map(|e| e.id())
            .collect();
        for edge_id in edges {
            self.graph.remove_edge(edge_id);
        }
        self.topo_cache = None;
    }

    /// Remove all edges going INTO a node (all input connections).
    pub fn disconnect_all_inputs(&mut self, node: NodeIndex) {
        let edges: Vec<_> = self.graph
            .edges_directed(node, petgraph::Direction::Incoming)
            .map(|e| e.id())
            .collect();
        for edge_id in edges {
            self.graph.remove_edge(edge_id);
        }
        self.topo_cache = None;
    }

    /// Get all connections
    pub fn connections(&self) -> impl Iterator<Item = (NodeIndex, NodeIndex, &Connection)> + '_ {
        self.graph.edge_references().map(|e| (e.source(), e.target(), e.weight()))
    }

    /// Reset all nodes in the graph
    pub fn reset(&mut self) {
        // Collect indices first to avoid borrow checker issues
        let indices: Vec<_> = self.graph.node_indices().collect();
        for node_idx in indices {
            if let Some(node) = self.graph.node_weight_mut(node_idx) {
                node.node.reset();
            }
        }
    }

    /// Clone the graph structure with all nodes and connections
    pub fn clone_graph(&self) -> Self {
        let mut new_graph = Self::new(self.sample_rate, self.buffer_size);

        // Map from old NodeIndex to new NodeIndex
        let mut index_map = std::collections::HashMap::new();

        // Clone all nodes
        for node_idx in self.graph.node_indices() {
            if let Some(graph_node) = self.graph.node_weight(node_idx) {
                let cloned_node = graph_node.node.clone_node();
                let new_idx = new_graph.add_node(cloned_node);
                index_map.insert(node_idx, new_idx);
            }
        }

        // Clone all connections
        for edge in self.graph.edge_references() {
            let source = edge.source();
            let target = edge.target();
            let conn = edge.weight();

            if let (Some(&new_source), Some(&new_target)) = (index_map.get(&source), index_map.get(&target)) {
                let _ = new_graph.connect(new_source, conn.from_port, new_target, conn.to_port);
            }
        }

        // Clone MIDI targets
        for &old_target in &self.midi_targets {
            if let Some(&new_target) = index_map.get(&old_target) {
                new_graph.set_midi_target(new_target, true);
            }
        }

        // Clone output node reference
        if let Some(old_output) = self.output_node {
            if let Some(&new_output) = index_map.get(&old_output) {
                new_graph.output_node = Some(new_output);
            }
        }

        // Clone frontend groups
        new_graph.frontend_groups = self.frontend_groups.clone();
        new_graph.loaded_preset = self.loaded_preset.clone();

        new_graph
    }

    /// Set frontend-only group definitions (stored opaquely for persistence)
    pub fn set_frontend_groups(&mut self, groups: Vec<crate::audio::node_graph::preset::SerializedGroup>) {
        self.frontend_groups = groups;
    }

    /// How many amp nodes in this graph (including VoiceAllocator templates) use a TONE3000 model.
    pub fn count_tone3000_models(&self) -> usize {
        use crate::audio::node_graph::nodes::{AmpSimNode, VoiceAllocatorNode};
        let mut count = 0;
        for idx in self.graph.node_indices() {
            let Some(graph_node) = self.graph.node_weight(idx) else { continue };
            let node = &graph_node.node;
            if let Some(amp) = node.as_any().downcast_ref::<AmpSimNode>() {
                if amp
                    .model_path()
                    .is_some_and(|p| p.starts_with(crate::audio::node_graph::nam_cache::TONE3000_PREFIX))
                {
                    count += 1;
                }
            } else if let Some(va) = node.as_any().downcast_ref::<VoiceAllocatorNode>() {
                count += va.template_graph().count_tone3000_models();
            }
        }
        count
    }

    /// Serialize the graph to a preset. Amp models are referenced by path only, never embedded,
    /// so the result is safe to re-read. Large samples that aren't in a file are left out: to save
    /// the graph, use `to_preset_embedding`.
    pub fn to_preset(&self, name: impl Into<String>) -> crate::audio::node_graph::preset::GraphPreset {
        self.serialize(name, None, EmbedSamples::Small, crate::audio::node_graph::preset::NamEmbed::None)
    }

    /// Serialize the graph to save it: with all samples that aren't in a file, and embedding amp models as selected by `nam`
    /// (see [`NamEmbed`](crate::audio::node_graph::preset::NamEmbed)).
    pub fn to_preset_embedding(
        &self,
        name: impl Into<String>,
        nam: crate::audio::node_graph::preset::NamEmbed,
    ) -> crate::audio::node_graph::preset::GraphPreset {
        self.serialize(name, None, EmbedSamples::Unreadable, nam)
    }

    /// Serialize the graph with only the paths of its samples and models
    pub fn to_preset_without_samples(&self) -> crate::audio::node_graph::preset::GraphPreset {
        self.serialize("", None, EmbedSamples::None, crate::audio::node_graph::preset::NamEmbed::None)
    }

    /// Serialize the graph, or only the nodes in `only`, in that order, with every connection
    /// that touches them. `nam` selects which amp models are
    /// embedded.
    fn serialize(
        &self,
        name: impl Into<String>,
        only: Option<&[u32]>,
        embed: EmbedSamples,
        nam: crate::audio::node_graph::preset::NamEmbed,
    ) -> crate::audio::node_graph::preset::GraphPreset {
        use crate::audio::node_graph::preset::{GraphPreset, SerializedConnection, SerializedNode};
        use crate::audio::node_graph::nodes::{VoiceAllocatorNode, MixerNode, SubtrackInputsNode};

        let mut preset = GraphPreset::new(name);
        let included = |idx: NodeIndex| only.map_or(true, |ids| ids.contains(&(idx.index() as u32)));

        // Embed a sample (as opposed to only saving its path) if its file is small or can't be read
        const SMALL: usize = 100_000;
        let should_embed = |path: Option<&str>, sample_count: usize| {
            // Factory samples come with every copy of the app
            if embed == EmbedSamples::None || path.is_some_and(|p| to_reference(p).starts_with(FACTORY_PREFIX)) {
                return false;
            }
            match path.and_then(|p| std::fs::metadata(p).ok()) {
                Some(file) => file.len() < SMALL as u64,
                None => sample_count > 0 && (embed == EmbedSamples::Unreadable || sample_count < SMALL),
            }
        };

        let indices: Vec<NodeIndex> = match only {
            Some(ids) => ids.iter().map(|&id| NodeIndex::new(id as usize)).collect(),
            None => self.graph.node_indices().collect(),
        };
        for node_idx in indices {
            if let Some(graph_node) = self.graph.node_weight(node_idx) {
                let node = &graph_node.node;
                let node_id = node_idx.index() as u32;

                let mut serialized = SerializedNode::new(node_id, node.node_type());

                // Get all parameters
                for param in node.parameters() {
                    let value = node.get_parameter(param.id);
                    serialized.set_parameter(param.id, value);
                }

                // Save port count for dynamic-port nodes so they round-trip correctly
                if node.node_type() == "Mixer" {
                    if let Some(mixer) = node.as_any().downcast_ref::<MixerNode>() {
                        serialized.num_ports = Some(mixer.num_inputs() as u32);
                    }
                }
                if node.node_type() == "SubtrackInputs" {
                    if let Some(si) = node.as_any().downcast_ref::<SubtrackInputsNode>() {
                        serialized.num_ports = Some(si.num_subtracks() as u32);
                        serialized.port_names = si.subtracks().iter().map(|(_, name)| name.clone()).collect();
                    }
                }

                // For VoiceAllocator nodes, serialize the template graph
                if node.node_type() == "VoiceAllocator" {
                    // Downcast using safe Any trait
                    if let Some(va_node) = node.as_any().downcast_ref::<VoiceAllocatorNode>() {
                        let template_preset = va_node.template_graph().serialize("template", None, embed, nam);
                        serialized.template_graph = Some(Box::new(template_preset));
                    }
                }

                // For SimpleSampler nodes, serialize the loaded sample
                if node.node_type() == "SimpleSampler" {
                    use crate::audio::node_graph::nodes::SimpleSamplerNode;
                    use crate::audio::node_graph::preset::{EmbeddedSampleData, SampleData};
                    use base64::{Engine as _, engine::general_purpose};

                    // Downcast using safe Any trait
                    if let Some(sampler_node) = node.as_any().downcast_ref::<SimpleSamplerNode>() {
                        let sample_path = sampler_node.get_sample_path();
                        let embedded_data = should_embed(sample_path, sampler_node.sample_len()).then(|| {
                            let (sample_data, sample_rate) = sampler_node.get_sample_data_for_embedding();
                            let bytes: Vec<u8> = sample_data.iter().flat_map(|&f| f.to_le_bytes()).collect();
                            EmbeddedSampleData {
                                data_base64: general_purpose::STANDARD.encode(&bytes),
                                sample_rate: sample_rate as u32,
                            }
                        });
                        serialized.sample_data = Some(SampleData::SimpleSampler {
                            file_path: sample_path.map(to_reference),
                            embedded_data,
                            root_note: Some(sampler_node.root_note()),
                        });
                    }
                }

                // For MultiSampler nodes, serialize all loaded layers
                if node.node_type() == "MultiSampler" {
                    use crate::audio::node_graph::nodes::MultiSamplerNode;
                    use crate::audio::node_graph::preset::{EmbeddedSampleData, LayerData, SampleData};
                    use base64::{Engine as _, engine::general_purpose};

                    // Downcast using safe Any trait
                    if let Some(multi_sampler_node) = node.as_any().downcast_ref::<MultiSamplerNode>() {
                        let layers_info = multi_sampler_node.get_layers_info();
                        if !layers_info.is_empty() {
                            let layers: Vec<LayerData> = layers_info
                                .iter()
                                .enumerate()
                                .map(|(layer_index, info)| {
                                    let sample_count = multi_sampler_node.layer_len(layer_index);
                                    let embedded_data = if should_embed(info.file_path.as_deref(), sample_count) {
                                        // Get the sample data for this layer
                                        if let Some((sample_data, sample_rate)) = multi_sampler_node.get_layer_data(layer_index) {
                                            // Convert f32 samples to bytes
                                            let bytes: Vec<u8> = sample_data
                                                .iter()
                                                .flat_map(|&f| f.to_le_bytes())
                                                .collect();

                                            // Encode to base64
                                            let data_base64 = general_purpose::STANDARD.encode(&bytes);

                                            Some(EmbeddedSampleData {
                                                data_base64,
                                                sample_rate: sample_rate as u32,
                                            })
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    };

                                    LayerData {
                                        file_path: info.file_path.as_deref().map(to_reference),
                                        embedded_data,
                                        key_min: info.key_min,
                                        key_max: info.key_max,
                                        root_key: info.root_key,
                                        velocity_min: info.velocity_min,
                                        velocity_max: info.velocity_max,
                                        loop_start: info.loop_start,
                                        loop_end: info.loop_end,
                                        loop_mode: info.loop_mode,
                                    }
                                })
                                .collect();
                            serialized.sample_data = Some(SampleData::MultiSampler { layers });
                        }
                    }
                }

                // For Script nodes, serialize the source code
                if node.node_type() == "Script" {
                    use crate::audio::node_graph::nodes::ScriptNode;
                    if let Some(script_node) = node.as_any().downcast_ref::<ScriptNode>() {
                        let source = script_node.source_code();
                        if !source.is_empty() {
                            serialized.script_source = Some(source.to_string());
                        }
                    }
                }

                // For AutomationInput nodes, serialize display name and keyframes
                if node.node_type() == "AutomationInput" {
                    use crate::audio::node_graph::nodes::{AutomationInputNode, InterpolationType};
                    use crate::audio::node_graph::preset::SerializedKeyframe;
                    if let Some(auto_node) = node.as_any().downcast_ref::<AutomationInputNode>() {
                        serialized.automation_display_name = Some(auto_node.display_name().to_string());
                        serialized.automation_keyframes = auto_node.keyframes().iter().map(|kf| {
                            SerializedKeyframe {
                                time: kf.time.0,
                                value: kf.value,
                                interpolation: match kf.interpolation {
                                    InterpolationType::Linear => "linear",
                                    InterpolationType::Bezier => "bezier",
                                    InterpolationType::Step   => "step",
                                    InterpolationType::Hold   => "hold",
                                }.to_string(),
                                ease_out: kf.ease_out,
                                ease_in: kf.ease_in,
                            }
                        }).collect();
                    }
                }

                // For AmpSim nodes, serialize the model path
                if node.node_type() == "AmpSim" {
                    use crate::audio::node_graph::nodes::AmpSimNode;
                    if let Some(amp_sim) = node.as_any().downcast_ref::<AmpSimNode>() {
                        serialized.nam_model_path = amp_sim.model_path().map(|s| s.to_string());
                        serialized.nam_model_data = amp_sim.embedded_model(nam);
                    }
                }

                // Save position if available
                if let Some(pos) = self.get_node_position(node_idx) {
                    serialized.set_position(pos.0, pos.1);
                }

                preset.add_node(serialized);
            }
        }

        // Serialize connections
        for edge in self.graph.edge_references() {
            let source = edge.source();
            let target = edge.target();
            let conn = edge.weight();
            if !included(source) && !included(target) {
                continue;
            }

            preset.add_connection(SerializedConnection {
                from_node: source.index() as u32,
                from_port: conn.from_port,
                to_node: target.index() as u32,
                to_port: conn.to_port,
            });
        }

        // MIDI targets
        preset.midi_targets = self.midi_targets.iter().filter(|&&idx| included(idx)).map(|idx| idx.index() as u32).collect();

        // Output node
        preset.output_node = self.output_node.filter(|&idx| included(idx)).map(|idx| idx.index() as u32);

        // Frontend groups (stored opaquely)
        preset.groups = self.frontend_groups.clone();
        preset.loaded_preset = self.loaded_preset.clone();

        preset
    }

    /// Deserialize a preset into the graph
    pub fn from_preset(preset: &crate::audio::node_graph::preset::GraphPreset, sample_rate: u32, buffer_size: usize, preset_base_path: Option<&std::path::Path>, embedded_assets: Option<&std::collections::HashMap<String, Vec<u8>>>) -> Result<Self, String> {
        Self::deserialize(preset, sample_rate, buffer_size, preset_base_path, embedded_assets, false)
    }

    /// Like `from_preset`, but the nodes also get the ids they had, which undo steps refer to
    pub fn restore(preset: &crate::audio::node_graph::preset::GraphPreset, sample_rate: u32, buffer_size: usize) -> Result<Self, String> {
        Self::deserialize(preset, sample_rate, buffer_size, None, None, true)
    }

    fn deserialize(preset: &crate::audio::node_graph::preset::GraphPreset, sample_rate: u32, buffer_size: usize, preset_base_path: Option<&std::path::Path>, embedded_assets: Option<&std::collections::HashMap<String, Vec<u8>>>, keep_ids: bool) -> Result<Self, String> {
        use crate::audio::node_graph::nodes::*;
        use petgraph::stable_graph::NodeIndex;
        use std::collections::HashMap;

        // Helper function to resolve sample paths relative to preset
        let resolve_sample_path = |path: &str| -> String {
            if let Some(path) = super::factory::resolve(path) {
                return path.to_string_lossy().to_string();
            }
            let path_obj = std::path::Path::new(path);

            // If path is absolute, use it as-is
            if path_obj.is_absolute() {
                return path.to_string();
            }

            // If we have a base path and the path is relative, resolve it
            if let Some(base) = preset_base_path {
                let resolved = base.join(path);
                resolved.to_string_lossy().to_string()
            } else {
                // No base path, use path as-is
                path.to_string()
            }
        };

        let mut graph = Self::new(sample_rate, buffer_size);
        let mut index_map: HashMap<u32, NodeIndex> = HashMap::new();

        // Pre-pass: compute required min port count for dynamic-port nodes from the connection list.
        // This ensures old presets (without num_ports) still size correctly regardless of
        // connection-restoration order.
        let mut required_ports: HashMap<u32, usize> = HashMap::new();
        for conn in &preset.connections {
            let entry = required_ports.entry(conn.to_node).or_insert(0);
            *entry = (*entry).max(conn.to_port + 2); // port N + 1 spare
        }

        // Create all nodes. Ids are given out in order, so to keep them, fill the gaps for now.
        let mut fillers: Vec<NodeIndex> = Vec::new();
        let mut nodes: Vec<_> = preset.nodes.iter().collect();
        if keep_ids {
            nodes.sort_by_key(|node| node.id);
        }
        for serialized_node in nodes {
            while keep_ids && index_map.len() + fillers.len() < serialized_node.id as usize {
                let filler = create_node("Gain", sample_rate, buffer_size).ok_or("No filler node")?;
                fillers.push(graph.add_node(filler));
            }
            // Create the node based on type
            let mut node = crate::audio::node_graph::nodes::create_node(&serialized_node.node_type, sample_rate, buffer_size)
                .ok_or_else(|| format!("Unknown node type: {}", serialized_node.node_type))?;

            // Pre-size dynamic-port nodes before graph.add_node() so output buffers are
            // allocated at the correct size. num_ports takes priority; fall back to
            // connection-count inference so old presets without num_ports still work.
            if serialized_node.node_type == "Mixer" {
                use crate::audio::node_graph::nodes::MixerNode;
                if let Some(mixer) = node.as_any_mut().downcast_mut::<MixerNode>() {
                    let from_conns = required_ports.get(&serialized_node.id).copied().unwrap_or(1);
                    let target = serialized_node.num_ports.map(|n| n as usize).unwrap_or(0).max(from_conns).max(1);
                    mixer.resize(target);
                }
            }
            if serialized_node.node_type == "SubtrackInputs" {
                use crate::audio::node_graph::nodes::SubtrackInputsNode;
                if let Some(si) = node.as_any_mut().downcast_mut::<SubtrackInputsNode>() {
                    let from_conns = required_ports.get(&serialized_node.id).copied().unwrap_or(0);
                    let target = serialized_node.num_ports.map(|n| n as usize).unwrap_or(0).max(from_conns);
                    if target > 0 {
                        let subtracks = (0..target)
                            .map(|i| (0u32, format!("Subtrack {}", i + 1)))
                            .collect();
                        si.update_subtracks(subtracks, buffer_size);
                    }
                }
            }

            // VoiceAllocator needs its template graph deserialized and set
            if serialized_node.node_type == "VoiceAllocator" {
                if let Some(ref template_preset) = serialized_node.template_graph {
                    if let Some(va) = node.as_any_mut().downcast_mut::<VoiceAllocatorNode>() {
                        let template_graph = Self::deserialize(template_preset, sample_rate, buffer_size, preset_base_path, embedded_assets, keep_ids)?;
                        *va.template_graph_mut() = template_graph;
                        va.rebuild_voices();
                    }
                }
            }

            let node_idx = graph.add_node(node);
            index_map.insert(serialized_node.id, node_idx);

            // Restore script source for Script nodes (must come before parameter setting
            // since set_script rebuilds parameters)
            if let Some(ref source) = serialized_node.script_source {
                if serialized_node.node_type == "Script" {
                    use crate::audio::node_graph::nodes::ScriptNode;
                    if let Some(graph_node) = graph.graph.node_weight_mut(node_idx) {
                        if let Some(script_node) = graph_node.node.as_any_mut().downcast_mut::<ScriptNode>() {
                            if let Err(e) = script_node.set_script(source) {
                                eprintln!("Warning: failed to compile script for node {}: {}", serialized_node.id, e);
                            }
                        }
                    }
                }
            }

            // Arpeggiators saved before this parameter existed held their note
            const ARP_UNWIRED: u32 = crate::audio::node_graph::nodes::ARPEGGIATOR_PARAM_UNWIRED;
            if serialized_node.node_type == "Arpeggiator" && !serialized_node.parameters.contains_key(&ARP_UNWIRED) {
                if let Some(graph_node) = graph.graph.node_weight_mut(node_idx) {
                    graph_node.node.set_parameter(ARP_UNWIRED, 0.0);
                }
            }

            // Set parameters (after script compilation so param slots exist)
            for (&param_id, &value) in &serialized_node.parameters {
                if let Some(graph_node) = graph.graph.node_weight_mut(node_idx) {
                    graph_node.node.set_parameter(param_id, value);
                }
            }

            // Restore sample data for sampler nodes
            if let Some(ref sample_data) = serialized_node.sample_data {
                match sample_data {
                    crate::audio::node_graph::preset::SampleData::SimpleSampler { file_path, embedded_data, root_note } => {
                        // Load sample into SimpleSampler
                        if let Some(graph_node) = graph.graph.node_weight_mut(node_idx) {
                            // Downcast using safe Any trait
                            if let Some(sampler_node) = graph_node.node.as_any_mut().downcast_mut::<SimpleSamplerNode>() {
                                if let Some(root_note) = root_note {
                                    sampler_node.set_root_note(*root_note);
                                }

                                // Try embedded data first, then fall back to file path
                                if let Some(ref embedded) = embedded_data {
                                    use base64::{Engine as _, engine::general_purpose};

                                    // Decode base64
                                    if let Ok(bytes) = general_purpose::STANDARD.decode(&embedded.data_base64) {
                                        // Convert bytes back to f32 samples
                                        let samples: Vec<f32> = bytes
                                            .chunks_exact(4)
                                            .map(|chunk| {
                                                f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
                                            })
                                            .collect();

                                        sampler_node.set_sample(samples, embedded.sample_rate as f32);
                                        sampler_node.set_sample_path(file_path.clone());
                                    }
                                } else if let Some(ref path) = file_path {
                                    // Check embedded assets map first (from .lbins bundle)
                                    let loaded = if let Some(assets) = embedded_assets {
                                        if let Some(bytes) = assets.get(path.as_str()) {
                                            match crate::audio::sample_loader::load_audio_from_bytes(bytes, path) {
                                                Ok(data) => {
                                                    sampler_node.set_sample(data.samples, data.sample_rate as f32);
                                                    true
                                                }
                                                Err(e) => {
                                                    eprintln!("Failed to decode bundled sample {}: {}", path, e);
                                                    false
                                                }
                                            }
                                        } else { false }
                                    } else { false };

                                    if !loaded {
                                        // Fall back to loading from filesystem
                                        let resolved_path = resolve_sample_path(path);
                                        if let Err(e) = sampler_node.load_sample_from_file(&resolved_path) {
                                            eprintln!("Failed to load sample from {}: {}", resolved_path, e);
                                            // Don't lose it from the project when that's saved
                                            sampler_node.set_sample_path(Some(resolved_path));
                                        }
                                    }
                                }
                            }
                        }
                    }
                    crate::audio::node_graph::preset::SampleData::MultiSampler { layers } => {
                        // Load layers into MultiSampler
                        if let Some(graph_node) = graph.graph.node_weight_mut(node_idx) {
                            // Downcast using safe Any trait
                            if let Some(multi_sampler_node) = graph_node.node.as_any_mut().downcast_mut::<MultiSamplerNode>() {
                                for layer in layers {
                                    // Try embedded data first, then fall back to file path
                                    if let Some(ref embedded) = layer.embedded_data {
                                        use base64::{Engine as _, engine::general_purpose};

                                        // Decode base64
                                        if let Ok(bytes) = general_purpose::STANDARD.decode(&embedded.data_base64) {
                                            // Convert bytes back to f32 samples
                                            let samples: Vec<f32> = bytes
                                                .chunks_exact(4)
                                                .map(|chunk| {
                                                    f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]])
                                                })
                                                .collect();

                                            multi_sampler_node.add_layer(
                                                layer.file_path.clone(),
                                                samples,
                                                embedded.sample_rate as f32,
                                                layer.key_min,
                                                layer.key_max,
                                                layer.root_key,
                                                layer.velocity_min,
                                                layer.velocity_max,
                                                layer.loop_start,
                                                layer.loop_end,
                                                layer.loop_mode,
                                            );
                                        }
                                    } else if let Some(ref path) = layer.file_path {
                                        // Check embedded assets map first (from .lbins bundle)
                                        let loaded = if let Some(assets) = embedded_assets {
                                            if let Some(bytes) = assets.get(path.as_str()) {
                                                match crate::audio::sample_loader::load_audio_from_bytes(bytes, path) {
                                                    Ok(data) => {
                                                        multi_sampler_node.add_layer(
                                                            None,
                                                            data.samples,
                                                            data.sample_rate as f32,
                                                            layer.key_min,
                                                            layer.key_max,
                                                            layer.root_key,
                                                            layer.velocity_min,
                                                            layer.velocity_max,
                                                            layer.loop_start,
                                                            layer.loop_end,
                                                            layer.loop_mode,
                                                        );
                                                        true
                                                    }
                                                    Err(e) => {
                                                        eprintln!("Failed to decode bundled sample layer {}: {}", path, e);
                                                        false
                                                    }
                                                }
                                            } else { false }
                                        } else { false };

                                        if !loaded {
                                            // Fall back to loading from filesystem
                                            let resolved_path = resolve_sample_path(path);
                                            if let Err(e) = multi_sampler_node.load_layer_from_file(
                                                &resolved_path,
                                                layer.key_min,
                                                layer.key_max,
                                                layer.root_key,
                                                layer.velocity_min,
                                                layer.velocity_max,
                                                layer.loop_start,
                                                layer.loop_end,
                                                layer.loop_mode,
                                            ) {
                                                eprintln!("Failed to load sample layer from {}: {}", resolved_path, e);
                                                // Don't lose it from the project when that's saved
                                                multi_sampler_node.add_layer(
                                                    Some(resolved_path),
                                                    Vec::new(),
                                                    sample_rate as f32,
                                                    layer.key_min,
                                                    layer.key_max,
                                                    layer.root_key,
                                                    layer.velocity_min,
                                                    layer.velocity_max,
                                                    layer.loop_start,
                                                    layer.loop_end,
                                                    layer.loop_mode,
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Restore NAM model for AmpSim nodes
            if let Some(ref model_path) = serialized_node.nam_model_path {
                if serialized_node.node_type == "AmpSim" {
                    use crate::audio::node_graph::nodes::AmpSimNode;
                    eprintln!("[AmpSim] Preset restore: nam_model_path={:?}", model_path);
                    // A model stored in the preset/project wins over the path: the path may be gone.
                    let embedded = serialized_node.nam_model_data.as_ref().and_then(|d| {
                        use base64::{engine::general_purpose::STANDARD, Engine as _};
                        STANDARD.decode(&d.data_base64).ok().map(|bytes| (bytes, d.info.clone()))
                    });
                    if let Some(graph_node) = graph.graph.node_weight_mut(node_idx) {
                        if let Some(amp_sim) = graph_node.node.as_any_mut().downcast_mut::<AmpSimNode>() {
                            let result = if let Some((bytes, info)) = embedded {
                                eprintln!("[AmpSim] Preset: loading embedded model for {:?}", model_path);
                                amp_sim.load_embedded(model_path, bytes, info)
                            } else if model_path.starts_with("bundled:")
                                || model_path.starts_with(crate::audio::node_graph::nam_cache::TONE3000_PREFIX)
                            {
                                eprintln!("[AmpSim] Preset: loading model ref {:?}", model_path);
                                amp_sim.load_model_ref(model_path)
                            } else if let Some(bytes) = embedded_assets.and_then(|a| a.get(model_path.as_str())) {
                                eprintln!("[AmpSim] Preset: loading from bundle {:?}", model_path);
                                amp_sim.load_model_from_bytes(model_path, bytes)
                            } else {
                                let resolved_path = resolve_sample_path(model_path);
                                eprintln!("[AmpSim] Preset: loading from file {:?}", resolved_path);
                                amp_sim.load_model(&resolved_path)
                            };
                            match &result {
                                Ok(()) => eprintln!("[AmpSim] Preset: model loaded successfully"),
                                Err(e) => eprintln!("[AmpSim] Preset: failed to load NAM model: {}", e),
                            }
                        }
                    }
                }
            }

            // Restore AutomationInput display name and keyframes
            if serialized_node.node_type == "AutomationInput" {
                use crate::audio::node_graph::nodes::{AutomationInputNode, AutomationKeyframe, InterpolationType};
                if let Some(graph_node) = graph.graph.node_weight_mut(node_idx) {
                    if let Some(auto_node) = graph_node.node.as_any_mut().downcast_mut::<AutomationInputNode>() {
                        if let Some(ref name) = serialized_node.automation_display_name {
                            auto_node.set_display_name(name.clone());
                        }
                        if !serialized_node.automation_keyframes.is_empty() {
                            auto_node.clear_keyframes();
                            for kf in &serialized_node.automation_keyframes {
                                auto_node.add_keyframe(AutomationKeyframe {
                                    time: crate::time::Beats(kf.time),
                                    value: kf.value,
                                    interpolation: match kf.interpolation.as_str() {
                                        "bezier" => InterpolationType::Bezier,
                                        "step"   => InterpolationType::Step,
                                        "hold"   => InterpolationType::Hold,
                                        _        => InterpolationType::Linear,
                                    },
                                    ease_out: kf.ease_out,
                                    ease_in: kf.ease_in,
                                });
                            }
                        }
                    }
                }
            }

            // Restore position
            graph.set_node_position(node_idx, serialized_node.position.0, serialized_node.position.1);
        }

        for filler in fillers {
            graph.remove_node(filler);
        }

        // Create connections
        for conn in &preset.connections {
            let from_idx = index_map.get(&conn.from_node)
                .ok_or_else(|| format!("Connection from unknown node {}", conn.from_node))?;
            let to_idx = index_map.get(&conn.to_node)
                .ok_or_else(|| format!("Connection to unknown node {}", conn.to_node))?;

            graph.connect(*from_idx, conn.from_port, *to_idx, conn.to_port)
                .map_err(|e| format!("Failed to connect nodes: {:?}", e))?;
        }

        // Set MIDI targets
        for &target_id in &preset.midi_targets {
            if let Some(&target_idx) = index_map.get(&target_id) {
                graph.set_midi_target(target_idx, true);
            }
        }

        // Set output node
        if let Some(output_id) = preset.output_node {
            if let Some(&output_idx) = index_map.get(&output_id) {
                graph.output_node = Some(output_idx);
            }
        }

        // Restore frontend groups (stored opaquely)
        graph.frontend_groups = preset.groups.clone();
        graph.loaded_preset = preset.loaded_preset.clone();

        Ok(graph)
    }

    /// Serialize some nodes, with every connection that touches them, for the clipboard. Samples
    /// that can't be reloaded from a file are embedded. The clipboard is visible to other apps,
    /// so amp models are embedded only where redistribution is allowed (never TONE3000's).
    pub fn copy_nodes(&self, ids: &[u32]) -> crate::audio::node_graph::preset::GraphPreset {
        self.fragment(ids, crate::audio::node_graph::preset::NamEmbed::Shareable)
    }

    fn fragment(&self, ids: &[u32], nam: crate::audio::node_graph::preset::NamEmbed) -> crate::audio::node_graph::preset::GraphPreset {
        let ids: Vec<u32> = ids.iter().copied()
            .filter(|&id| self.graph.contains_node(NodeIndex::new(id as usize)))
            .collect();
        self.serialize("Nodes", Some(&ids), EmbedSamples::Unreadable, nam)
    }

    /// Remove some nodes, returning what `NodeFragment::restoring` needs to put them back.
    pub fn take_nodes(&mut self, ids: &[u32]) -> crate::audio::node_graph::preset::GraphPreset {
        // Kept in memory for undo, never shared, so even TONE3000 models are embedded: putting
        // the nodes back must give an identical amp.
        let taken = self.fragment(ids, crate::audio::node_graph::preset::NamEmbed::All);
        // The graph hands out the most recently freed index first, so removing in reverse means
        // that inserting the nodes again in order gives each its old id back. Other actions in
        // the undo history refer to nodes by id.
        for node in taken.nodes.iter().rev() {
            self.remove_node(NodeIndex::new(node.id as usize));
        }
        let removed: Vec<u32> = taken.nodes.iter().map(|n| n.id).collect();
        crate::audio::node_graph::preset::SerializedGroup::forget_nodes(&mut self.frontend_groups, &removed);
        taken
    }

    /// Move a fragment's nodes into this graph, as members of `into_groups`.
    /// Returns their new ids, in the fragment's order.
    pub fn insert_nodes(&mut self, fragment: NodeFragment, into_groups: &[u32]) -> Vec<u32> {
        use crate::audio::node_graph::preset::SerializedGroup;
        let NodeFragment { graph: mut source, ids: old_ids, links, groups } = fragment;

        let edges: Vec<(usize, usize, Connection)> = source.graph.edge_references()
            .map(|e| (e.source().index(), e.target().index(), e.weight().clone()))
            .collect();

        let mut new_ids: Vec<NodeIndex> = Vec::with_capacity(old_ids.len());
        for i in 0..old_ids.len() {
            let old = NodeIndex::new(i);
            let node = source.graph.remove_node(old).expect("fragment nodes are numbered from 0");
            let new = self.graph.add_node(node);
            if let Some((x, y)) = source.get_node_position(old) {
                self.set_node_position(new, x, y);
            }
            new_ids.push(new);
        }
        self.topo_cache = None;

        let remap = |id: u32| old_ids.iter().position(|&old| old == id).map(|i| new_ids[i]);
        let wires = edges.into_iter()
            .map(|(from, to, c)| (new_ids[from], c.from_port, new_ids[to], c.to_port))
            .chain(links.iter().map(|c| (
                remap(c.from_node).unwrap_or(NodeIndex::new(c.from_node as usize)),
                c.from_port,
                remap(c.to_node).unwrap_or(NodeIndex::new(c.to_node as usize)),
                c.to_port,
            )));
        for (from, from_port, to, to_port) in wires {
            if let Err(e) = self.connect(from, from_port, to, to_port) {
                eprintln!("Couldn't connect inserted node: {:?}", e);
            }
        }

        for target in &source.midi_targets {
            self.set_midi_target(new_ids[target.index()], true);
        }
        if self.output_node.is_none() {
            self.output_node = source.output_node.map(|idx| new_ids[idx.index()]);
        }

        if let Some(mut groups) = groups {
            // Put the nodes back in their groups, unless groups were edited in the meantime
            let mut without_nodes = groups.clone();
            SerializedGroup::forget_nodes(&mut without_nodes, &old_ids);
            if without_nodes == self.frontend_groups {
                let remap = |id: &mut u32| if let Some(new) = remap(*id) { *id = new.index() as u32 };
                for group in &mut groups {
                    group.member_nodes.iter_mut().for_each(remap);
                    for c in group.boundary_inputs.iter_mut().chain(&mut group.boundary_outputs) {
                        remap(&mut c.external_node);
                        remap(&mut c.internal_node);
                    }
                }
                self.frontend_groups = groups;
            }
        }
        let new_ids: Vec<u32> = new_ids.iter().map(|idx| idx.index() as u32).collect();
        for group in self.frontend_groups.iter_mut().filter(|g| into_groups.contains(&g.id)) {
            group.member_nodes.extend(&new_ids);
        }
        new_ids
    }
}

/// Nodes ready to be inserted into a graph, with their samples and models loaded.
pub struct NodeFragment {
    /// Holds only the nodes, numbered from 0
    graph: AudioGraph,
    /// The id each node had where it came from
    ids: Vec<u32>,
    /// Connections to nodes outside the fragment, using the original ids
    links: Vec<crate::audio::node_graph::preset::SerializedConnection>,
    /// All of the graph's groups from before the nodes were taken
    groups: Option<Vec<crate::audio::node_graph::preset::SerializedGroup>>,
}

impl NodeFragment {
    /// A copy of the nodes, connected to each other but to nothing else
    pub fn copying(preset: &crate::audio::node_graph::preset::GraphPreset, sample_rate: u32, buffer_size: usize) -> Result<Self, String> {
        let ids: Vec<u32> = preset.nodes.iter().map(|n| n.id).collect();
        let mut inner = preset.clone();
        inner.connections.retain(|c| ids.contains(&c.from_node) && ids.contains(&c.to_node));
        inner.groups.clear();
        let graph = AudioGraph::from_preset(&inner, sample_rate, buffer_size, None, None)?;
        Ok(Self { graph, ids, links: Vec::new(), groups: None })
    }

    /// The nodes returned by `take_nodes`, to go back where they were
    pub fn restoring(preset: &crate::audio::node_graph::preset::GraphPreset, sample_rate: u32, buffer_size: usize) -> Result<Self, String> {
        let mut fragment = Self::copying(preset, sample_rate, buffer_size)?;
        fragment.links = preset.connections.iter()
            .filter(|c| fragment.ids.contains(&c.from_node) != fragment.ids.contains(&c.to_node))
            .cloned()
            .collect();
        fragment.groups = Some(preset.groups.clone());
        Ok(fragment)
    }
}

impl std::fmt::Debug for NodeFragment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeFragment").field("ids", &self.ids).finish_non_exhaustive()
    }
}

#[cfg(test)]
mod node_fragment_tests {
    use super::*;
    use crate::audio::node_graph::nodes::{create_node, MultiSamplerNode, SimpleSamplerNode, LoopMode, VoiceAllocatorNode};
    use crate::audio::node_graph::preset::{GraphPreset, SerializedGroup, SampleData};

    const RATE: u32 = 48000;
    const SIZE: usize = 512;

    fn add(graph: &mut AudioGraph, kind: &str) -> u32 {
        let idx = graph.add_node(create_node(kind, RATE, SIZE).unwrap());
        graph.set_node_position(idx, idx.index() as f32 * 10.0, 5.0);
        idx.index() as u32
    }

    fn wire(graph: &mut AudioGraph, from: u32, from_port: usize, to: u32, to_port: usize) {
        graph.connect(NodeIndex::new(from as usize), from_port, NodeIndex::new(to as usize), to_port).unwrap();
    }

    fn set(graph: &mut AudioGraph, id: u32, param: u32, value: f32) {
        graph.get_node_mut(NodeIndex::new(id as usize)).unwrap().set_parameter(param, value);
    }

    fn get(graph: &AudioGraph, id: u32, param: u32) -> f32 {
        graph.get_node(NodeIndex::new(id as usize)).unwrap().get_parameter(param)
    }

    /// Everything that should survive taking nodes out and putting them back, in a stable order
    fn snapshot(graph: &AudioGraph) -> String {
        let mut p: GraphPreset = graph.to_preset("");
        p.connections.sort_by_key(|c| (c.from_node, c.from_port, c.to_node, c.to_port));
        p.midi_targets.sort();
        let nodes: Vec<_> = p.nodes.iter().map(|n| {
            let mut params: Vec<_> = n.parameters.iter().map(|(k, v)| (*k, *v)).collect();
            params.sort_by_key(|(k, _)| *k);
            (n.id, &n.node_type, n.position, params)
        }).collect();
        format!("{:?} {:?} {:?} {:?} {:?}", nodes, p.connections, p.midi_targets, p.output_node, p.groups)
    }

    /// MidiInput 0 -> MidiToCV 1 -> Oscillator 2 -> Gain 3 -> AudioOutput 4
    fn synth() -> AudioGraph {
        let mut g = AudioGraph::new(RATE, SIZE);
        let ids: Vec<u32> = ["MidiInput", "MidiToCV", "Oscillator", "Gain", "AudioOutput"]
            .iter().map(|kind| add(&mut g, kind)).collect();
        assert_eq!(ids, [0, 1, 2, 3, 4]);
        for (from, to) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
            wire(&mut g, from, 0, to, 0);
        }
        g.set_midi_target(NodeIndex::new(0), true);
        g.set_output_node(Some(NodeIndex::new(4)));
        set(&mut g, 3, 0, 0.25);
        g.set_frontend_groups(vec![SerializedGroup {
            id: 7, name: "Voice".into(), member_nodes: vec![2, 3], position: (0.0, 0.0),
            boundary_inputs: vec![], boundary_outputs: vec![], parent_group_id: None,
        }]);
        g
    }

    #[test]
    fn taken_nodes_go_back_exactly_where_they_were() {
        for ids in [vec![3], vec![2, 3], vec![3, 1, 2], vec![0, 4], vec![4, 3, 2, 1, 0]] {
            let mut g = synth();
            let before = snapshot(&g);
            // Twice, as with undo, redo, undo
            for _ in 0..2 {
                let taken = g.take_nodes(&ids);
                assert_eq!(g.node_count(), 5 - ids.len());
                let fragment = NodeFragment::restoring(&taken, RATE, SIZE).unwrap();
                assert_eq!(g.insert_nodes(fragment, &[]), ids);
                assert_eq!(snapshot(&g), before, "{ids:?}");
            }
        }
    }

    #[test]
    fn nodes_move_out_of_a_voice_allocator() {
        let mut template = synth();
        let mut track = AudioGraph::new(RATE, SIZE);
        add(&mut track, "MidiInput");
        track.set_frontend_groups(vec![SerializedGroup {
            id: 1, name: "G".into(), member_nodes: vec![0], position: (0.0, 0.0),
            boundary_inputs: vec![], boundary_outputs: vec![], parent_group_id: None,
        }]);

        let cut = template.take_nodes(&[1, 2, 3]);
        assert!(template.to_preset("").groups.is_empty(), "the emptied group is dropped");
        let fragment = NodeFragment::copying(&cut, RATE, SIZE).unwrap();
        assert_eq!(track.insert_nodes(fragment, &[1]), [1, 2, 3]);

        let p = track.to_preset("");
        let mut wires: Vec<_> = p.connections.iter().map(|c| (c.from_node, c.to_node)).collect();
        wires.sort();
        assert_eq!(wires, [(1, 2), (2, 3)], "connected to each other only");
        assert_eq!(get(&track, 3, 0), 0.25);
        assert_eq!(p.groups[0].member_nodes, [0, 1, 2, 3]);
    }

    #[test]
    fn samples_without_a_file_are_copied() {
        let mut g = AudioGraph::new(RATE, SIZE);
        let (simple, multi) = (add(&mut g, "SimpleSampler"), add(&mut g, "MultiSampler"));
        let samples: Vec<f32> = (0..150_000).map(|i| (i % 100) as f32 / 100.0).collect();
        let node = g.get_node_mut(NodeIndex::new(simple as usize)).unwrap();
        let s = node.as_any_mut().downcast_mut::<SimpleSamplerNode>().unwrap();
        s.set_sample(samples.clone(), 44100.0);
        s.set_root_note(50);
        let node = g.get_node_mut(NodeIndex::new(multi as usize)).unwrap();
        node.as_any_mut().downcast_mut::<MultiSamplerNode>().unwrap()
            .add_layer(None, samples.clone(), 44100.0, 10, 90, 60, 0, 127, None, None, LoopMode::OneShot);

        // Through JSON, as on the clipboard, and then into a second copy
        let mut ids = vec![simple, multi];
        for _ in 0..2 {
            let json = serde_json::to_string(&g.copy_nodes(&ids)).unwrap();
            let preset: GraphPreset = serde_json::from_str(&json).unwrap();
            ids = g.insert_nodes(NodeFragment::copying(&preset, RATE, SIZE).unwrap(), &[]);
        }
        let node = g.get_node(NodeIndex::new(ids[0] as usize)).unwrap();
        let s = node.as_any().downcast_ref::<SimpleSamplerNode>().unwrap();
        assert_eq!(s.get_sample_data_for_embedding(), (samples.clone(), 44100.0));
        assert_eq!(s.root_note(), 50);
        let node = g.get_node(NodeIndex::new(ids[1] as usize)).unwrap();
        let m = node.as_any().downcast_ref::<MultiSamplerNode>().unwrap();
        assert_eq!(m.get_layer_data(0), Some((samples, 44100.0)));
        assert_eq!((m.get_layers_info()[0].key_min, m.get_layers_info()[0].key_max), (10, 90));

        // Large samples stay out of the state that's queried to draw the graph
        let p = g.to_preset("");
        assert!(matches!(&p.nodes[0].sample_data, Some(SampleData::SimpleSampler { embedded_data: None, .. })));
    }

    /// Nodes pasted into a voice allocator sound: samplers used to lose their sample in each voice.
    #[test]
    fn sampler_plays_inside_a_voice_allocator() {
        let mut va = VoiceAllocatorNode::new("VA", RATE, SIZE);
        let g = va.template_graph_mut();
        let cv = add(g, "MidiToCV");
        let sampler = add(g, "SimpleSampler");
        g.get_node_mut(NodeIndex::new(sampler as usize)).unwrap()
            .as_any_mut().downcast_mut::<SimpleSamplerNode>().unwrap()
            .set_sample(vec![0.5; 4800], RATE as f32);
        wire(g, 0, 0, cv, 0);
        wire(g, cv, 0, sampler, 0);
        wire(g, cv, 1, sampler, 1);
        wire(g, sampler, 0, 1, 0);
        va.rebuild_voices();

        let mut out = vec![0.0; SIZE];
        let note = MidiEvent::note_on(Beats::ZERO, 0, 69, 100);
        va.process(&[], &mut [&mut out], &[&[note]], &mut [], RATE);
        assert!(out.iter().any(|s| s.abs() > 0.1));
    }

    #[test]
    fn arpeggiator_drives_midi_nodes() {
        let mut g = AudioGraph::new(RATE, SIZE);
        let input = add(&mut g, "MidiInput");
        let arp = add(&mut g, "Arpeggiator");
        let cv = add(&mut g, "MidiToCV");
        g.set_midi_target(NodeIndex::new(input as usize), true);
        wire(&mut g, input, 0, arp, 0);
        wire(&mut g, arp, 2, cv, 0);
        let mut out = vec![0.0; SIZE];
        g.process(&mut out, &[MidiEvent::note_on(Beats::ZERO, 0, 81, 100)], Beats::ZERO, false);
        let gate = &g.get_graph_node(NodeIndex::new(cv as usize)).unwrap().output_buffers[1];
        assert_eq!(gate[10], 1.0);
        assert!(g.connect(NodeIndex::new(0), 0, NodeIndex::new(arp as usize), 1).is_err());
    }

    #[test]
    fn arpeggiator_without_a_phase_runs_or_holds() {
        // (timeline moving, setting, tempo, notes expected in 2 seconds)
        for (playing, setting, bpm, expected) in [(false, 1.0, 120.0, 16), (true, 1.0, 120.0, 16), (false, 1.0, 60.0, 8), (false, 0.0, 120.0, 1)] {
            let mut g = AudioGraph::new(RATE, SIZE);
            g.set_tempo(bpm, 4);
            let [input, arp] = ["MidiInput", "Arpeggiator"].map(|kind| add(&mut g, kind));
            assert_eq!(get(&g, arp, 4), 1.0);
            set(&mut g, arp, 4, setting);
            set(&mut g, arp, 0, 1.0); // "All/Cycle" makes no difference without a phase
            g.set_midi_target(NodeIndex::new(input as usize), true);
            wire(&mut g, input, 0, arp, 0);

            let chord = [60u8, 64, 67].map(|n| MidiEvent::note_on(Beats::ZERO, 0, n, 100));
            let mut notes = 0;
            for block in 0..187 {
                let time = if playing { (block * SIZE) as f64 / RATE as f64 * bpm as f64 / 60.0 } else { 0.0 };
                g.process(&mut vec![0.0; SIZE * 2], if block == 0 { &chord } else { &[] }, Beats(time), playing);
                let node = g.get_graph_node(NodeIndex::new(arp as usize)).unwrap();
                notes += node.midi_output_buffers[0].iter().filter(|e| e.is_note_on()).count();
            }
            assert_eq!(notes, expected, "playing {playing}, setting {setting}, {bpm} bpm");
        }
    }

    #[test]
    fn arpeggiators_from_older_projects_still_hold() {
        let mut g = AudioGraph::new(RATE, SIZE);
        let arp = add(&mut g, "Arpeggiator");
        let mut preset = g.to_preset("");
        let reload = |p: &GraphPreset| get(&AudioGraph::from_preset(p, RATE, SIZE, None, None).unwrap(), arp, 4);
        assert_eq!(reload(&preset), 1.0);
        preset.nodes[0].parameters.remove(&4);
        assert_eq!(reload(&preset), 0.0);
    }

    /// Every step must restart an envelope, through the arpeggiator's gate and through its MIDI.
    #[test]
    fn arpeggiator_restarts_envelopes_on_each_step() {
        for (retrigger, expected) in [(1.0, 8), (0.0, 1)] {
            for (via_midi, keys) in [(true, 3), (true, 1), (false, 3), (false, 1)] {
                let mut g = AudioGraph::new(RATE, SIZE);
                let [input, beat, arp, cv, adsr] =
                    ["MidiInput", "Beat", "Arpeggiator", "MidiToCV", "ADSR"].map(|kind| add(&mut g, kind));
                g.set_midi_target(NodeIndex::new(input as usize), true);
                set(&mut g, arp, 3, retrigger);
                wire(&mut g, input, 0, arp, 0);
                wire(&mut g, beat, 1, arp, 1);
                wire(&mut g, arp, 2, cv, 0);
                if via_midi { wire(&mut g, cv, 1, adsr, 0) } else { wire(&mut g, arp, 1, adsr, 0) }

                let chord: Vec<_> = [60u8, 64, 67][..keys].iter()
                    .map(|&n| MidiEvent::note_on(Beats::ZERO, 0, n, 100)).collect();
                let (mut pitches, mut attacks, mut level, mut rising) = (Vec::new(), 0, 0.0, false);
                for block in 0..374 { // just under 4 seconds at 120 bpm: 8 quarter notes
                    let mut out = vec![0.0; SIZE * 2];
                    g.process(&mut out, if block == 0 { &chord } else { &[] }, Beats::ZERO, false);
                    let output = |id: u32| &g.get_graph_node(NodeIndex::new(id as usize)).unwrap().output_buffers[0][..SIZE];
                    pitches.extend_from_slice(output(cv));
                    pitches.dedup();
                    for &v in output(adsr) {
                        if v > level + 1e-6 {
                            attacks += !rising as u32;
                            rising = true;
                        } else if v < level - 1e-6 {
                            rising = false;
                        }
                        level = v;
                    }
                }
                assert_eq!(pitches.len(), if keys == 1 { 1 } else { 8 });
                // With retrigger off, different MIDI notes are still separate notes
                let expected = if via_midi && keys > 1 { 8 } else { expected };
                assert_eq!(attacks, expected, "retrigger {retrigger}, via_midi {via_midi}, {keys} keys");
            }
        }
    }
}
