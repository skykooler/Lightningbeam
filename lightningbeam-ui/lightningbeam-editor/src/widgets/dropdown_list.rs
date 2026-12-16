//! Full-width selectable list for use inside popups and dropdowns.
//!
//! Solves the recurring issue where `selectable_label` inside `ScrollArea`
//! inside a `Popup` doesn't fill the available width, making only the text
//! portion clickable.

use eframe::egui;
use egui::Ui;

/// Render a full-width selectable list item.
///
/// Unlike `ui.selectable_label()`, this allocates the full available width
/// for the clickable area, matching native menu item behavior.
pub fn list_item(ui: &mut Ui, selected: bool, label: &str) -> bool {
    let desired_width = ui.available_width();
    let height = ui.spacing().interact_size.y;
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(desired_width, height),
        egui::Sense::click(),
    );

    let mut elided = false;
    if ui.is_rect_visible(rect) {
        let visuals = ui.visuals();
        if selected {
            ui.painter().rect_filled(rect, 2.0, visuals.selection.bg_fill);
        } else if response.hovered() {
            ui.painter().rect_filled(rect, 2.0, visuals.widgets.hovered.bg_fill);
        }

        let text_color = if selected {
            visuals.selection.stroke.color
        } else if response.hovered() {
            visuals.widgets.hovered.text_color()
        } else {
            visuals.widgets.inactive.text_color()
        };

        // One line, cut off with an ellipsis at the row's right edge: a long name must neither
        // spill out of the row nor widen the popup.
        let mut job = egui::text::LayoutJob::simple_singleline(
            label.to_owned(),
            egui::FontId::proportional(14.0),
            text_color,
        );
        job.wrap = egui::text::TextWrapping {
            max_width: (rect.width() - 8.0).max(0.0),
            max_rows: 1,
            break_anywhere: true,
            overflow_character: Some('…'),
        };
        let galley = ui.painter().layout_job(job);
        elided = galley.elided;
        let text_pos = rect.min + egui::vec2(4.0, (rect.height() - galley.size().y) / 2.0);
        ui.painter_at(rect).galley(text_pos, galley, text_color);
    }

    let clicked = response.clicked();
    // When the name was cut off, the full name is one hover away.
    if elided {
        response.on_hover_text(label);
    }
    clicked
}

/// Render a scrollable list of items inside a popup, ensuring full-width
/// clickable areas and proper ScrollArea sizing.
///
/// Returns the index of the clicked item, if any.
pub fn scrollable_list<'a>(
    ui: &mut Ui,
    max_height: f32,
    items: impl Iterator<Item = (bool, &'a str)>,
) -> Option<usize> {
    let mut clicked_index = None;

    // Force the ScrollArea to use the full width set by the parent
    let width = ui.available_width();

    // egui's default ScrollArea id is the same for every area in a ui, so two lists in one popup
    // (e.g. "Bundled" and "TONE3000") would clash. `next_auto_id` is unique per position.
    egui::ScrollArea::vertical()
        .id_salt(ui.next_auto_id())
        .max_height(max_height)
        .show(ui, |ui| {
            ui.set_min_width(width);
            for (i, (selected, label)) in items.enumerate() {
                if list_item(ui, selected, label) {
                    clicked_index = Some(i);
                }
            }
        });

    clicked_index
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text shapes (and whether each was cut with an ellipsis) painted for a frame.
    fn text_shapes_for(label: &str, width: f32) -> Vec<(String, bool, f32)> {
        let ctx = egui::Context::default();
        let label = label.to_string();
        let out = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(600.0, 300.0))),
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    // A row of exactly `width`, like a list in a fixed-width popup.
                    let area = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(width, 40.0));
                    ui.scope_builder(egui::UiBuilder::new().max_rect(area), |ui| {
                        list_item(ui, false, &label);
                    });
                });
            },
        );
        out.shapes
            .iter()
            .filter_map(|cs| match &cs.shape {
                egui::epaint::Shape::Text(t) => Some((t.galley.text().to_string(), t.galley.elided, t.galley.size().x)),
                _ => None,
            })
            .collect()
    }

    /// A long amp name must be cut off inside its row, not spill out of the popup.
    #[test]
    fn long_names_are_cut_with_an_ellipsis_inside_the_row() {
        let long = "Marshall Silver Jubilee 2555 1987 - Drive";
        let shapes = text_shapes_for(long, 200.0);
        let (text, elided, width) = shapes.iter().find(|(t, ..)| t.contains("Marshall")).expect("name painted");
        // (`galley.text()` is the original string; `elided` says the painted line was cut.)
        assert!(*elided, "long name should be elided: {text:?}");
        assert!(*width <= 200.0, "text is {width}px wide in a 200px row");
    }

    #[test]
    fn short_names_are_left_alone() {
        let shapes = text_shapes_for("Plexi", 200.0);
        let (text, elided, _) = shapes.iter().find(|(t, ..)| t.contains("Plexi")).expect("name painted");
        assert!(!*elided);
        assert_eq!(text, "Plexi");
    }
}
