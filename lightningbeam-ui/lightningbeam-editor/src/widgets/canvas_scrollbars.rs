//! Scroll bars for panes that draw their own pannable canvas (so can't use `egui::ScrollArea`).
//!
//! The bars get a strip of their own along the right and bottom edges rather than floating over
//! the canvas: several panes act on raw pointer presses, which an overlay wouldn't block.

use eframe::egui::{self, pos2, vec2, Rect, Sense};

const THICKNESS: f32 = 12.0;
const MIN_HANDLE: f32 = 24.0;

/// One direction of the view, in whatever unit the pane scrolls by.
#[derive(Clone, Copy, Debug)]
pub struct ScrollAxis {
    /// Start and end of the content. Widened as needed to include the current view.
    pub content: (f64, f64),
    /// Position of the view's left/top edge
    pub start: f64,
    /// Length of the visible part
    pub visible: f64,
}

impl ScrollAxis {
    /// An axis for an unbounded canvas: leaves half a view of space around the content.
    pub fn with_margin(content: (f64, f64), start: f64, visible: f64) -> Self {
        let margin = visible / 2.0;
        Self { content: (content.0 - margin, content.1 + margin), start, visible }
    }

    fn bounds(&self) -> (f64, f64) {
        (self.content.0.min(self.start), self.content.1.max(self.start + self.visible))
    }
}

/// State kept while a handle is dragged. The bounds are frozen so the handle tracks the pointer.
#[derive(Clone, Copy)]
struct HandleDrag {
    bounds: (f64, f64),
    start: f64,
    pointer: f32,
}

pub struct CanvasScrollbars {
    outer: Rect,
    inner: Rect,
}

impl CanvasScrollbars {
    /// Reserve space for the bars; draw the canvas in the returned rect. Nothing is reserved on
    /// mobile, where touch panning does the job, or in panes too small to spare the room.
    pub fn reserve(rect: Rect, is_mobile: bool) -> (Rect, Self) {
        let inner = if is_mobile || rect.width() < 100.0 || rect.height() < 80.0 {
            rect
        } else {
            Rect::from_min_max(rect.min, rect.max - vec2(THICKNESS, THICKNESS))
        };
        (inner, Self { outer: rect, inner })
    }

    /// Draw the bars alongside `area`, the part of the pane that scrolls. Returns the new start
    /// of the view for each axis the user moved.
    pub fn show(
        &self,
        ui: &egui::Ui,
        id: egui::Id,
        area: Rect,
        horizontal: ScrollAxis,
        vertical: ScrollAxis,
    ) -> (Option<f64>, Option<f64>) {
        if self.inner == self.outer {
            return (None, None);
        }
        let gutter = ui.visuals().extreme_bg_color;
        let (inner, outer) = (self.inner, self.outer);
        let painter = ui.painter();
        painter.rect_filled(Rect::from_min_max(pos2(inner.right(), outer.top()), outer.max), 0.0, gutter);
        painter.rect_filled(Rect::from_min_max(pos2(outer.left(), inner.bottom()), outer.max), 0.0, gutter);

        let h_track = Rect::from_min_max(pos2(area.left(), inner.bottom()), pos2(area.right(), outer.bottom()));
        let v_track = Rect::from_min_max(pos2(inner.right(), area.top()), pos2(outer.right(), area.bottom()));
        (
            scrollbar(ui, id.with("h_scroll"), h_track, false, horizontal),
            scrollbar(ui, id.with("v_scroll"), v_track, true, vertical),
        )
    }
}

/// Offset and length of the handle along a track of length `track`.
fn handle_span(track: f32, bounds: (f64, f64), start: f64, visible: f64) -> (f32, f32) {
    let total = (bounds.1 - bounds.0).max(f64::EPSILON);
    let size = ((visible / total) as f32 * track).clamp(MIN_HANDLE, track);
    let range = total - visible;
    let t = if range > 0.0 { ((start - bounds.0) / range).clamp(0.0, 1.0) } else { 0.0 };
    (t as f32 * (track - size), size)
}

