//! The node editor on phones: the graph as tiles in signal order (see `chain_layout`), instead of the
//! desktop's canvas.
//!
//! Tiles that are connected touch, with a dot for the cable where they meet. Tapping a tile opens its
//! controls and shows all its ports. New nodes come from the omnibutton's picker and are dragged onto a
//! dot to go into that cable, or onto a tile to connect to it; nodes already there are moved the same way
//! by their grip. Tapping a port or a dot starts or changes a connection.

use super::chain_layout::{self, Layout, Line, Link};
use super::clipboard::{is_copyable, prepare_paste};
use super::graph_data::{DataType, NodeTemplate, ValueType};
use super::wiring::{self, Ports, Wire};
use super::{actions, NodeGraphPane, SubgraphContext};
use crate::mobile::Palette;
use crate::panes::{MobileAdd, SharedPaneState};
use daw_backend::audio::node_graph::SerializedNode;
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, StrokeKind};
use egui_node_graph2::{Graph, InputParamKind, NodeDataTrait, NodeId, NodeTemplateTrait};
use std::collections::{HashMap, HashSet};

/// Height of a closed tile, and of an open one's title
const TITLE_H: f32 = 44.0;
/// Room for the names of connected ports along an open tile's edge
const PORT_NAMES_H: f32 = 13.0;
const MARGIN: f32 = 10.0;
/// Tiles narrower than this are drawn more compactly
const NARROW: f32 = 180.0;
const NARROW_TEXT: f32 = 13.5;
/// Width of the slimmest tiles
const STRIP: f32 = 40.0;
/// Room below the last tile, so that the omnibutton doesn't cover it for good
const END_ROOM: f32 = 90.0;
const BAR_H: f32 = 52.0;
/// How near a dot a node must be dropped
const DROP_REACH: f32 = 44.0;

/// Stands for a node that is about to be added
const NEW: u32 = u32::MAX;
/// Ids from here to `NEW` are for tiles that aren't nodes in the engine, such as groups. Their cables
/// can't be changed from outside.
const NOT_A_NODE: u32 = u32::MAX - 0x1_0000;

/// Identifies a tile. Unlike `NodeId`, it survives reloading the graph.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Key {
    /// In this voice allocator's template, if any
    Node(Option<u32>, u32),
    Group(u32),
    /// Where signals enter (true) or leave a group being shown
    GroupEdge(bool),
}

#[derive(Clone, Debug)]
struct Port {
    name: String,
    typ: DataType,
    /// Whether it takes a cable; some inputs are only settings
    connects: bool,
}

/// What the user is placing
struct Held {
    what: What,
    name: String,
    inputs: Vec<Port>,
    outputs: Vec<Port>,
    /// Where the finger is, or None while a new node waits to be picked up
    at: Option<Pos2>,
}

#[derive(Clone, Copy, PartialEq)]
enum What {
    New(NodeTemplate),
    Tile(Key),
}

#[derive(Clone, Copy, PartialEq)]
enum Picked {
    Cable(Wire),
    Port { tile: Key, port: usize, is_output: bool },
}

#[derive(Default)]
pub struct MobileNodeState {
    open: HashSet<Key>,
    /// Heights of open tiles, as measured when last drawn
    heights: HashMap<Key, f32>,
    /// Whether the list of nodes to add is showing
    adding: bool,
    search: String,
    held: Option<Held>,
    picked: Option<Picked>,
    /// Ways to make a connection, when there's more than one
    choices: Option<(String, Vec<(String, Edit)>)>,
    /// The node that was just placed
    recent: Option<Key>,
}

/// A change to the graph
#[derive(Clone)]
struct Edit {
    description: &'static str,
    /// A node to add, known as `NEW` in `wires`, and where it goes on the desktop's canvas
    add: Option<(NodeTemplate, Pos2)>,
    delete: Option<u32>,
    /// All the cables there should be
    wires: Vec<Wire>,
}

struct Tile {
    node: NodeId,
    key: Key,
    id: u32,
    name: String,
    /// What's loaded in it
    note: String,
    template: NodeTemplate,
    inputs: Vec<Port>,
    outputs: Vec<Port>,
    /// The graph inside it
    inside: Option<SubgraphContext>,
    open: bool,
}

/// The graph as shown in one frame
struct Shown {
    tiles: Vec<Tile>,
    links: Vec<Link>,
    /// The same cables, by node id
    wires: Vec<Wire>,
}

enum Do {
    Toggle(Key),
    Enter(SubgraphContext),
    Ungroup(u32),
    EditScript(uuid::Uuid),
    Grab(usize),
    Pick(Picked),
    Choose(String, Vec<(String, Edit)>),
    Edit(Edit),
}

