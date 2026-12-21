//! The step sequencer's grid of notes: small in the node itself, and filling the screen on phones.

use super::graph_data::{DataType, GraphState, NodeData, ValueType, NOTE_NAMES};
use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Pos2, Rect, Sense, Stroke, Vec2};
use egui_node_graph2::{Graph, NodeId};

const ROWS: usize = 8;
const LABEL_WIDTH: f32 = 28.0;
/// Id of the parameter holding row 0's steps, one bit each
const FIRST_ROW_PARAM: u32 = 7;

/// What the grid shows
struct Pattern {
    steps: usize,
    /// From the lowest note up
    rows: [u16; ROWS],
    names: [String; ROWS],
}

impl Pattern {
    fn read(graph: &Graph<NodeData, DataType, ValueType>, node: NodeId) -> Self {
        let value = |name: &str, default: f32| {
            graph[node].get_input(name).ok()
                .and_then(|id| match &graph.get_input(id).value {
                    ValueType::Float { value, .. } => Some(*value),
                    _ => None,
                })
                .unwrap_or(default)
        };

        // Scale intervals for diatonic mode
        const SCALES: &[&[u8]] = &[
            &[0,2,4,5,7,9,11], &[0,2,3,5,7,8,10], &[0,2,3,5,7,9,10], &[0,2,4,5,7,9,10],
            &[0,2,4,7,9], &[0,3,5,7,10], &[0,3,5,6,7,10], &[0,2,3,5,7,8,11],
        ];
        let scale = (value("Scale", 0.0).round() >= 1.0)
            .then(|| SCALES[(value("Scale Type", 0.0) as usize).min(SCALES.len() - 1)]);
        let base = value("Key", 0.0) as usize + value("Octave", 4.0) as usize * 12;
        let name = |row: usize| {
            let note = base + match scale {
                Some(scale) => row / scale.len() * 12 + scale[row % scale.len()] as usize,
                None => row,
            };
            let note = note.min(127);
            format!("{}{}", NOTE_NAMES[note % 12], note / 12)
        };
        Self {
            steps: match value("Steps", 2.0).round() as i32 { 0 => 4, 1 => 8, _ => 16 },
            rows: std::array::from_fn(|row| value(&format!("Row{row}"), 0.0).round() as u16),
            names: std::array::from_fn(name),
        }
    }
}

/// Where the cells are. The steps can be split into parts, one above the other.
#[derive(Clone, Copy, Debug)]
struct Cells {
    origin: Pos2,
    size: Vec2,
    steps: usize,
    parts: usize,
    /// Space above each part
    heading: f32,
}

impl Cells {
    /// The biggest cells that fit
    fn fill(steps: usize, area: Rect) -> Self {
        let heading = 16.0;
        let fit = |parts: usize| {
            let size = vec2(
                (area.width() - LABEL_WIDTH) / (steps / parts) as f32,
                (area.height() / parts as f32 - heading) / ROWS as f32,
            );
            Self { origin: area.min, size: size.min(Vec2::splat(64.0)), steps, parts, heading }
        };
        let (one, two) = (fit(1), fit(2));
        if two.size.min_elem() > one.size.min_elem() { two } else { one }
    }

    fn per_part(&self) -> usize {
        self.steps / self.parts
    }

    fn part(&self, part: usize) -> Rect {
        let height = self.heading + self.size.y * ROWS as f32;
        let min = self.origin + vec2(LABEL_WIDTH, self.heading + part as f32 * height);
        Rect::from_min_size(min, vec2(self.per_part() as f32, ROWS as f32) * self.size)
    }

    fn cell(&self, row: usize, step: usize) -> Rect {
        let at = vec2((step % self.per_part()) as f32, (ROWS - 1 - row) as f32); // highest note on top
        Rect::from_min_size(self.part(step / self.per_part()).min + at * self.size, self.size)
    }

    /// The (row, step) at a position
    fn at(&self, pos: Pos2) -> Option<(usize, usize)> {
        (0..self.parts).map(|part| (part, self.part(part))).find(|(_, r)| r.contains(pos)).map(|(part, r)| {
            let at = (pos - r.min) / self.size;
            let column = (at.x as usize).min(self.per_part() - 1);
            (ROWS - 1 - (at.y as usize).min(ROWS - 1), part * self.per_part() + column)
        })
    }

    fn draw(&self, painter: &egui::Painter, pattern: &Pattern, hovered: Option<(usize, usize)>) {
        let color = |name: &str| crate::theme::color(painter.ctx(), name);
        let big = self.heading > 0.0;
        for part in 0..self.parts {
            painter.rect_filled(self.part(part), 0.0, color("display-bg"));
        }
        for row in 0..ROWS {
            for step in 0..self.steps {
                let hovered = hovered == Some((row, step));
                let fill = match (pattern.rows[row] & (1 << step) != 0, hovered) {
                    (true, false) => Color32::from_rgb(0x4C, 0xAF, 0x50),
                    (true, true) => Color32::from_rgb(0x66, 0xBB, 0x6A),
                    (false, true) => color("display-line"),
                    (false, false) => continue,
                };
                let (gap, round) = if big { (2.0, 4.0) } else { (0.5, 1.0) };
                painter.rect_filled(self.cell(row, step).shrink(gap), round, fill);
            }
        }
        for part in 0..self.parts {
            let r = self.part(part);
            for i in 0..=self.per_part() {
                let x = r.left() + i as f32 * self.size.x;
                let line = color(if i % 4 == 0 { "display-grid-strong" } else { "display-grid" });
                painter.vline(x, r.y_range(), Stroke::new(1.0, line));
                if big && i < self.per_part() {
                    let number = (part * self.per_part() + i + 1).to_string();
                    let at = pos2(x + self.size.x / 2.0, r.top() - 2.0);
                    painter.text(at, Align2::CENTER_BOTTOM, number, FontId::monospace(10.0), color("display-label"));
                }
            }
            for i in 0..=ROWS {
                painter.hline(r.x_range(), r.top() + i as f32 * self.size.y, Stroke::new(1.0, color("display-grid")));
            }
            for (row, name) in pattern.names.iter().enumerate() {
                let y = self.cell(row, part * self.per_part()).center().y;
                let font = FontId::monospace(if big { 11.0 } else { 8.0 });
                painter.text(pos2(r.left() - 2.0, y), Align2::RIGHT_CENTER, name, font, color("display-label"));
            }
        }
    }
}

