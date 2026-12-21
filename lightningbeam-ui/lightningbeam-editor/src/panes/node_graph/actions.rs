//! Node Graph Actions
//!
//! Implements the Action trait for node graph operations, ensuring undo/redo support

use super::backend::BackendNodeId;
use super::wiring::Wire;
use lightningbeam_core::action::{Action, BackendContext};
use lightningbeam_core::document::Document;
use uuid::Uuid;

/// Node graph action variants
///
/// Note: Node graph state is managed by the audio backend, not the document.
/// Therefore, execute() and rollback() are no-ops, and all work happens in
/// execute_backend() and rollback_backend().
pub enum NodeGraphAction {
    AddNode(AddNodeAction),
    NodeSet(NodeSetAction),
    Rewire(RewireAction),
    #[allow(dead_code)]
    MoveNode(MoveNodeAction),
    Connect(ConnectAction),
    Disconnect(DisconnectAction),
    SetParameter(SetParameterAction),
}

impl Action for NodeGraphAction {
    fn execute(&mut self, _document: &mut Document) -> Result<(), String> {
        // Node graph state is in the audio backend, not document
        Ok(())
    }

    fn rollback(&mut self, _document: &mut Document) -> Result<(), String> {
        Ok(())
    }

    fn changes_node_graph(&self) -> bool {
        true
    }

    fn description(&self) -> String {
        match self {
            NodeGraphAction::AddNode(a) => a.description(),
            NodeGraphAction::NodeSet(a) => a.description(),
            NodeGraphAction::Rewire(a) => a.description(),
            NodeGraphAction::MoveNode(a) => a.description(),
            NodeGraphAction::Connect(a) => a.description(),
            NodeGraphAction::Disconnect(a) => a.description(),
            NodeGraphAction::SetParameter(a) => a.description(),
        }
    }

    fn execute_backend(
        &mut self,
        backend: &mut BackendContext,
        document: &Document,
    ) -> Result<(), String> {
        match self {
            NodeGraphAction::AddNode(a) => a.execute_backend(backend, document),
            NodeGraphAction::NodeSet(a) => a.execute_backend(backend, document),
            NodeGraphAction::Rewire(a) => a.execute_backend(backend, document),
            NodeGraphAction::MoveNode(a) => a.execute_backend(backend, document),
            NodeGraphAction::Connect(a) => a.execute_backend(backend, document),
            NodeGraphAction::Disconnect(a) => a.execute_backend(backend, document),
            NodeGraphAction::SetParameter(a) => a.execute_backend(backend, document),
        }
    }

    fn rollback_backend(
        &mut self,
        backend: &mut BackendContext,
        document: &Document,
    ) -> Result<(), String> {
        match self {
            NodeGraphAction::AddNode(a) => a.rollback_backend(backend, document),
            NodeGraphAction::NodeSet(a) => a.rollback_backend(backend, document),
            NodeGraphAction::Rewire(a) => a.rollback_backend(backend, document),
            NodeGraphAction::MoveNode(a) => a.rollback_backend(backend, document),
            NodeGraphAction::Connect(a) => a.rollback_backend(backend, document),
            NodeGraphAction::Disconnect(a) => a.rollback_backend(backend, document),
            NodeGraphAction::SetParameter(a) => a.rollback_backend(backend, document),
        }
    }
}

// ============================================================================
// AddNodeAction
// ============================================================================

pub struct AddNodeAction {
    /// Layer ID (maps to backend track ID)
    layer_id: Uuid,

    /// Node type to add
    node_type: String,

    /// Position in canvas coordinates
    position: (f32, f32),

    /// Backend node ID (stored after execute for rollback)
    backend_node_id: Option<BackendNodeId>,
}

impl AddNodeAction {
    pub fn new(layer_id: Uuid, node_type: String, position: (f32, f32)) -> Self {
        Self {
            layer_id,
            node_type,
            position,
            backend_node_id: None,
        }
    }

    fn description(&self) -> String {
        format!("Add {} node", self.node_type)
    }