/// One end of the cables being offered: a node or just one of its ports
struct Source<'a> {
    id: u32,
    outputs: Vec<(usize, &'a Port)>,
    inputs: Vec<(usize, &'a Port)>,
}

fn port_types(inputs: &[Port], outputs: &[Port]) -> Ports {
    Ports {
        inputs: inputs.iter().map(|p| p.connects.then_some(p.typ)).collect(),
        outputs: outputs.iter().map(|p| p.typ).collect(),
    }
}

impl Shown {
    fn tile(&self, key: Key) -> Option<&Tile> {
        self.tiles.iter().find(|t| t.key == key)
    }

    fn typ(&self, link: usize) -> DataType {
        let l = self.links[link];
        self.tiles[l.from].outputs[l.from_port].typ
    }

    /// Whether changing to these cables only touches ones that can be changed
    fn allowed(&self, wires: &[Wire]) -> bool {
        let (cut, join) = wiring::difference(&self.wires, wires);
        !cut.iter().chain(&join).any(|w| [w.from, w.to].iter().any(|id| (NOT_A_NODE..NEW).contains(id)))
    }

    fn held_id(&self, held: &Held) -> Option<u32> {
        match held.what {
            What::New(_) => Some(NEW),
            What::Tile(key) => self.tile(key).map(|t| t.id),
        }
    }

    /// The cables after putting a node into one of them, if it can go there
    fn put_into(&self, held: &Held, link: usize) -> Option<Vec<Wire>> {
        let id = self.held_id(held)?;
        let ports = port_types(&held.inputs, &held.outputs);
        let wires = wiring::bridge(&self.wires, id, &ports);
        let wires = wiring::splice(&wires, id, &ports, self.wires[link], self.typ(link))?;
        self.allowed(&wires).then_some(wires)
    }

    /// The ways to connect something to a tile
    fn ways_to_connect(&self, source: &Source, tile: usize) -> Vec<(String, Vec<Wire>)> {
        let to = &self.tiles[tile];
        if to.id == source.id {
            return Vec::new();
        }
        let mut ways = Vec::new();
        let mut offer = |name: String, wire: Wire| {
            if self.wires.contains(&wire) {
                return;
            }
            if let Some(wires) = wiring::connect(&self.wires, wire).filter(|w| self.allowed(w)) {
                let replaced = self.wires.iter().find(|w| (w.to, w.to_port) == (wire.to, wire.to_port))
                    .and_then(|w| self.tiles.iter().find(|t| t.id == w.from));
                ways.push((match replaced {
                    Some(tile) => format!("{name}, replacing {}", tile.name),
                    None => name,
                }, wires));
            }
        };
        for &(from_port, port) in &source.outputs {
            for (to_port, input) in to.inputs.iter().enumerate().filter(|(_, i)| i.connects && i.typ == port.typ) {
                offer(format!("{} to {}", port.name, input.name), Wire { from: source.id, from_port, to: to.id, to_port });
            }
        }
        for &(to_port, port) in source.inputs.iter().filter(|(_, p)| p.connects) {
            for (from_port, output) in to.outputs.iter().enumerate().filter(|(_, o)| o.typ == port.typ) {
                offer(format!("{} to {}", output.name, port.name), Wire { from: to.id, from_port, to: source.id, to_port });
            }
        }
        ways
    }
}

impl NodeGraphPane {
    pub(super) fn render_mobile(&mut self, ui: &mut egui::Ui, rect: Rect, shared: &mut SharedPaneState) {
        let pal = Palette::from_theme(shared.theme, ui.ctx());
        // On a wallpaper (Sailfish's ambience) the graph sits on it
        if !crate::mobile::has_wallpaper(ui.ctx()) {
            let bg = shared.theme.bg_color(&["#node-editor", ".pane-content"], ui.ctx(), Color32::from_gray(28));
            ui.painter().rect_filled(rect, 0.0, bg);
        }

        self.user_state.touch = true;
        self.poll_oscilloscopes(ui.ctx(), shared);
        self.update_node_choices(shared);

        let mut body = rect;
        if self.in_subgraph() {
            body.min.y += TITLE_H;
            let bar = Rect::from_min_max(rect.min, pos2(rect.right(), body.top()));
            if let Some(level) = self.mobile_breadcrumbs(ui, bar, &pal) {
                self.exit_to_level(level);
                self.let_go();
                // Its lists were set aside while the inner graph was showing
                self.update_node_choices(shared);
            }
        }

        if matches!(shared.mobile_add, Some(MobileAdd::Node)) {
            *shared.mobile_add = None;
            self.let_go();
            self.mobile.adding = true;
        }

        let shown = self.shown();
        let mut todo = Vec::new();
        self.mobile_chain(ui, body, &shown, &pal, &mut todo);
        self.mobile_bar(ui, body, &shown, &pal, &mut todo);
        self.mobile_choices(ui, &mut todo);
        self.mobile_picker(ui, shared, &pal);
        self.mobile_sequencer(ui, &pal);

        // Before anything reloads the graph
        self.check_parameter_changes(shared);
        self.execute_pending_action(shared);
        self.run_node_requests(ui.ctx(), shared);

        for what in todo {
            match what {
                Do::Toggle(key) => {
                    self.mobile.recent = None;
                    if !self.mobile.open.remove(&key) {
                        self.mobile.open.insert(key);
                    }
                }
                Do::Enter(context) => {
                    self.let_go();
                    self.enter_subgraph(context, shared);
                }
                Do::Ungroup(id) => self.ungroup(id, shared),
                Do::EditScript(id) => *shared.script_to_edit = Some(id),
                Do::Grab(tile) => {
                    crate::system::haptic(crate::system::Haptic::PickUp);
                    let tile = &shown.tiles[tile];
                    self.let_go();
                    self.mobile.held = Some(Held {
                        what: What::Tile(tile.key),
                        name: tile.name.clone(),
                        inputs: tile.inputs.clone(),
                        outputs: tile.outputs.clone(),
                        at: ui.input(|i| i.pointer.interact_pos()),
                    });
                }
                Do::Pick(picked) => {
                    let again = self.mobile.picked == Some(picked);
                    self.let_go();
                    self.mobile.picked = (!again).then_some(picked);
                }
                Do::Choose(title, ways) => self.mobile.choices = Some((title, ways)),
                Do::Edit(edit) => {
                    self.let_go();
                    match self.apply_edit(edit, &shown.wires, shared) {
                        Ok(added) => self.mobile.recent = added.map(|id| Key::Node(self.va_context(), id)),
                        Err(e) => eprintln!("Failed to change the node graph: {e}"),
                    }
                    // The graph was reloaded
                    break;
                }
            }
            ui.ctx().request_repaint();
        }
    }

    /// Stop whatever was being placed or connected
    fn let_go(&mut self) {
        self.mobile.held = None;
        self.mobile.picked = None;
        self.mobile.choices = None;
    }

    fn shown(&self) -> Shown {
        let graph = &self.state.graph;
        let va = self.va_context();
        let mut tiles: Vec<Tile> = Vec::new();
        for node_id in graph.iter_nodes() {
            let node = &graph[node_id];
            let backend = self.node_id_map.get(&node_id).map(|id| id.index());
            let group = self.group_placeholder_map.get(&node_id).copied();
            let key = match (backend, group) {
                (Some(id), _) => Key::Node(va, id),
                (None, Some(id)) => Key::Group(id),
                (None, None) => Key::GroupEdge(node.inputs.is_empty()),
            };
            let template = node.user_data.template;
            let name = match template {
                NodeTemplate::Group => node.label.clone(),
                NodeTemplate::AutomationInput => self.user_state.automation_name_edits.get(&node_id)
                    .filter(|name| !name.is_empty())
                    .cloned()
                    .unwrap_or_else(|| template.display_label().to_string()),
                NodeTemplate::TemplateInput => "Voice Input".to_string(),
                NodeTemplate::TemplateOutput => "Voice Output".to_string(),
                _ => template.display_label().to_string(),
            };
            let data = &node.user_data;
            let script = data.script_id.and_then(|id| self.user_state.available_scripts.iter().find(|(i, _)| *i == id));
            let inside = match (template, self.node_id_map.get(&node_id), group) {
                (NodeTemplate::VoiceAllocator, Some(&backend_id), _) if !self.in_subgraph() => {
                    Some(SubgraphContext::VoiceAllocator { backend_id })
                }
                (_, _, Some(group_id)) => Some(SubgraphContext::Group { group_id, name: node.label.clone() }),
                _ => None,
            };
            tiles.push(Tile {
                node: node_id,
                key,
                id: backend.unwrap_or(NOT_A_NODE + tiles.len() as u32),
                name,
                note: data.nam_model_name.clone()
                    .or_else(|| data.sample_display_name.clone())
                    .or_else(|| script.map(|(_, name)| name.clone()))
                    .unwrap_or_default(),
                template,
                inputs: node.inputs.iter()
                    .map(|(name, id)| {
                        let param = graph.get_input(*id);
                        let connects = !matches!(param.kind, InputParamKind::ConstantOnly);
                        Port { name: name.clone(), typ: param.typ, connects }
                    })
                    .collect(),
                outputs: node.outputs.iter()
                    .map(|(name, id)| Port { name: name.clone(), typ: graph.get_output(*id).typ, connects: true })
                    .collect(),
                inside,
                open: self.mobile.open.contains(&key),
            });
        }

        let mut links: Vec<Link> = graph.iter_connections()
            .filter_map(|(input, output)| {
                let (from, to) = (graph.try_get_output(output)?.node, graph.try_get_input(input)?.node);
                Some(Link {
                    from: tiles.iter().position(|t| t.node == from)?,
                    from_port: graph[from].outputs.iter().position(|(_, id)| *id == output)?,
                    to: tiles.iter().position(|t| t.node == to)?,
                    to_port: graph[to].inputs.iter().position(|(_, id)| *id == input)?,
                })
            })
            .collect();
        links.sort_by_key(|l| (l.from, l.from_port, l.to, l.to_port));
        let wires = links.iter()
            .map(|l| Wire { from: tiles[l.from].id, from_port: l.from_port, to: tiles[l.to].id, to_port: l.to_port })
            .collect();
        Shown { tiles, links, wires }
    }

    /// The way back out of a voice or group. Returns the level that was tapped.
    fn mobile_breadcrumbs(&self, ui: &mut egui::Ui, bar: Rect, pal: &Palette) -> Option<usize> {
        ui.painter().rect_filled(bar, 0.0, pal.header);
        let mut names = self.breadcrumb_segments();
        names[0] = "Track".to_string();
        let last = names.len() - 1;
        let mut tapped = None;
        let mut x = bar.left() + 14.0;
        for (level, name) in names.into_iter().enumerate() {
            let here = level == last;
            let color = if here { pal.text } else { pal.accent };
            let text = ui.painter().layout_no_wrap(name, FontId::proportional(15.0), color);
            let area = Rect::from_min_size(pos2(x - 8.0, bar.top()), vec2(text.size().x + 16.0, bar.height()));
            if !here && ui.interact(area, ui.id().with(("chain_level", level)), Sense::click()).clicked() {
                tapped = Some(level);
            }
            x += text.size().x;
            ui.painter().galley(pos2(area.left() + 8.0, bar.center().y - text.size().y / 2.0), text, color);
            if !here {
                chevron(ui.painter(), pos2(x + 14.0, bar.center().y), pal.text_dim);
                x += 28.0;
            }
        }
        tapped
    }

    fn mobile_chain(&mut self, ui: &mut egui::Ui, body: Rect, shown: &Shown, pal: &Palette, todo: &mut Vec<Do>) {
        if shown.tiles.is_empty() {
            let text = "Tap + to add a node";
            ui.painter().text(body.center(), Align2::CENTER_CENTER, text, FontId::proportional(15.0), pal.text_dim);
            return;
        }
        // Wide enough for the longest word of its name, which can take two lines
        let name_width = |t: &Tile| t.name.split_whitespace()
            .map(|word| ui.painter().layout_no_wrap(word.to_string(), FontId::proportional(NARROW_TEXT), pal.text).size().x)
            .fold(0.0, f32::max) + 56.0 + if t.inside.is_some() { 26.0 } else { 0.0 };
        let mut sizes: Vec<chain_layout::Tile> = shown.tiles.iter()
            .map(|t| chain_layout::Tile {
                min_width: if t.open { 250.0 } else { name_width(t).clamp(72.0, 170.0) },
                height: if t.open { self.mobile.heights.get(&t.key).copied().unwrap_or(160.0) } else { TITLE_H },
                stretches: !t.open,
                is_output: t.outputs.is_empty() && t.name.ends_with("Output"),
            })
            .collect();
        let width = body.width() - 2.0 * MARGIN;
        let mut layout = chain_layout::layout(&sizes, &shown.links, width);
        if layout.size.x > width + 1.0 && shown.tiles.iter().any(|t| t.open) {
            // Beside an open tile, others can be slim strips with their names sideways
            for (size, _) in sizes.iter_mut().zip(&shown.tiles).filter(|(_, t)| !t.open) {
                size.min_width = STRIP;
            }
            layout = chain_layout::layout(&sizes, &shown.links, width);
        }

        let id = ui.id().with(("chain", self.track_id, self.va_context(), self.current_group_scope()));
        ui.scope_builder(egui::UiBuilder::new().max_rect(body).id_salt(id), |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(body));
            egui::ScrollArea::both()
                .id_salt(id)
                .auto_shrink(false)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    let size = layout.size + vec2(2.0 * MARGIN, 2.0 * MARGIN + END_ROOM);
                    let (area, _) = ui.allocate_exact_size(size, Sense::hover());
                    self.scroll_while_holding(ui, body);
                    self.draw_chain(ui, area.min + vec2(MARGIN, MARGIN), &layout, shown, pal, todo);
                });
        });
    }

    /// Holding a node near the top or bottom scrolls that way
    fn scroll_while_holding(&self, ui: &mut egui::Ui, body: Rect) {
        let Some(at) = self.mobile.held.as_ref().and_then(|h| h.at) else { return };
        let past = (body.top() + 44.0 - at.y).max(0.0) - (at.y - body.bottom() + BAR_H + 44.0).max(0.0);
        if past != 0.0 {
            let speed = past.clamp(-44.0, 44.0) * 8.0 * ui.input(|i| i.stable_dt).min(0.05);
            ui.scroll_with_delta_animation(vec2(0.0, speed), egui::style::ScrollAnimation::none());
            ui.ctx().request_repaint();
        }
    }

    fn draw_chain(&mut self, ui: &mut egui::Ui, origin: Pos2, layout: &Layout, shown: &Shown, pal: &Palette, todo: &mut Vec<Do>) {
        let to_screen = origin.to_vec2();
        let edit = |description, add, wires| Edit { description, add, delete: None, wires };

        // Where what's being held or connected can go
        let held = self.mobile.held.take();
        let new_node = |near: Pos2| match held.as_ref().map(|h| h.what) {
            Some(What::New(template)) => Some((template, near)),
            _ => None,
        };
        let into_link: Vec<Option<Vec<Wire>>> = (0..shown.links.len())
            .map(|i| held.as_ref().and_then(|h| shown.put_into(h, i)))
            .collect();
        let source = match (&held, self.mobile.picked) {
            (Some(h), _) => shown.held_id(h).map(|id| Source {
                id,
                outputs: h.outputs.iter().enumerate().collect(),
                inputs: h.inputs.iter().enumerate().collect(),
            }),
            (None, Some(Picked::Port { tile, port, is_output })) => shown.tile(tile).map(|t| {
                let one = |ports: &'_ [Port], wanted: bool| if wanted { ports.get(port).map(|_| port) } else { None };
                Source {
                    id: t.id,
                    outputs: one(&t.outputs, is_output).map(|i| (i, &t.outputs[i])).into_iter().collect(),
                    inputs: one(&t.inputs, !is_output).map(|i| (i, &t.inputs[i])).into_iter().collect(),
                }
            }),
            _ => None,
        };
        let onto_tile: Vec<Vec<(String, Vec<Wire>)>> = (0..shown.tiles.len())
            .map(|i| source.as_ref().map(|s| shown.ways_to_connect(s, i)).unwrap_or_default())
            .collect();
        let placing = source.is_some();

        // What it's over
        let at = held.as_ref().and_then(|h| h.at);
        let over_link = at.and_then(|at| {
            let beside = layout.lines.iter().filter(|l| !l.over_tiles)
                .map(|l| (l.link, distance_to_line(at - to_screen, l)));
            layout.dots.iter().map(|d| (d.link, d.pos.distance(at - to_screen)))
                .chain(beside)
                .filter(|&(link, d)| d < DROP_REACH && into_link[link].is_some())
                .min_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(link, _)| link)
        });
        let over_tile = at.filter(|_| over_link.is_none()).and_then(|at| {
            (0..shown.tiles.len()).find(|&i| layout.tiles[i].translate(to_screen).contains(at) && !onto_tile[i].is_empty())
        });
        // Where to put a new node on the desktop's canvas
        let positions: Vec<Pos2> = shown.tiles.iter()
            .map(|t| self.state.node_positions.get(t.node).copied().unwrap_or_default())
            .collect();
        let canvas = |tile: usize| positions[tile];
        let between = |link: usize| {
            let l = shown.links[link];
            canvas(l.from) + (canvas(l.to) - canvas(l.from)) / 2.0
        };
        let describe = |new: bool| if new { "Add node" } else { "Connect nodes" };
        let is_new = matches!(held.as_ref().map(|h| h.what), Some(What::New(_)));
        let connect = |tile: usize| {
            let ways: Vec<(String, Edit)> = onto_tile[tile].iter()
                .map(|(name, wires)| {
                    let near = canvas(tile) + vec2(0.0, 160.0);
                    (name.clone(), edit(describe(is_new), new_node(near), wires.clone()))
                })
                .collect();
            match ways.as_slice() {
                [(_, only)] => Do::Edit(only.clone()),
                _ => Do::Choose(format!("Connect to {}", shown.tiles[tile].name), ways),
            }
        };
        let put = |link: usize| into_link[link].clone().map(|wires| {
            Do::Edit(edit(if is_new { "Add node" } else { "Move node" }, new_node(between(link)), wires))
        });

        if at.is_some() && !ui.input(|i| i.pointer.any_down()) {
            // Dropped. A new node that missed goes back to waiting
            if let Some(link) = over_link {
                todo.extend(put(link));
            } else if let Some(tile) = over_tile {
                todo.push(connect(tile));
            }
        }

        if let Some(top) = layout.loose_heading {
            let pos = origin + vec2(4.0, top + chain_layout::LOOSE_HEADING / 2.0 + 2.0);
            ui.painter().text(pos, Align2::LEFT_CENTER, "Not connected to the output", FontId::proportional(12.0), pal.text_dim);
        }
        let held_key = match held.as_ref().map(|h| h.what) {
            Some(What::Tile(key)) => Some(key),
            _ => None,
        };
        let cable = |ui: &egui::Ui, line: &Line| {
            let color = type_color(shown.typ(line.link));
            let color = if line.over_tiles { color.gamma_multiply(0.6) } else { color };
            let (from, to) = (line.from + to_screen, line.to + to_screen);
            let lean = vec2(0.0, ((to.y - from.y) / 2.0).max(16.0));
            ui.painter().add(egui::epaint::CubicBezierShape::from_points_stroke(
                [from, from + lean, to - lean, to], false, Color32::TRANSPARENT, Stroke::new(2.5, color),
            ));
        };
        for line in layout.lines.iter().filter(|l| !l.over_tiles) {
            cable(ui, line);
        }

        let dots_take = into_link.iter().any(|w| w.is_some());
        let taps_connect = placing && at.is_none();
        for (i, tile) in shown.tiles.iter().enumerate() {
            let rect = layout.tiles[i].translate(to_screen);
            let can_take = !onto_tile[i].is_empty();
            let border = if over_tile == Some(i) {
                Stroke::new(3.0, pal.accent)
            } else if (placing && can_take && !dots_take) || self.mobile.recent == Some(tile.key) {
                Stroke::new(1.5, pal.accent)
            } else {
                Stroke::new(1.0, pal.line)
            };
            ui.painter().rect(rect, 8.0, pal.surface, border, StrokeKind::Inside);
            let was = todo.len();
            self.draw_tile(ui, rect, i, layout, to_screen, shown, pal, todo);
            if taps_connect {
                // Cover it, so that taps connect rather than use its controls
                let resp = ui.interact(rect, ui.id().with(("chain_take", tile.key)), Sense::click());
                todo.truncate(was);
                if can_take && resp.clicked() {
                    todo.push(connect(i));
                }
            }
            if held_key == Some(tile.key) || (placing && !can_take && self.mobile.picked.is_some()) {
                ui.painter().rect_filled(rect, 8.0, pal.surface.gamma_multiply(0.6));
            }
        }
        for line in layout.lines.iter().filter(|l| l.over_tiles) {
            cable(ui, line);
        }

        for (i, dot) in layout.dots.iter().enumerate() {
            let pos = dot.pos + to_screen;
            let color = type_color(shown.typ(dot.link));
            let takes = into_link[dot.link].is_some();
            let picked = self.mobile.picked == Some(Picked::Cable(shown.wires[dot.link]));
            let radius = if over_link == Some(dot.link) { 13.0 } else if takes || picked { 9.0 } else { 6.5 };
            ui.painter().circle(pos, radius, color, Stroke::new(1.5, pal.bg));
            if takes || picked {
                ui.painter().circle_stroke(pos, radius + 3.0, Stroke::new(2.0, pal.accent));
            }
            let resp = ui.interact(
                Rect::from_center_size(pos, vec2(36.0, 30.0)),
                ui.id().with(("chain_dot", i)),
                Sense::click(),
            );
            if resp.clicked() {
                if takes {
                    todo.extend(put(dot.link));
                } else if held.is_none() {
                    todo.push(Do::Pick(Picked::Cable(shown.wires[dot.link])));
                }
            }
        }
        self.mobile.held = held;
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_tile(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        index: usize,
        layout: &Layout,
        to_screen: egui::Vec2,
        shown: &Shown,
        pal: &Palette,
        todo: &mut Vec<Do>,
    ) {
        let tile = &shown.tiles[index];
        let id = ui.id().with(("chain_tile", tile.key));
        let is_node = tile.id < NOT_A_NODE;

        // Names of the connected ports, by their dots
        let mut names_h = [0.0, 0.0];
        if tile.open {
            for dot in &layout.dots {
                let link = shown.links[dot.link];
                let (side, port, y, align) = if dot.enters == Some(index) {
                    (0, &tile.inputs[link.to_port], rect.top() + 6.0, Align2::CENTER_TOP)
                } else if dot.leaves == Some(index) {
                    (1, &tile.outputs[link.from_port], rect.bottom() - 6.0, Align2::CENTER_BOTTOM)
                } else {
                    continue;
                };
                names_h[side] = PORT_NAMES_H;
                let pos = pos2(dot.pos.x + to_screen.x, y);
                ui.painter().text(pos, align, &port.name, FontId::proportional(10.5), pal.text_dim);
            }
        }

        let title = Rect::from_min_size(rect.min + vec2(0.0, names_h[0]), vec2(rect.width(), TITLE_H));
        let tap = if tile.open { title } else { rect };
        if ui.interact(tap, id, Sense::click()).clicked() {
            todo.push(Do::Toggle(tile.key));
        }
        if !tile.open && rect.width() < 68.0 {
            self.draw_strip(ui, rect, index, tile, pal, todo);
            return;
        }
        let narrow = rect.width() < NARROW;
        let y = title.center().y;
        let mut right = title.right() - 6.0;
        if is_node {
            let grip = Rect::from_min_max(pos2(right - if narrow { 24.0 } else { 34.0 }, title.top()), pos2(title.right(), title.bottom()));
            for (col, row) in (0..2).flat_map(|c| (0..4).map(move |r| (c, r))) {
                let pos = pos2(right - 12.0 + col as f32 * 5.0, y - 7.5 + row as f32 * 5.0);
                ui.painter().circle_filled(pos, 1.4, pal.text_dim);
            }
            if ui.interact(grip, id.with("grip"), Sense::drag()).drag_started() {
                todo.push(Do::Grab(index));
            }
            right = grip.left();
        }
        if let Some(context) = &tile.inside {
            let enter = Rect::from_min_max(pos2(right - if narrow { 26.0 } else { 36.0 }, title.top()), pos2(right, title.bottom()));
            chevron(ui.painter(), enter.center(), pal.accent);
            if ui.interact(enter, id.with("enter"), Sense::click()).clicked() {
                todo.push(Do::Enter(context.clone()));
            }
            right = enter.left();
        }
        let left = title.left() + if narrow { 9.0 } else { 12.0 };
        let c = pos2(left + 4.0, y);
        let triangle = if tile.open {
            vec![c + vec2(-5.0, -3.0), c + vec2(5.0, -3.0), c + vec2(0.0, 5.0)]
        } else {
            vec![c + vec2(-3.0, -5.0), c + vec2(5.0, 0.0), c + vec2(-3.0, 5.0)]
        };
        ui.painter().add(egui::Shape::convex_polygon(triangle, pal.text_dim, Stroke::NONE));
        let mut x = left + if narrow { 13.0 } else { 18.0 };
        let name = (&tile.name, if narrow { NARROW_TEXT } else { 15.0 }, pal.text, if narrow { 2 } else { 1 });
        for (text, size, color, max_rows) in [name, (&tile.note, 12.5, pal.text_dim, 1)] {
            if text.is_empty() || right - x < if max_rows == 1 && !tile.open { 60.0 } else { 24.0 } {
                continue;
            }
            let mut job = egui::text::LayoutJob::simple_singleline(text.clone(), FontId::proportional(size), color);
            job.wrap = egui::text::TextWrapping { max_width: right - x, max_rows, break_anywhere: max_rows == 1, ..Default::default() };
            let text = ui.painter().layout_job(job);
            let width = text.size().x;
            ui.painter().galley(pos2(x, y - text.size().y / 2.0), text, color);
            x += width + 10.0;
        }

        if !tile.open {
            return;
        }
        let top = title.bottom();
        let inner = Rect::from_min_max(pos2(rect.left() + 12.0, top), pos2(rect.right() - 12.0, top + 4000.0));
        let used = ui.scope_builder(
            egui::UiBuilder::new().max_rect(inner).id_salt(id).layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(rect.shrink(1.0)));
                self.tile_details(ui, tile, shown, todo);
            },
        ).response.rect;
        let height = used.bottom() - rect.top() + names_h[1] + 10.0;
        if (self.mobile.heights.insert(tile.key, height).unwrap_or(0.0) - height).abs() > 0.5 {
            ui.ctx().request_repaint();
        }
    }

    /// A tile that's too slim for a title: its name runs down it, if there's room, above the grip
    fn draw_strip(&self, ui: &mut egui::Ui, rect: Rect, index: usize, tile: &Tile, pal: &Palette, todo: &mut Vec<Do>) {
        let has_grip = tile.id < NOT_A_NODE;
        let mut bottom = rect.bottom() - 8.0;
        if has_grip {
            let grip = Rect::from_min_max(pos2(rect.left(), (bottom - 30.0).max(rect.center().y - 4.0)), rect.max);
            for (col, row) in (0..4).flat_map(|c| (0..2).map(move |r| (c, r))) {
                let pos = pos2(rect.center().x - 7.5 + col as f32 * 5.0, bottom - 9.0 + row as f32 * 5.0);
                ui.painter().circle_filled(pos, 1.4, pal.text_dim);
            }
            if ui.interact(grip, ui.id().with(("chain_tile", tile.key, "grip")), Sense::drag()).drag_started() {
                todo.push(Do::Grab(index));
            }
            bottom = grip.top();
        }
        let room = bottom - rect.top() - 14.0;
        let mut job = egui::text::LayoutJob::simple_singleline(tile.name.clone(), FontId::proportional(NARROW_TEXT), pal.text);
        job.wrap = egui::text::TextWrapping::truncate_at_width(room.max(0.0));
        let text = ui.painter().layout_job(job);
        if room >= 24.0 {
            // Turned a quarter clockwise about its top left corner
            let at = pos2(rect.center().x + text.size().y / 2.0, rect.top() + 12.0);
            ui.painter().add(egui::epaint::TextShape::new(at, text, pal.text).with_angle(std::f32::consts::FRAC_PI_2));
        }
    }

    /// The inside of an open tile: free inputs, controls, then free outputs
    fn tile_details(&mut self, ui: &mut egui::Ui, tile: &Tile, shown: &Shown, todo: &mut Vec<Do>) {
        let now_picked = self.mobile.picked;
        let ports = |ui: &mut egui::Ui, is_output: bool, todo: &mut Vec<Do>| {
            let all = if is_output { &tile.outputs } else { &tile.inputs };
            let free: Vec<usize> = (0..all.len())
                .filter(|&i| all[i].connects && !shown.wires.iter().any(|w| {
                    if is_output { (w.from, w.from_port) == (tile.id, i) } else { (w.to, w.to_port) == (tile.id, i) }
                }))
                .collect();
            if free.is_empty() || tile.id >= NOT_A_NODE {
                return;
            }
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
                for port in free {
                    let picked = Picked::Port { tile: tile.key, port, is_output };
                    if port_chip(ui, &all[port], now_picked == Some(picked)).clicked() {
                        todo.push(Do::Pick(picked));
                    }
                }
            });
        };
        ports(ui, false, todo);

        // A sequencer is mostly its grid, which would be a long way down
        let grid_first = tile.template == NodeTemplate::Sequencer;
        if grid_first {
            self.node_ui(ui, tile.node);
        }

        let inputs = self.state.graph[tile.node].inputs.clone();
        for (port, (name, input)) in inputs.iter().enumerate() {
            let feeding = shown.wires.iter().find(|w| (w.to, w.to_port) == (tile.id, port))
                .and_then(|w| shown.tiles.iter().find(|t| t.id == w.from));
            let Some(param) = self.state.graph.inputs.get_mut(*input) else { continue };
            // Settings without a parameter are only what an unconnected port reads as
            let settable = matches!(&param.value, ValueType::Float { backend_param_id: Some(_), .. } | ValueType::String { .. });
            if matches!(param.kind, InputParamKind::ConnectionOnly) || !param.shown_inline || !settable {
                continue;
            }
            match feeding {
                Some(from) => {
                    ui.label(egui::RichText::new(format!("{name}: set by {}", from.name)).weak());
                }
                None => render_param_row(ui, name, &mut param.value),
            }
        }
        if !grid_first {
            self.node_ui(ui, tile.node);
        }

        ui.horizontal_wrapped(|ui| {
            if let Some(context) = &tile.inside {
                let text = if tile.template == NodeTemplate::VoiceAllocator { "Open voices" } else { "Open group" };
                if ui.button(text).clicked() {
                    todo.push(Do::Enter(context.clone()));
                }
            }
            if let Some(script) = self.state.graph[tile.node].user_data.script_id {
                if ui.button("Edit script").clicked() {
                    todo.push(Do::EditScript(script));
                }
            }
            if let Key::Group(id) = tile.key {
                if ui.button("Ungroup").clicked() {
                    todo.push(Do::Ungroup(id));
                }
            }
            if can_delete(tile) && ui.button("Delete").clicked() {
                todo.push(Do::Edit(deletion(tile, shown)));
            }
        });
        ports(ui, true, todo);
    }

    /// A node's own controls, beyond its parameters
    fn node_ui(&mut self, ui: &mut egui::Ui, node: NodeId) {
        if let Some(data) = self.state.graph.nodes.get(node).map(|n| &n.user_data) {
            let _ = data.bottom_ui(ui, node, &self.state.graph, &mut self.user_state);
        }
    }

    /// Along the bottom: what's being placed or connected, and what else can be done with it
    fn mobile_bar(&mut self, ui: &mut egui::Ui, body: Rect, shown: &Shown, pal: &Palette, todo: &mut Vec<Do>) {
        // Leaving the omnibutton free
        let bar = Rect::from_min_max(
            pos2(body.left() + MARGIN, body.bottom() - BAR_H - MARGIN),
            pos2(body.right() - END_ROOM, body.bottom() - MARGIN),
        );
        let panel = |ui: &mut egui::Ui, color: Color32, line: Color32| {
            ui.interact(bar, ui.id().with("chain_bar"), Sense::click_and_drag());
            ui.painter().rect(bar, 12.0, color, Stroke::new(1.0, line), StrokeKind::Inside);
        };

        if let Some(mut held) = self.mobile.held.take() {
            let released = !ui.input(|i| i.pointer.any_down());
            let mut keep = true;
            match (held.what, held.at) {
                (What::Tile(key), at) => {
                    let tile = shown.tile(key).filter(|t| can_delete(t));
                    if let Some(tile) = tile {
                        let over = at.is_some_and(|at| bar.contains(at));
                        let red = Color32::from_rgb(200, 60, 60);
                        panel(ui, if over { red } else { pal.surface_alt }, red);
                        let color = if over { Color32::WHITE } else { pal.text };
                        ui.painter().text(bar.center(), Align2::CENTER_CENTER, "Drop here to delete", FontId::proportional(15.0), color);
                        if over && released {
                            // Rather than whatever tile is under the bar
                            todo.clear();
                            todo.push(Do::Edit(deletion(tile, shown)));
                        }
                    }
                    keep = !released && at.is_some();
                }
                (What::New(template), None) => {
                    panel(ui, pal.surface_alt, pal.line);
                    let on_dot = (0..shown.links.len()).any(|i| shown.put_into(&held, i).is_some());
                    let hint = if on_dot { "Drag it to a dot" } else { "Drag it to a node" };
                    ui.scope_builder(
                        egui::UiBuilder::new().max_rect(bar.shrink2(vec2(10.0, 6.0))).layout(egui::Layout::right_to_left(egui::Align::Center)),
                        |ui| {
                            ui.spacing_mut().button_padding.x = 8.0;
                            if ui.button("×").on_hover_text("Cancel").clicked() {
                                keep = false;
                            }
                            if ui.button("Leave loose").clicked() {
                                let below = self.state.node_positions.values().fold(Pos2::ZERO, |a, p| pos2(a.x, a.y.max(p.y + 200.0)));
                                let edit = Edit { description: "Add node", add: Some((template, below)), delete: None, wires: shown.wires.clone() };
                                todo.push(Do::Edit(edit));
                            }
                            ui.add(egui::Label::new(egui::RichText::new(hint).color(pal.text_dim)).truncate());
                        },
                    );
                    // The node, waiting to be picked up
                    let waiting = Rect::from_min_size(bar.left_top() - vec2(0.0, TITLE_H + 14.0), vec2(180.0, TITLE_H));
                    if ui.interact(waiting, ui.id().with("chain_new"), Sense::drag()).drag_started() {
                        held.at = ui.input(|i| i.pointer.interact_pos());
                    }
                    ghost(ui.painter(), waiting, &held.name, pal);
                }
                (What::New(_), Some(_)) if released => held.at = None,
                _ => {}
            }
            if let (Some(_), Some(now)) = (held.at, ui.input(|i| i.pointer.interact_pos())) {
                held.at = Some(now);
                let above = egui::LayerId::new(egui::Order::Tooltip, ui.id().with("chain_ghost"));
                // Above the finger, which would hide it
                let rect = Rect::from_center_size(now - vec2(0.0, 46.0), vec2(170.0, 38.0));
                ghost(&ui.ctx().layer_painter(above), rect, &held.name, pal);
                ui.ctx().request_repaint();
            }
            if keep {
                self.mobile.held = Some(held);
            }
            return;
        }

        let Some(picked) = self.mobile.picked else { return };
        let mut buttons: Vec<(&str, Do)> = Vec::new();
        let text = match picked {
            Picked::Cable(wire) => {
                let ends = (shown.tiles.iter().find(|t| t.id == wire.from), shown.tiles.iter().find(|t| t.id == wire.to));
                let (Some(from), Some(to), true) = (ends.0, ends.1, shown.wires.contains(&wire)) else {
                    self.mobile.picked = None;
                    return;
                };
                let wires: Vec<Wire> = shown.wires.iter().copied().filter(|w| *w != wire).collect();
                if shown.allowed(&wires) {
                    buttons.push(("Unplug", Do::Edit(Edit { description: "Disconnect nodes", add: None, delete: None, wires })));
                }
                if from.id < NOT_A_NODE {
                    buttons.push(("Branch", Do::Pick(Picked::Port { tile: from.key, port: wire.from_port, is_output: true })));
                }
                format!("{} to {} ({})", from.name, to.name, to.inputs[wire.to_port].name)
            }
            Picked::Port { tile, port, is_output } => {
                let Some(port) = shown.tile(tile).and_then(|t| if is_output { t.outputs.get(port) } else { t.inputs.get(port) }) else {
                    self.mobile.picked = None;
                    return;
                };
                if is_output { format!("{}: tap where it goes", port.name) } else { format!("{}: tap its source", port.name) }
            }
        };
        panel(ui, pal.surface_alt, pal.line);
        ui.scope_builder(
            egui::UiBuilder::new().max_rect(bar.shrink2(vec2(10.0, 6.0))).layout(egui::Layout::right_to_left(egui::Align::Center)),
            |ui| {
                ui.spacing_mut().button_padding.x = 8.0;
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui.button("×").clicked() {
                    self.mobile.picked = None;
                }
                for (name, action) in buttons {
                    if ui.button(name).clicked() {
                        todo.push(action);
                    }
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let mut job = egui::text::LayoutJob::simple(text, FontId::proportional(12.5), pal.text, ui.available_width());
                    job.wrap.max_rows = 2;
                    let text = ui.painter().layout_job(job);
                    ui.label(text);
                });
            },
        );
    }

    /// The list of ways to connect two nodes
    fn mobile_choices(&mut self, ui: &mut egui::Ui, todo: &mut Vec<Do>) {
        let Some((title, ways)) = &self.mobile.choices else { return };
        let mut close = false;
        let response = crate::mobile::show_modal(ui.ctx(), egui::Modal::new(ui.id().with("chain_choices")), |ui| {
            ui.set_width((ui.ctx().content_rect().width() - 60.0).min(340.0));
            ui.label(egui::RichText::new(title).strong());
            egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
                for (name, edit) in ways {
                    if ui.add_sized([ui.available_width(), 40.0], egui::Button::new(name).truncate()).clicked() {
                        todo.push(Do::Edit(edit.clone()));
                        close = true;
                    }
                }
            });
            close |= ui.button("Cancel").clicked();
        });
        if close || response.should_close() {
            self.mobile.choices = None;
        }
    }

    /// A step sequencer's grid, filling the screen
    fn mobile_sequencer(&mut self, ui: &mut egui::Ui, pal: &Palette) {
        let Some(node) = self.user_state.open_sequencer else { return };
        if !self.state.graph.nodes.get(node).is_some_and(|n| n.user_data.template == NodeTemplate::Sequencer) {
            self.user_state.open_sequencer = None;
            return;
        }
        let screen = ui.ctx().content_rect();
        let mut close = false;
        egui::Area::new(ui.id().with("chain_sequencer")).order(egui::Order::Foreground).fixed_pos(screen.min).show(ui.ctx(), |ui| {
            close |= ui.interact(screen, ui.id().with("outside"), Sense::click_and_drag()).clicked();
            ui.painter().rect_filled(ui.ctx().viewport_rect(), 0.0, pal.scrim);
            let panel = screen.shrink(8.0);
            ui.interact(panel, ui.id().with("panel"), Sense::click_and_drag());
            ui.painter().rect(panel, 14.0, pal.surface, Stroke::new(1.0, pal.line), StrokeKind::Inside);
            let inner = panel.shrink(10.0);
            let (title, grid) = inner.split_top_bottom_at_y(inner.top() + TITLE_H);
            ui.painter().text(title.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER, "Step Sequencer", FontId::proportional(17.0), pal.text);
            let done = Rect::from_min_max(pos2(title.right() - 76.0, title.top()), title.max - vec2(0.0, 4.0));
            close |= ui.put(done, egui::Button::new("Done")).clicked();
            super::sequencer_grid::show_big(ui, grid, node, &self.state.graph, &mut self.user_state);
        });
        if close {
            self.user_state.open_sequencer = None;
            self.user_state.sequencer_stroke = None;
        }
    }

    /// The list of nodes to add, by category
    fn mobile_picker(&mut self, ui: &mut egui::Ui, shared: &mut SharedPaneState, pal: &Palette) {
        if !self.mobile.adding {
            return;
        }
        let screen = ui.ctx().content_rect();
        let mut chosen = None;
        let mut close = false;
        egui::Area::new(ui.id().with("chain_picker")).order(egui::Order::Foreground).fixed_pos(screen.min).show(ui.ctx(), |ui| {
            let outside = ui.interact(screen, ui.id().with("outside"), Sense::click_and_drag());
            close |= outside.clicked();
            ui.painter().rect_filled(ui.ctx().viewport_rect(), 0.0, pal.scrim);
            let panel = screen.shrink2(vec2(14.0, 20.0));
            ui.interact(panel, ui.id().with("panel"), Sense::click_and_drag());
            ui.painter().rect(panel, 14.0, pal.surface, Stroke::new(1.0, pal.line), StrokeKind::Inside);
            ui.scope_builder(egui::UiBuilder::new().max_rect(panel.shrink(14.0)), |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Add node").strong().size(17.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        close |= ui.button("×").clicked();
                        if ui.button("Layers…").clicked() {
                            *shared.mobile_add = Some(MobileAdd::Other);
                            close = true;
                        }
                    });
                });
                ui.add(egui::TextEdit::singleline(&mut self.mobile.search).hint_text("Search…").desired_width(f32::INFINITY));
                let search = self.mobile.search.to_lowercase();
                let mut templates = NodeTemplate::all_finder_kinds();
                // Voice allocators can't be nested
                templates.retain(|t| *t != NodeTemplate::VoiceAllocator || !self.inside_voice_allocator());
                templates.retain(|t| t.display_label().to_lowercase().contains(&search) || t.category().to_lowercase().contains(&search));
                egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                    let width = (ui.available_width() - 8.0) / 2.0;
                    for group in templates.chunk_by(|a, b| a.category() == b.category()) {
                        ui.add_space(4.0);
                        ui.label(egui::RichText::new(group[0].category()).color(pal.text_dim).size(13.0));
                        for pair in group.chunks(2) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                for template in pair {
                                    let button = egui::Button::new(template.display_label()).truncate();
                                    if ui.add_sized([width, 42.0], button).clicked() {
                                        chosen = Some(*template);
                                    }
                                }
                            });
                        }
                    }
                });
            });
        });
        if let Some(template) = chosen {
            let (inputs, outputs) = self.ports_of(template);
            let what = What::New(template);
            self.mobile.held = Some(Held { what, name: template.display_label().to_string(), inputs, outputs, at: None });
            close = true;
        }
        if close {
            self.mobile.adding = false;
            self.mobile.search.clear();
        }
    }

    /// The ports a new node would have
    fn ports_of(&mut self, template: NodeTemplate) -> (Vec<Port>, Vec<Port>) {
        let mut graph = Graph::new();
        let user_data = template.user_data(&mut self.user_state);
        let id = graph.add_node(String::new(), user_data, |graph, id| template.build_node(graph, &mut self.user_state, id));
        let inputs = graph[id].inputs.iter().map(|(name, id)| {
            let param = graph.get_input(*id);
            Port { name: name.clone(), typ: param.typ, connects: !matches!(param.kind, InputParamKind::ConstantOnly) }
        }).collect();
        let outputs = graph[id].outputs.iter()
            .map(|(name, id)| Port { name: name.clone(), typ: graph.get_output(*id).typ, connects: true })
            .collect();
        (inputs, outputs)
    }

    /// Change the graph in the engine, as one undoable step, and show the result. `before` is all the
    /// cables there are now. Returns the id of the node that was added.
    fn apply_edit(&mut self, edit: Edit, before: &[Wire], shared: &mut SharedPaneState) -> Result<Option<u32>, String> {
        let (Some(layer), Some(track), Some(controller)) = (self.track_id, self.backend_track_id, shared.audio_controller) else {
            return Err("No track".to_string());
        };
        let va = self.va_context();
        let (mut cut, mut join) = wiring::difference(before, &edit.wires);
        let mut controller = controller.lock().unwrap();
        let mut added = None;
        let nodes = if let Some((template, at)) = edit.add {
            let mut node = SerializedNode::new(0, template.backend_type_name());
            node.position = at.into();
            if template == NodeTemplate::AmpSim {
                // An amp with no model is just a wire. This way it's also loaded before it reaches the audio thread
                node.nam_model_path = self.user_state.available_nam_models.iter().find(|m| m.is_bundled).map(|m| m.path.clone());
            }
            let occupied: Vec<Pos2> = self.state.node_positions.values().copied().collect();
            let preset = prepare_paste(vec![node], Vec::new(), va.is_some(), at, &occupied).ok_or("It can't go here")?;
            let ids = controller.insert_graph_nodes(track, va, &preset, self.groups_around())?;
            added = Some(*ids.first().ok_or("The node wasn't added")?);
            for end in join.iter_mut().flat_map(|w| [&mut w.from, &mut w.to]).filter(|id| **id == NEW) {
                *end = added.unwrap_or(NEW);
            }
            Some(actions::NodeSetAction::pasted(layer, va, ids))
        } else if let Some(id) = edit.delete {
            // Its own cables go with it, and come back with it
            cut.retain(|w| w.from != id && w.to != id);
            let taken = controller.take_graph_nodes(track, va, vec![id])?;
            Some(actions::NodeSetAction::deleted(layer, va, taken, edit.description))
        } else {
            None
        };
        actions::RewireAction::swap_wires(&mut controller, track, va, &cut, &join);
        drop(controller);

        let action = actions::RewireAction::new(layer, va, edit.description, nodes, cut, join);
        shared.action_executor.push_applied(Box::new(actions::NodeGraphAction::Rewire(action)));
        self.graph_changed(shared);
        self.refresh_view();
        Ok(added)
    }
}