/// The grid inside the node. Clicks toggle steps, or on touch screens open the big grid.
pub fn show(ui: &mut egui::Ui, node: NodeId, graph: &Graph<NodeData, DataType, ValueType>, user_state: &mut GraphState) {
    let pattern = Pattern::read(graph, node);
    let mut size = Vec2::splat(14.0);
    if user_state.touch {
        size.x = ((ui.available_width() - LABEL_WIDTH) / pattern.steps as f32).clamp(8.0, 24.0);
    }
    let total = vec2(LABEL_WIDTH, 0.0) + vec2(pattern.steps as f32, ROWS as f32) * size;
    let (rect, response) = ui.allocate_exact_size(total, Sense::click());
    let cells = Cells { origin: rect.min, size, steps: pattern.steps, parts: 1, heading: 0.0 };

    let under = response.hover_pos().or(response.interact_pointer_pos()).and_then(|pos| cells.at(pos));
    cells.draw(&ui.painter_at(rect), &pattern, under.filter(|_| !user_state.touch));
    if user_state.touch {
        ui.label(egui::RichText::new("Tap the grid to edit it").weak().small());
        if response.clicked() {
            user_state.open_sequencer = Some(node);
        }
    } else if let Some((row, step)) = under.filter(|_| response.clicked()) {
        let steps = pattern.rows[row] ^ (1 << step);
        user_state.pending_sequencer_changes.push((node, FIRST_ROW_PARAM + row as u32, steps as f32));
    }
}

/// The grid filling `area`, for fingers. Dragging sets or clears every step it crosses, whichever the
/// first one needed.
pub fn show_big(ui: &mut egui::Ui, area: Rect, node: NodeId, graph: &Graph<NodeData, DataType, ValueType>, user_state: &mut GraphState) {
    let mut pattern = Pattern::read(graph, node);
    let before = pattern.rows;
    let mut cells = Cells::fill(pattern.steps, area);
    let used = cells.part(cells.parts - 1).max - cells.origin;
    cells.origin.x += ((area.width() - used.x) / 2.0).max(0.0);

    let response = ui.interact(area, ui.id().with("big_sequencer"), Sense::click_and_drag());
    let down = response.is_pointer_button_down_on();
    let mut set = |pattern: &mut Pattern, pos: Pos2, on: Option<bool>| {
        let (row, step) = cells.at(pos)?;
        let on = on.unwrap_or(pattern.rows[row] & (1 << step) == 0);
        if on { pattern.rows[row] |= 1 << step } else { pattern.rows[row] &= !(1 << step) }
        Some(on)
    };
    if let Some(pos) = response.interact_pointer_pos().filter(|_| down || response.clicked()) {
        user_state.sequencer_stroke = match user_state.sequencer_stroke {
            // A quick drag can skip over cells between frames
            Some((from, on)) => {
                let pieces = (from.distance(pos) / 8.0).ceil().max(1.0) as usize;
                for i in 1..=pieces {
                    set(&mut pattern, from.lerp(pos, i as f32 / pieces as f32), Some(on));
                }
                Some((pos, on))
            }
            None => set(&mut pattern, pos, None).map(|on| (pos, on)),
        };
    }
    if !down {
        user_state.sequencer_stroke = None;
    }

    cells.draw(ui.painter(), &pattern, None);
    for row in (0..ROWS).filter(|&row| pattern.rows[row] != before[row]) {
        user_state.pending_sequencer_changes.push((node, FIRST_ROW_PARAM + row as u32, pattern.rows[row] as f32));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_are_finger_sized_on_a_phone_and_can_be_hit() {
        for (width, height, parts, smallest) in [(340.0, 640.0, 2, 34.0), (740.0, 225.0, 1, 26.0)] {
            let area = Rect::from_min_size(pos2(20.0, 80.0), vec2(width, height));
            for steps in [4, 8, 16] {
                let cells = Cells::fill(steps, area);
                assert!(cells.size.min_elem() >= smallest, "{steps} steps in {area:?}: {:?}", cells.size);
                for (row, step) in (0..ROWS).flat_map(|r| (0..steps).map(move |s| (r, s))) {
                    let cell = cells.cell(row, step);
                    assert!(area.expand(0.1).contains_rect(cell));
                    assert_eq!(cells.at(cell.center()), Some((row, step)));
                }
                assert_eq!(cells.at(area.min), None);
            }
            assert_eq!(Cells::fill(16, area).parts, parts);
        }
    }
}