fn scrollbar(ui: &egui::Ui, id: egui::Id, track: Rect, is_vertical: bool, axis: ScrollAxis) -> Option<f64> {
    let along = |p: egui::Pos2| if is_vertical { p.y - track.top() } else { p.x - track.left() };
    let length = if is_vertical { track.height() } else { track.width() };
    // Written so that NaN also bails out
    if !(length > MIN_HANDLE * 1.5 && axis.visible > 0.0 && axis.start.is_finite()) {
        return None;
    }

    let response = ui.interact(track, id, Sense::drag());
    let mut bounds = axis.bounds();
    let mut start = axis.start;

    if response.drag_started() {
        if let Some(pointer) = response.interact_pointer_pos().map(along) {
            let (offset, size) = handle_span(length, bounds, start, axis.visible);
            if !(offset..=offset + size).contains(&pointer) {
                // Pressed beside the handle: centre it on the pointer, then drag from there
                let t = ((pointer - size / 2.0) / (length - size).max(1.0)).clamp(0.0, 1.0);
                start = bounds.0 + t as f64 * (bounds.1 - bounds.0 - axis.visible);
            }
            ui.data_mut(|d| d.insert_temp(id, HandleDrag { bounds, start, pointer }));
        }
    } else if response.dragged() {
        let drag = ui.data(|d| d.get_temp::<HandleDrag>(id));
        if let (Some(drag), Some(pointer)) = (drag, response.interact_pointer_pos().map(along)) {
            bounds = drag.bounds;
            let (_, size) = handle_span(length, bounds, drag.start, axis.visible);
            let range = (bounds.1 - bounds.0 - axis.visible).max(0.0);
            let moved = (pointer - drag.pointer) as f64 * range / (length - size).max(1.0) as f64;
            start = (drag.start + moved).clamp(bounds.0, bounds.0 + range);
        }
    }

    // Nothing to scroll to: leave the track empty
    if bounds.1 - bounds.0 > axis.visible * 1.0001 {
        let (offset, size) = handle_span(length, bounds, start, axis.visible);
        let handle = if is_vertical {
            Rect::from_min_size(track.min + vec2(0.0, offset), vec2(track.width(), size))
        } else {
            Rect::from_min_size(track.min + vec2(offset, 0.0), vec2(size, track.height()))
        };
        let strength = if response.dragged() { 0.7 } else if response.hovered() { 0.5 } else { 0.3 };
        let color = ui.visuals().text_color().gamma_multiply(strength);
        ui.painter().rect_filled(handle.shrink(2.0), 4.0, color);
    }

    (start != axis.start).then(|| {
        ui.ctx().request_repaint(); // the pane has already drawn this frame
        start
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, Modifiers, PointerButton, Pos2};

    /// Press at `from` and drag to `to` in a 412x312 pane (so 400x300 of canvas).
    fn drag(from: Pos2, to: Pos2, mut h: ScrollAxis, mut v: ScrollAxis) -> (f64, f64) {
        let ctx = egui::Context::default();
        let pane = Rect::from_min_size(Pos2::ZERO, vec2(412.0, 312.0));
        let mut frame = |events: Vec<Event>| {
            let input = egui::RawInput { screen_rect: Some(pane), events, ..Default::default() };
            let _ = ctx.run(input, |ctx| {
                egui::CentralPanel::default().frame(egui::Frame::NONE).show(ctx, |ui| {
                    let (canvas, bars) = CanvasScrollbars::reserve(pane, false);
                    let (x, y) = bars.show(ui, egui::Id::new("test"), canvas, h, v);
                    h.start = x.unwrap_or(h.start);
                    v.start = y.unwrap_or(v.start);
                });
            });
        };
        let button = |pos, pressed| Event::PointerButton {
            pos, pressed, button: PointerButton::Primary, modifiers: Modifiers::NONE,
        };
        frame(vec![]);
        frame(vec![Event::PointerMoved(from)]);
        frame(vec![button(from, true)]);
        frame(vec![Event::PointerMoved(from.lerp(to, 0.5))]);
        frame(vec![Event::PointerMoved(to)]);
        frame(vec![button(to, false)]);
        (h.start, v.start)
    }

    fn axis(end: f64, visible: f64) -> ScrollAxis {
        ScrollAxis { content: (0.0, end), start: 0.0, visible }
    }

    #[test]
    fn dragging_a_handle_scrolls_its_own_axis() {
        // Handle is 100 of 400 px, so 300 px of travel covers the 30 s that are out of view
        let (x, y) = drag(pos2(50.0, 306.0), pos2(150.0, 306.0), axis(40.0, 10.0), axis(1200.0, 300.0));
        assert!((x - 10.0).abs() < 1e-3, "{x}");
        assert_eq!(y, 0.0);

        let (x, y) = drag(pos2(406.0, 10.0), pos2(406.0, 85.0), axis(40.0, 10.0), axis(1200.0, 300.0));
        assert_eq!(x, 0.0);
        assert!((y - 300.0).abs() < 1e-2, "{y}");
    }

    #[test]
    fn scrolling_stops_at_the_content_edges() {
        let (x, _) = drag(pos2(50.0, 306.0), pos2(2000.0, 306.0), axis(40.0, 10.0), axis(1.0, 1.0));
        assert!((x - 30.0).abs() < 1e-6, "{x}");
        let (x, _) = drag(pos2(50.0, 306.0), pos2(-500.0, 306.0), axis(40.0, 10.0), axis(1.0, 1.0));
        assert_eq!(x, 0.0);
    }

    #[test]
    fn pressing_beside_the_handle_jumps_there() {
        let p = pos2(350.0, 306.0);
        let (x, _) = drag(p, p, axis(40.0, 10.0), axis(1.0, 1.0));
        assert!((x - 30.0).abs() < 1e-3, "{x}");
    }

    #[test]
    fn content_that_fits_does_not_scroll() {
        let (x, _) = drag(pos2(50.0, 306.0), pos2(300.0, 306.0), axis(5.0, 10.0), axis(1.0, 1.0));
        assert_eq!(x, 0.0);
    }

    #[test]
    fn mobile_reserves_nothing() {
        let pane = Rect::from_min_size(Pos2::ZERO, vec2(400.0, 300.0));
        assert_eq!(CanvasScrollbars::reserve(pane, true).0, pane);
    }
}