fn can_delete(tile: &Tile) -> bool {
    tile.id < NOT_A_NODE && is_copyable(&SerializedNode::new(0, tile.template.backend_type_name()))
}

/// Delete a node, joining what was on either side of it
fn deletion(tile: &Tile, shown: &Shown) -> Edit {
    let joined = wiring::bridge(&shown.wires, tile.id, &port_types(&tile.inputs, &tile.outputs));
    let mut wires = wiring::without(&joined, tile.id);
    if !shown.allowed(&wires) {
        // Next to a group, whose cables can't be moved
        wires = wiring::without(&shown.wires, tile.id);
    }
    Edit { description: "Delete node", add: None, delete: Some(tile.id), wires }
}

fn distance_to_line(p: Pos2, line: &Line) -> f32 {
    let along = line.to - line.from;
    let t = ((p - line.from).dot(along) / along.length_sq().max(1.0)).clamp(0.0, 1.0);
    p.distance(line.from + along * t)
}

/// A node being carried
fn ghost(painter: &egui::Painter, rect: Rect, name: &str, pal: &Palette) {
    painter.rect(rect, 8.0, pal.accent, Stroke::new(1.0, pal.line), StrokeKind::Inside);
    painter.with_clip_rect(rect).text(rect.center(), Align2::CENTER_CENTER, name, FontId::proportional(15.0), pal.on_accent);
}

