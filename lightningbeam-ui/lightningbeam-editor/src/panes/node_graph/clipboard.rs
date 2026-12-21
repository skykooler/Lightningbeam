//! Copying, cutting, pasting and deleting nodes, at track level or inside a voice allocator.

use super::*;
use crate::panes::{ClipboardOp, SharedPaneState};
use daw_backend::audio::node_graph::{GraphPreset, SerializedConnection, SerializedNode};
use lightningbeam_core::clipboard::ClipboardContent;

/// Nodes that belong to the graph they are in: every voice allocator template has its own input
/// and output, and a group track's inputs are generated.
pub(super) fn is_copyable(node: &SerializedNode) -> bool {
    !matches!(node.node_type.as_str(), "TemplateInput" | "TemplateOutput" | "SubtrackInputs")
}

/// Turn copied nodes into a graph to insert around `center`, or None if none of them can go there.
/// `occupied` holds the positions of existing nodes, which the new ones shouldn't exactly cover.
pub(super) fn prepare_paste(
    mut nodes: Vec<SerializedNode>,
    connections: Vec<SerializedConnection>,
    into_voice_allocator: bool,
    center: egui::Pos2,
    occupied: &[egui::Pos2],
) -> Option<GraphPreset> {
    // Voice allocators can't be nested
    nodes.retain(|n| is_copyable(n) && !(into_voice_allocator && n.node_type == "VoiceAllocator"));
    if nodes.is_empty() {
        return None;
    }

    let mut bounds = egui::Rect::NOTHING;
    for node in &nodes {
        bounds.extend_with(node.position.into());
    }
    let mut offset = center - bounds.center();
    let covers = |offset: egui::Vec2| nodes.iter().any(|n| {
        occupied.iter().any(|&p| p.distance(egui::Pos2::from(n.position) + offset) < 5.0)
    });
    while covers(offset) {
        offset += egui::vec2(30.0, 30.0);
    }
    for node in &mut nodes {
        node.position = (egui::Pos2::from(node.position) + offset).into();
    }

    let ids_of = |kind: &str| nodes.iter().filter(|n| n.node_type == kind).map(|n| n.id).collect::<Vec<_>>();
    let mut preset = GraphPreset::new("Nodes");
    preset.midi_targets = ids_of("MidiInput");
    preset.output_node = ids_of("AudioOutput").first().copied();
    preset.connections = connections;
    preset.nodes = nodes;
    Some(preset)
}

impl NodeGraphPane {
    /// Backend ids of the selected nodes, including everything inside selected groups.
    pub(super) fn selected_backend_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = Vec::new();
        for fid in &self.state.selected_nodes {
            if let Some(backend_id) = self.node_id_map.get(fid) {
                ids.push(backend_id.index());
            } else if let Some(group_id) = self.group_placeholder_map.get(fid) {
                // Members of nested groups are members of the groups around them too
                ids.extend(self.groups.iter().filter(|g| g.id == *group_id).flat_map(|g| &g.member_nodes));
            }
        }
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Run a clipboard operation on the selection. Pastes go to `paste_at`, in graph coordinates.
    pub(super) fn run_clipboard_op(&mut self, op: ClipboardOp, paste_at: egui::Pos2, shared: &mut SharedPaneState) {
        let result = match op {
            ClipboardOp::Copy => self.copy_nodes(shared).map(|_| ()),
            ClipboardOp::Cut => self.copy_nodes(shared).and_then(|ids| self.delete_nodes(ids, "Cut nodes", shared)),
            ClipboardOp::Delete => self.delete_nodes(self.selected_backend_ids(), "Delete nodes", shared),
            ClipboardOp::Paste => self.paste_nodes(paste_at, shared),
        };
        if let Err(e) = result {
            eprintln!("Node graph {op:?} failed: {e}");
        }
    }