    fn execute_backend(
        &mut self,
        backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        let controller = backend
            .audio_controller
            .as_mut()
            .ok_or("Audio controller not available")?;

        let track_id = backend
            .layer_to_track_map
            .get(&self.layer_id)
            .ok_or("Track not found")?;

        // Get graph state before adding node to see what nodes exist
        let before_json = controller.query_graph_state(*track_id)?;
        let before_state: daw_backend::audio::node_graph::GraphPreset =
            serde_json::from_str(&before_json)
                .map_err(|e| format!("Failed to parse before graph state: {}", e))?;

        // Add node to backend (async command via ring buffer)
        controller.graph_add_node(*track_id, self.node_type.clone(), self.position.0, self.position.1);

        // The command is in the ring buffer. The next query_graph_state call will go through
        // the audio thread's process(), which drains commands BEFORE processing queries.
        // So a single query after the push should see the new node.
        // We retry a few times in case the audio thread hasn't woken up yet.
        let before_ids: std::collections::HashSet<_> = before_state.nodes.iter().map(|n| n.id).collect();
        let mut new_node = None;
        for attempt in 0..10 {
            // Sleep longer on first attempt to ensure audio callback has run
            std::thread::sleep(std::time::Duration::from_millis(if attempt == 0 { 10 } else { 5 }));
            match controller.query_graph_state(*track_id) {
                Ok(after_json) => {
                    if let Ok(after_state) = serde_json::from_str::<daw_backend::audio::node_graph::GraphPreset>(&after_json) {
                        if let Some(node) = after_state.nodes.iter().find(|n| !before_ids.contains(&n.id)) {
                            new_node = Some((node.id, node.node_type.clone()));
                            break;
                        }
                    }
                }
                Err(_) => {}
            }
        }
        let (new_node_id, _) = new_node.ok_or("Failed to find newly added node in graph state after retries")?;

        // Store the backend node ID
        self.backend_node_id = Some(BackendNodeId::Audio(
            petgraph::stable_graph::NodeIndex::new(new_node_id as usize)
        ));

        Ok(())
    }

    fn rollback_backend(
        &mut self,
        backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        if let Some(backend_id) = self.backend_node_id {
            let controller = backend
                .audio_controller
                .as_mut()
                .ok_or("Audio controller not available")?;

            let track_id = backend
                .layer_to_track_map
                .get(&self.layer_id)
                .ok_or("Track not found")?;

            controller.graph_remove_node(*track_id, backend_id.index());
        }

        Ok(())
    }
}

// ============================================================================
// NodeSetAction
// ============================================================================

/// Pasting or deleting a set of nodes, at track level or in a voice allocator's template
pub struct NodeSetAction {
    layer_id: Uuid,
    voice_allocator_id: Option<u32>,
    description: &'static str,
    /// Whether doing (rather than undoing) this action adds the nodes
    adds: bool,
    nodes: NodeSet,
}

enum NodeSet {
    /// In the graph, with these ids
    Present(Vec<u32>),
    /// Taken out of the graph
    Taken(daw_backend::GraphPreset),
}

impl NodeSetAction {
    /// Nodes that were just pasted
    pub fn pasted(layer_id: Uuid, voice_allocator_id: Option<u32>, ids: Vec<u32>) -> Self {
        Self { layer_id, voice_allocator_id, description: "Paste nodes", adds: true, nodes: NodeSet::Present(ids) }
    }

    /// Nodes that were just taken out of the graph
    pub fn deleted(layer_id: Uuid, voice_allocator_id: Option<u32>, taken: daw_backend::GraphPreset, description: &'static str) -> Self {
        Self { layer_id, voice_allocator_id, description, adds: false, nodes: NodeSet::Taken(taken) }
    }

    fn description(&self) -> String {
        self.description.to_string()
    }

    fn execute_backend(&mut self, backend: &mut BackendContext, _document: &Document) -> Result<(), String> {
        self.set_present(self.adds, backend)
    }

    fn rollback_backend(&mut self, backend: &mut BackendContext, _document: &Document) -> Result<(), String> {
        self.set_present(!self.adds, backend)
    }

    fn set_present(&mut self, present: bool, backend: &mut BackendContext) -> Result<(), String> {
        let controller = backend.audio_controller.as_mut().ok_or("Audio controller not available")?;
        let track_id = *backend.layer_to_track_map.get(&self.layer_id).ok_or("Track not found")?;
        self.nodes = match &self.nodes {
            NodeSet::Present(ids) if !present => {
                NodeSet::Taken(controller.take_graph_nodes(track_id, self.voice_allocator_id, ids.clone())?)
            }
            NodeSet::Taken(nodes) if present => {
                NodeSet::Present(controller.restore_graph_nodes(track_id, self.voice_allocator_id, nodes)?)
            }
            _ => return Ok(()),
        };
        Ok(())
    }
}