fn chevron(painter: &egui::Painter, c: Pos2, color: Color32) {
    painter.line(vec![c + vec2(-3.0, -6.0), c + vec2(3.0, 0.0), c + vec2(-3.0, 6.0)], Stroke::new(2.0, color));
}

/// Desktop port color per signal type (matches `DataType::data_type_color`).
fn type_color(t: DataType) -> Color32 {
    match t {
        DataType::Audio => Color32::from_rgb(100, 150, 255), // blue
        DataType::Midi => Color32::from_rgb(100, 255, 100),  // green
        DataType::CV => Color32::from_rgb(255, 150, 100),    // orange
    }
}

/// A port with nothing connected to it
fn port_chip(ui: &mut egui::Ui, port: &Port, picked: bool) -> egui::Response {
    let color = ui.visuals().text_color();
    let text = ui.painter().layout_no_wrap(port.name.clone(), FontId::proportional(12.5), color);
    let (rect, resp) = ui.allocate_exact_size(vec2(text.size().x + 28.0, 32.0), Sense::click());
    let dot = pos2(rect.left() + 10.0, rect.center().y);
    if picked {
        ui.painter().rect_filled(rect, 8.0, ui.visuals().selection.bg_fill);
    }
    ui.painter().circle_filled(dot, 5.0, type_color(port.typ));
    ui.painter().galley(pos2(dot.x + 10.0, rect.center().y - text.size().y / 2.0), text, color);
    resp
}