    /// Copy the selected nodes, returning the ids of those that could be copied.
    fn copy_nodes(&self, shared: &mut SharedPaneState) -> Result<Vec<u32>, String> {
        let (Some(layer_id), Some(track), Some(controller)) =
            (self.track_id, self.backend_track_id, shared.audio_controller) else { return Ok(Vec::new()) };
        let ids = self.selected_backend_ids();
        if ids.is_empty() {
            return Ok(ids);
        }
        let copied = controller.lock().unwrap().copy_graph_nodes(track, self.va_context(), ids)?;

        let nodes: Vec<_> = copied.nodes.into_iter().filter(is_copyable).collect();
        let ids: Vec<u32> = nodes.iter().map(|n| n.id).collect();
        if !ids.is_empty() {
            let connections = copied.connections.into_iter()
                .filter(|c| ids.contains(&c.from_node) && ids.contains(&c.to_node))
                .collect();
            shared.clipboard_manager.copy(ClipboardContent::AudioNodes { nodes, connections, source_layer_id: layer_id });
        }
        Ok(ids)
    }

    pub(super) fn delete_nodes(&mut self, ids: Vec<u32>, description: &'static str, shared: &mut SharedPaneState) -> Result<(), String> {
        let (Some(layer_id), Some(track), Some(controller)) =
            (self.track_id, self.backend_track_id, shared.audio_controller) else { return Ok(()) };
        if ids.is_empty() {
            return Ok(());
        }
        let va = self.va_context();
        let taken = controller.lock().unwrap().take_graph_nodes(track, va, ids)?;
        let action = actions::NodeSetAction::deleted(layer_id, va, taken, description);
        shared.action_executor.push_applied(Box::new(actions::NodeGraphAction::NodeSet(action)));
        self.graph_changed(shared);
        self.refresh_view();
        Ok(())
    }

    fn paste_nodes(&mut self, center: egui::Pos2, shared: &mut SharedPaneState) -> Result<(), String> {
        let (Some(layer_id), Some(track), Some(controller)) =
            (self.track_id, self.backend_track_id, shared.audio_controller) else { return Ok(()) };
        let Some(ClipboardContent::AudioNodes { nodes, connections, .. }) = shared.clipboard_manager.paste() else {
            return Ok(());
        };
        let occupied: Vec<egui::Pos2> = self.state.node_positions.values().copied().collect();
        let va = self.va_context();
        let Some(preset) = prepare_paste(nodes, connections, va.is_some(), center, &occupied) else {
            return Ok(());
        };

        let groups = self.groups_around();
        let ids = controller.lock().unwrap().insert_graph_nodes(track, va, &preset, groups)?;
        let action = actions::NodeSetAction::pasted(layer_id, va, ids.clone());
        shared.action_executor.push_applied(Box::new(actions::NodeGraphAction::NodeSet(action)));
        self.graph_changed(shared);
        self.refresh_view();
        // Select the new nodes, ready to be dragged into place
        self.state.selected_nodes = self.backend_to_frontend_map.iter()
            .filter(|(id, _)| ids.contains(&id.index()))
            .map(|(_, &fid)| fid)
            .collect();
        Ok(())
    }

    /// The group being shown and those around it, which new nodes join.
    pub(super) fn groups_around(&self) -> Vec<GroupId> {
        let mut groups = Vec::new();
        let mut scope = self.current_group_scope();
        while let Some(id) = scope.filter(|id| !groups.contains(id)) {
            groups.push(id);
            scope = self.groups.iter().find(|g| g.id == id).and_then(|g| g.parent_group_id);
        }
        groups
    }

    /// Tell other panes that this one changed the graph.
    pub(super) fn graph_changed(&mut self, shared: &mut SharedPaneState) {
        let up_to_date = self.last_topology_generation == *shared.graph_topology_generation;
        *shared.graph_topology_generation += 1;
        if up_to_date {
            self.last_topology_generation = *shared.graph_topology_generation;
        }
    }