// ============================================================================
// RewireAction
// ============================================================================

/// A change of cables, along with the node it makes room for or closes the gap after, if any.
/// Undone in one step.
pub struct RewireAction {
    layer_id: Uuid,
    voice_allocator_id: Option<u32>,
    description: &'static str,
    nodes: Option<NodeSetAction>,
    /// Cables to remove, and to add
    cut: Vec<Wire>,
    join: Vec<Wire>,
}

impl RewireAction {
    pub fn new(
        layer_id: Uuid,
        voice_allocator_id: Option<u32>,
        description: &'static str,
        nodes: Option<NodeSetAction>,
        cut: Vec<Wire>,
        join: Vec<Wire>,
    ) -> Self {
        Self { layer_id, voice_allocator_id, description, nodes, cut, join }
    }

    fn description(&self) -> String {
        self.description.to_string()
    }

    /// Swap some cables for others. Connecting to an input replaces its cable, so those aren't
    /// removed first: that would shrink a mixer, which may need the port.
    pub fn swap_wires(controller: &mut daw_backend::EngineController, track: u32, va: Option<u32>, cut: &[Wire], join: &[Wire]) {
        for w in cut.iter().filter(|c| !join.iter().any(|j| (j.to, j.to_port) == (c.to, c.to_port))) {
            match va {
                Some(va) => controller.graph_disconnect_in_template(track, va, w.from, w.from_port, w.to, w.to_port),
                None => controller.graph_disconnect(track, w.from, w.from_port, w.to, w.to_port),
            }
        }
        for w in join {
            match va {
                Some(va) => controller.graph_connect_in_template(track, va, w.from, w.from_port, w.to, w.to_port),
                None => controller.graph_connect(track, w.from, w.from_port, w.to, w.to_port),
            }
        }
    }

    fn swap(&self, undo: bool, backend: &mut BackendContext) -> Result<(), String> {
        let controller = backend.audio_controller.as_mut().ok_or("Audio controller not available")?;
        let track = *backend.layer_to_track_map.get(&self.layer_id).ok_or("Track not found")?;
        let (cut, join) = if undo { (&self.join, &self.cut) } else { (&self.cut, &self.join) };
        Self::swap_wires(controller, track, self.voice_allocator_id, cut, join);
        Ok(())
    }

    fn execute_backend(&mut self, backend: &mut BackendContext, document: &Document) -> Result<(), String> {
        if let Some(nodes) = &mut self.nodes {
            nodes.execute_backend(backend, document)?;
        }
        self.swap(false, backend)
    }

    fn rollback_backend(&mut self, backend: &mut BackendContext, document: &Document) -> Result<(), String> {
        self.swap(true, backend)?;
        match &mut self.nodes {
            Some(nodes) => nodes.rollback_backend(backend, document),
            None => Ok(()),
        }
    }
}

// ============================================================================
// MoveNodeAction
// ============================================================================

#[allow(dead_code)]
pub struct MoveNodeAction {
    layer_id: Uuid,
    backend_node_id: BackendNodeId,
    new_position: (f32, f32),
    old_position: Option<(f32, f32)>,
}

impl MoveNodeAction {
    #[allow(dead_code)]
    pub fn new(layer_id: Uuid, backend_node_id: BackendNodeId, new_position: (f32, f32)) -> Self {
        Self {
            layer_id,
            backend_node_id,
            new_position,
            old_position: None,
        }
    }

    fn description(&self) -> String {
        "Move node".to_string()
    }

    fn execute_backend(
        &mut self,
        _backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        // TODO: Query old position and call graph_move_node() when available
        Ok(())
    }

    fn rollback_backend(
        &mut self,
        _backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        // TODO: Restore old position
        Ok(())
    }
}

// ============================================================================
// ConnectAction
// ============================================================================

pub struct ConnectAction {
    layer_id: Uuid,
    from_node: BackendNodeId,
    from_port: usize,
    to_node: BackendNodeId,
    to_port: usize,
}

impl ConnectAction {
    pub fn new(
        layer_id: Uuid,
        from_node: BackendNodeId,
        from_port: usize,
        to_node: BackendNodeId,
        to_port: usize,
    ) -> Self {
        Self {
            layer_id,
            from_node,
            from_port,
            to_node,
            to_port,
        }
    }