/// One parameter row: a touch control matching the desktop widget rule (enum → dropdown, ranged →
/// slider, plain → stepper, string → field). Mutates the value in place; dispatch happens later via
/// `check_parameter_changes`.
fn render_param_row(ui: &mut egui::Ui, name: &str, value: &mut ValueType) {
    match value {
        ValueType::Float { value, min, max, unit, enum_labels, .. } => {
            ui.label(name);
            if let Some(labels) = enum_labels {
                let mut sel = (*value as usize).min(labels.len().saturating_sub(1));
                egui::ComboBox::from_id_salt(name)
                    .width(ui.available_width().min(240.0))
                    .selected_text(labels.get(sel).copied().unwrap_or("?"))
                    .show_ui(ui, |ui| {
                        for (i, label) in labels.iter().enumerate() {
                            ui.selectable_value(&mut sel, i, *label);
                        }
                    });
                *value = sel as f32;
            } else if *max > *min {
                // Give the rail a visible color so the full track length reads (the theme's default
                // inactive fill can be near-transparent); trailing_fill shows progress along it.
                ui.scope(|ui| {
                    let rail = crate::theme::color(ui.ctx(), "slider-rail");
                    ui.visuals_mut().widgets.inactive.bg_fill = rail;
                    ui.visuals_mut().widgets.inactive.weak_bg_fill = rail;
                    ui.visuals_mut().widgets.hovered.bg_fill = rail;
                    // Leave room for the number beside it
                    ui.spacing_mut().slider_width = (ui.available_width() - 96.0).clamp(80.0, 260.0);
                    ui.add(egui::Slider::new(value, *min..=*max).suffix(*unit).trailing_fill(true));
                });
            } else {
                ui.add(egui::DragValue::new(value).speed(0.1));
            }
        }
        ValueType::String { value } => {
            ui.label(name);
            ui.text_edit_singleline(value);
        }
    }
}