    /// Reload the graph being shown after it changed in the backend, keeping the view, the
    /// selection, and what only the editor knows about each node.
    pub(super) fn refresh_view(&mut self) {
        let Some(backend) = &self.backend else { return };
        let va = self.va_context();
        let state = match va {
            Some(va) => backend.query_template_state(va),
            None => backend.get_state_json(),
        }.and_then(|json| serde_json::from_str::<GraphPreset>(&json).map_err(|e| e.to_string()));
        let groups = match state {
            Ok(state) => state.groups,
            Err(e) if va.is_some() && !e.contains("timeout") => {
                // The voice allocator being edited is gone
                self.parents_stale = true;
                self.exit_to_level(0);
                return;
            }
            Err(e) => {
                eprintln!("Failed to reload node graph: {e}");
                return;
            }
        };

        // Views further up show the same graph, or contain this one
        self.parents_stale = !self.subgraph_stack.is_empty();

        let selected = self.selected_backend_ids();
        let mut known: HashMap<u32, (NodeData, Option<f32>)> = self.node_id_map.iter()
            .filter_map(|(fid, id)| {
                let node = self.state.graph.nodes.get(*fid)?;
                let time_scale = self.user_state.oscilloscope_time_scale.get(fid).copied();
                Some((id.index(), (node.user_data.clone(), time_scale)))
            })
            .collect();

        self.set_groups(&groups);
        while self.current_group_scope().is_some_and(|id| !self.groups.iter().any(|g| g.id == id)) {
            self.exit_subgraph();
        }
        self.rebuild_view();

        for (fid, id) in &self.node_id_map {
            let Some(node) = self.state.graph.nodes.get_mut(*fid) else { continue };
            if let Some((data, time_scale)) = known.remove(&id.index()).filter(|(d, _)| d.template == node.user_data.template) {
                node.user_data = data;
                if let Some(time_scale) = time_scale {
                    self.user_state.oscilloscope_time_scale.insert(*fid, time_scale);
                }
            }
        }
        self.state.selected_nodes = self.node_id_map.iter()
            .filter(|(_, id)| selected.contains(&id.index()))
            .map(|(&fid, _)| fid)
            .chain(self.group_placeholder_map.iter()
                .filter(|(_, gid)| self.groups.iter().any(|g| {
                    g.id == **gid && !g.member_nodes.is_empty() && g.member_nodes.iter().all(|id| selected.contains(id))
                }))
                .map(|(&fid, _)| fid))
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::pos2;

    fn node(id: u32, kind: &str, position: (f32, f32)) -> SerializedNode {
        let mut node = SerializedNode::new(id, kind);
        node.position = position;
        node
    }

    #[test]
    fn paste_is_centered_and_steps_aside() {
        let nodes = vec![node(3, "Gain", (100.0, 0.0)), node(5, "Filter", (300.0, 40.0))];
        let paste = |occupied: &[egui::Pos2]| {
            let p = prepare_paste(nodes.clone(), vec![], false, pos2(0.0, 0.0), occupied).unwrap();
            p.nodes.iter().map(|n| n.position).collect::<Vec<_>>()
        };
        assert_eq!(paste(&[]), [(-100.0, -20.0), (100.0, 20.0)]);
        assert_eq!(paste(&[pos2(100.0, 20.0)]), [(-70.0, 10.0), (130.0, 50.0)]);
    }

    #[test]
    fn paste_leaves_out_what_the_target_cannot_hold() {
        let nodes = vec![
            node(0, "TemplateInput", (0.0, 0.0)),
            node(1, "VoiceAllocator", (0.0, 0.0)),
            node(2, "MidiInput", (0.0, 0.0)),
        ];
        let kinds = |va| {
            let p = prepare_paste(nodes.clone(), vec![], va, pos2(0.0, 0.0), &[]).unwrap();
            assert_eq!(p.midi_targets, [2]);
            p.nodes.iter().map(|n| n.node_type.clone()).collect::<Vec<_>>()
        };
        assert_eq!(kinds(false), ["VoiceAllocator", "MidiInput"]);
        assert_eq!(kinds(true), ["MidiInput"]);
        assert!(prepare_paste(nodes[..2].to_vec(), vec![], true, pos2(0.0, 0.0), &[]).is_none());
    }

    /// The editor and the engine must agree on port numbers.
    #[test]
    fn arpeggiator_ports_match_the_engine() {
        let engine = daw_backend::audio::node_graph::nodes::create_node("Arpeggiator", 48000, 512).unwrap();
        let mut state: GraphEditorState<NodeData, DataType, ValueType, NodeTemplate, GraphState> = GraphEditorState::new(1.0);
        let mut user = GraphState::default();
        let template = NodeTemplate::Arpeggiator;
        let id = state.graph.add_node("Arp".into(), NodeData::new(template), |graph, id| template.build_node(graph, &mut user, id));
        let shown: Vec<_> = state.graph.nodes[id].outputs.iter().map(|(name, _)| name.as_str()).collect();
        let actual: Vec<_> = engine.outputs().iter().map(|p| p.name.as_str()).collect();
        assert_eq!(shown, actual);
    }

    /// An engine processing audio on its own thread, as it would with a sound card.
    struct RunningEngine {
        controller: std::sync::Arc<std::sync::Mutex<daw_backend::EngineController>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl RunningEngine {
        fn start() -> Self {
            use std::sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex};
            let stop = Arc::new(AtomicBool::new(false));
            let (tx, rx) = std::sync::mpsc::channel();
            let stopped = stop.clone();
            let thread = std::thread::spawn(move || {
                let (command_tx, command_rx) = rtrb::RingBuffer::new(512);
                let (event_tx, _event_rx) = rtrb::RingBuffer::new(256);
                let (query_tx, query_rx) = rtrb::RingBuffer::new(16);
                let (response_tx, response_rx) = rtrb::RingBuffer::new(16);
                let mut engine = daw_backend::Engine::new(48000, 2, command_rx, event_tx, query_rx, response_tx);
                tx.send(engine.get_controller(command_tx, query_tx, response_rx)).unwrap();
                let mut out = vec![0.0; 512];
                while !stopped.load(Ordering::Relaxed) {
                    engine.process(&mut out);
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
            });
            Self { controller: Arc::new(Mutex::new(rx.recv().unwrap())), stop, thread: Some(thread) }
        }
    }

    impl Drop for RunningEngine {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = self.thread.take().unwrap().join();
        }
    }

    /// (node type, backend id) of each node the pane shows, and how many wires
    fn shown(pane: &NodeGraphPane) -> (Vec<(String, u32)>, usize) {
        let mut nodes: Vec<_> = pane.node_id_map.iter()
            .map(|(fid, id)| (pane.state.graph.nodes[*fid].label.clone(), id.index()))
            .collect();
        nodes.sort_by_key(|(_, id)| *id);
        (nodes, pane.state.graph.connections.iter().map(|(_, outputs)| outputs.len()).sum())
    }

    #[test]
    fn cut_from_a_voice_allocator_and_paste_outside_with_undo() {
        use lightningbeam_core::action::{Action, BackendContext};

        let engine = RunningEngine::start();
        let layer = Uuid::new_v4();
        let query = |track: u32, va: Option<u32>| {
            let mut c = engine.controller.lock().unwrap();
            let json = match va { Some(va) => c.query_template_state(track, va), None => c.query_graph_state(track) };
            serde_json::from_str::<GraphPreset>(&json.unwrap()).unwrap()
        };
        let track = engine.controller.lock().unwrap().create_midi_track_sync("T".into(), None).unwrap();
        let id_of = |p: &GraphPreset, kind: &str| p.nodes.iter().find(|n| n.node_type == kind).unwrap().id;

        engine.controller.lock().unwrap().graph_add_node(track, "VoiceAllocator".into(), 0.0, 0.0);
        let va = id_of(&query(track, None), "VoiceAllocator");
        {
            let mut c = engine.controller.lock().unwrap();
            c.graph_add_node_to_template(track, va, "MidiToCV".into(), 0.0, 0.0);
            c.graph_add_node_to_template(track, va, "Oscillator".into(), 100.0, 0.0);
        }
        let template = query(track, Some(va));
        let (input, cv, osc) = (id_of(&template, "TemplateInput"), id_of(&template, "MidiToCV"), id_of(&template, "Oscillator"));
        {
            let mut c = engine.controller.lock().unwrap();
            c.graph_connect_in_template(track, va, input, 0, cv, 0);
            c.graph_connect_in_template(track, va, cv, 0, osc, 0);
        }

        // A pane looking inside the voice allocator
        let mut pane = NodeGraphPane::new();
        pane.track_id = Some(layer);
        pane.backend_track_id = Some(track);
        pane.backend = Some(Box::new(audio_backend::AudioGraphBackend::new(track, engine.controller.clone())));
        pane.load_graph_from_backend().unwrap();
        let track_before = shown(&pane);
        let saved = NodeGraphPane::new();
        pane.subgraph_stack.push(SubgraphFrame {
            context: SubgraphContext::VoiceAllocator { backend_id: BackendNodeId::Audio(va.into()) },
            saved_state: SavedGraphState {
                state: saved.state,
                user_state: saved.user_state,
                node_id_map: HashMap::new(),
                backend_to_frontend_map: HashMap::new(),
                parameter_values: HashMap::new(),
                groups: Some(Vec::new()),
                next_group_id: Some(1),
                group_placeholder_map: HashMap::new(),
            },
        });
        pane.refresh_view();
        let template_before = shown(&pane);
        assert_eq!((template_before.0.len(), template_before.1), (4, 2));
        pane.state.selected_nodes = pane.node_id_map.iter()
            .filter(|(_, id)| [cv, osc].contains(&id.index())).map(|(&fid, _)| fid).collect();

        // Cut
        let taken = engine.controller.lock().unwrap()
            .take_graph_nodes(track, Some(va), pane.selected_backend_ids()).unwrap();
        let mut cut = actions::NodeSetAction::deleted(layer, Some(va), taken.clone(), "Cut nodes");
        pane.refresh_view();
        assert_eq!((shown(&pane).0.len(), shown(&pane).1), (2, 0));

        // Paste at track level
        pane.exit_to_level(0);
        assert_eq!(shown(&pane), track_before, "leaving reloads the track's graph");
        let inner = taken.connections.iter().filter(|c| c.from_node == cv).cloned().collect();
        let preset = prepare_paste(taken.nodes.clone(), inner, false, pos2(0.0, 300.0), &[]).unwrap();
        let ids = engine.controller.lock().unwrap().insert_graph_nodes(track, None, &preset, vec![]).unwrap();
        let mut paste = actions::NodeSetAction::pasted(layer, None, ids);
        pane.refresh_view();
        let pasted = shown(&pane);
        assert_eq!((pasted.0.len(), pasted.1), (track_before.0.len() + 2, track_before.1 + 1));

        // Undo and redo both, twice
        let tracks = HashMap::from([(layer, track)]);
        let run = |action: &mut actions::NodeSetAction, undo: bool| {
            let mut controller = engine.controller.lock().unwrap();
            let mut clips = HashMap::new();
            let mut context = BackendContext {
                audio_controller: Some(&mut controller),
                layer_to_track_map: &tracks,
                clip_instance_to_backend_map: &mut clips,
            };
            let document = lightningbeam_core::document::Document::new("test");
            let mut wrapped = actions::NodeGraphAction::NodeSet(std::mem::replace(
                action, actions::NodeSetAction::pasted(layer, None, vec![])));
            assert!(wrapped.changes_node_graph());
            if undo { wrapped.rollback_backend(&mut context, &document) } else { wrapped.execute_backend(&mut context, &document) }.unwrap();
            let actions::NodeGraphAction::NodeSet(inner) = wrapped else { unreachable!() };
            *action = inner;
        };
        for _ in 0..2 {
            run(&mut paste, true);
            pane.refresh_view();
            assert_eq!(shown(&pane), track_before);
            run(&mut cut, true);
            let mut restored = query(track, Some(va));
            restored.connections.sort_by_key(|c| c.from_node);
            let wires: Vec<_> = restored.connections.iter().map(|c| (c.from_node, c.to_node)).collect();
            assert_eq!(wires, [(input, cv), (cv, osc)], "including the wire to the node that stayed");
            run(&mut cut, false);
            run(&mut paste, false);
            pane.refresh_view();
            assert_eq!(shown(&pane), pasted);
        }
    }

    /// As dropping an amp onto a cable does on phones, both at track level and in a voice
    #[test]
    fn a_node_put_into_a_cable_can_be_undone_and_redone() {
        use super::wiring::{self, Ports, Wire};
        use lightningbeam_core::action::{Action, BackendContext};

        let engine = RunningEngine::start();
        let layer = Uuid::new_v4();
        let track = engine.controller.lock().unwrap().create_midi_track_sync("T".into(), None).unwrap();
        let query = |va: Option<u32>| {
            let mut c = engine.controller.lock().unwrap();
            let json = match va { Some(va) => c.query_template_state(track, va), None => c.query_graph_state(track) };
            serde_json::from_str::<GraphPreset>(&json.unwrap()).unwrap()
        };
        let wires = |va| {
            let mut wires: Vec<Wire> = query(va).connections.iter()
                .map(|c| Wire { from: c.from_node, from_port: c.from_port, to: c.to_node, to_port: c.to_port })
                .collect();
            wires.sort_by_key(|w| (w.from, w.from_port, w.to, w.to_port));
            wires
        };
        let insert = |va, kind: &str, model: Option<&str>| {
            let mut new = node(0, kind, (0.0, 0.0));
            new.nam_model_path = model.map(str::to_string);
            let preset = prepare_paste(vec![new], vec![], va != None, pos2(0.0, 0.0), &[]).unwrap();
            engine.controller.lock().unwrap().insert_graph_nodes(track, va, &preset, vec![]).unwrap()
        };
        let voices = insert(None, "VoiceAllocator", None)[0];

        for va in [None, Some(voices)] {
            // Two cables between the same two nodes, and the amp goes into the second
            let (a, b) = (insert(va, "Splitter", None)[0], insert(va, "Mixer", None)[0]);
            let first = Wire { from: a, from_port: 0, to: b, to_port: 0 };
            let second = Wire { from: a, from_port: 1, to: b, to_port: 1 };
            actions::RewireAction::swap_wires(&mut engine.controller.lock().unwrap(), track, va, &[], &[first, second]);
            let before = wires(va);
            assert!(before.contains(&first) && before.contains(&second));

            let model = daw_backend::audio::node_graph::nodes::bundled_models::bundled_model_names()[0];
            let amp = insert(va, "AmpSim", Some(&format!("bundled:{model}")));
            let ports = Ports { inputs: vec![Some(DataType::Audio)], outputs: vec![DataType::Audio] };
            let after = wiring::splice(&before, amp[0], &ports, second, DataType::Audio).unwrap();
            let (cut, join) = wiring::difference(&before, &after);
            actions::RewireAction::swap_wires(&mut engine.controller.lock().unwrap(), track, va, &cut, &join);
            let nodes = actions::NodeSetAction::pasted(layer, va, amp.clone());
            let mut action = actions::NodeGraphAction::Rewire(
                actions::RewireAction::new(layer, va, "Add node", Some(nodes), cut, join));

            let sorted = |mut w: Vec<Wire>| { w.sort_by_key(|w| (w.from, w.from_port, w.to, w.to_port)); w };
            let after = sorted(after);
            let tracks = HashMap::from([(layer, track)]);
            let document = lightningbeam_core::document::Document::new("test");
            for _ in 0..2 {
                assert_eq!(wires(va), after);
                let state = query(va);
                let path = state.nodes.iter().find(|n| n.id == amp[0]).unwrap().nam_model_path.clone();
                assert_eq!(path, Some(format!("bundled:{model}")));
                for undo in [true, false] {
                    let mut controller = engine.controller.lock().unwrap();
                    let mut clips = HashMap::new();
                    let mut context = BackendContext {
                        audio_controller: Some(&mut controller),
                        layer_to_track_map: &tracks,
                        clip_instance_to_backend_map: &mut clips,
                    };
                    if undo { action.rollback_backend(&mut context, &document) } else { action.execute_backend(&mut context, &document) }.unwrap();
                    drop(controller);
                    if undo {
                        assert_eq!(wires(va), before);
                        assert!(!query(va).nodes.iter().any(|n| n.id == amp[0]));
                    }
                }
            }

            // Choosing another model keeps the amp where it is
            let other = format!("bundled:{}", daw_backend::audio::node_graph::nodes::bundled_models::bundled_model_names()[1]);
            set_amp_model(&mut engine.controller.lock().unwrap(), track, va, amp[0], other.clone());
            assert_eq!(wires(va), after);
            assert_eq!(query(va).nodes.iter().find(|n| n.id == amp[0]).unwrap().nam_model_path, Some(other));
        }
        assert_eq!(query(Some(voices)).nodes.iter().filter(|n| n.node_type.starts_with("Template")).count(), 2,
            "a new voice allocator comes with its input and output");
    }
}