    fn description(&self) -> String {
        "Connect nodes".to_string()
    }

    fn execute_backend(
        &mut self,
        backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        let controller = backend
            .audio_controller
            .as_mut()
            .ok_or("Audio controller not available")?;

        let track_id = backend
            .layer_to_track_map
            .get(&self.layer_id)
            .ok_or("Track not found")?;

        controller.graph_connect(
            *track_id,
            self.from_node.index(),
            self.from_port,
            self.to_node.index(),
            self.to_port,
        );

        Ok(())
    }

    fn rollback_backend(
        &mut self,
        backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        let controller = backend
            .audio_controller
            .as_mut()
            .ok_or("Audio controller not available")?;

        let track_id = backend
            .layer_to_track_map
            .get(&self.layer_id)
            .ok_or("Track not found")?;

        controller.graph_disconnect(
            *track_id,
            self.from_node.index(),
            self.from_port,
            self.to_node.index(),
            self.to_port,
        );

        Ok(())
    }
}

// ============================================================================
// DisconnectAction
// ============================================================================

pub struct DisconnectAction {
    layer_id: Uuid,
    from_node: BackendNodeId,
    from_port: usize,
    to_node: BackendNodeId,
    to_port: usize,
}

impl DisconnectAction {
    pub fn new(
        layer_id: Uuid,
        from_node: BackendNodeId,
        from_port: usize,
        to_node: BackendNodeId,
        to_port: usize,
    ) -> Self {
        Self {
            layer_id,
            from_node,
            from_port,
            to_node,
            to_port,
        }
    }

    fn description(&self) -> String {
        "Disconnect nodes".to_string()
    }

    fn execute_backend(
        &mut self,
        backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        let controller = backend
            .audio_controller
            .as_mut()
            .ok_or("Audio controller not available")?;

        let track_id = backend
            .layer_to_track_map
            .get(&self.layer_id)
            .ok_or("Track not found")?;

        controller.graph_disconnect(
            *track_id,
            self.from_node.index(),
            self.from_port,
            self.to_node.index(),
            self.to_port,
        );

        Ok(())
    }

    fn rollback_backend(
        &mut self,
        backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        // Undo disconnect by reconnecting
        let controller = backend
            .audio_controller
            .as_mut()
            .ok_or("Audio controller not available")?;

        let track_id = backend
            .layer_to_track_map
            .get(&self.layer_id)
            .ok_or("Track not found")?;

        controller.graph_connect(
            *track_id,
            self.from_node.index(),
            self.from_port,
            self.to_node.index(),
            self.to_port,
        );

        Ok(())
    }
}

// ============================================================================
// SetParameterAction
// ============================================================================

pub struct SetParameterAction {
    layer_id: Uuid,
    backend_node_id: BackendNodeId,
    param_id: u32,
    new_value: f64,
    old_value: Option<f64>,
}

impl SetParameterAction {
    pub fn new(layer_id: Uuid, backend_node_id: BackendNodeId, param_id: u32, new_value: f64) -> Self {
        Self {
            layer_id,
            backend_node_id,
            param_id,
            new_value,
            old_value: None,
        }
    }

    fn description(&self) -> String {
        "Set parameter".to_string()
    }

    fn execute_backend(
        &mut self,
        backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        // TODO: Query and store old value before changing

        let controller = backend
            .audio_controller
            .as_mut()
            .ok_or("Audio controller not available")?;

        let track_id = backend
            .layer_to_track_map
            .get(&self.layer_id)
            .ok_or("Track not found")?;

        controller.graph_set_parameter(
            *track_id,
            self.backend_node_id.index(),
            self.param_id,
            self.new_value as f32,
        );

        Ok(())
    }

    fn rollback_backend(
        &mut self,
        backend: &mut BackendContext,
        _document: &Document,
    ) -> Result<(), String> {
        if let Some(old_value) = self.old_value {
            let controller = backend
                .audio_controller
                .as_mut()
                .ok_or("Audio controller not available")?;

            let track_id = backend
                .layer_to_track_map
                .get(&self.layer_id)
                .ok_or("Track not found")?;

            controller.graph_set_parameter(
                *track_id,
                self.backend_node_id.index(),
                self.param_id,
                old_value as f32,
            );
        }

        Ok(())
    }
}
