//! Reusable UI widgets for the editor

mod canvas_scrollbars;
mod text_field;
pub mod color_swatch;
pub mod dropdown_list;

pub use canvas_scrollbars::{CanvasScrollbars, ScrollAxis};
pub use text_field::ImeTextField;
pub use dropdown_list::{list_item, scrollable_list};

use eframe::egui;

/// Ellipsize a string to fit within a maximum character count (moved here from the asset library
/// so other panes can share it). Counts characters, not bytes, so non-ASCII text is never split.
pub fn ellipsize(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let truncated: String = s.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{}...", truncated)
    }
}

/// True if the pointer (hovering, or where the current press began) is over a window, popup or
/// other layer drawn above `ui`'s layer.
///
/// Panes that read raw pointer state (`ui.input(|i| i.pointer...)`) instead of using
/// `ui.interact` can't see that something is on top of them, so clicks would reach them through
/// windows. Call this first and treat `true` like "no input".
///
/// Locking: `input()` holds the egui context lock for its whole closure, and `layer_id_at` takes
/// that lock again, so calling it *inside* the closure deadlocks. The positions are therefore
/// collected first and queried afterwards. Keep it that way.
pub fn pointer_over_other_layer(ui: &egui::Ui) -> bool {
    let positions: Vec<egui::Pos2> =
        ui.input(|i| i.pointer.hover_pos().into_iter().chain(i.pointer.press_origin()).collect());
    let ctx = ui.ctx();
    let own_layer = ui.layer_id();
    positions.into_iter().any(|p| ctx.layer_id_at(p).is_some_and(|l| l != own_layer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ellipsize_counts_characters_and_marks_the_cut() {
        assert_eq!(ellipsize("short", 28), "short");
        assert_eq!(ellipsize("exactly ten", 11), "exactly ten");
        let long = "Marshall Silver Jubilee 2555 1987 - Drive";
        let cut = ellipsize(long, 28);
        assert_eq!(cut.chars().count(), 28);
        assert!(cut.ends_with("...") && long.starts_with(&cut[..cut.len() - 3]));
        // Multi-byte characters are never split.
        assert_eq!(ellipsize("ÄÖÜÄÖÜÄÖÜ", 6), "ÄÖÜ...");
    }

    const SCREEN: egui::Vec2 = egui::vec2(800.0, 600.0);

    /// One frame laid out like the real app: a pane drawn in the central panel (running `pane`),
    /// then, if `with_window`, a window shown after it — so the pane only ever sees the window
    /// through egui's "visible last frame" state, exactly as the piano does.
    fn frame(ctx: &egui::Context, pointer: Option<egui::Pos2>, with_window: bool, pane: &mut dyn FnMut(&mut egui::Ui)) {
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            ..Default::default()
        };
        if let Some(p) = pointer {
            input.events.push(egui::Event::PointerMoved(p));
        }
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| pane(ui));
            if with_window {
                egui::Window::new("w").fixed_pos(egui::pos2(200.0, 100.0)).fixed_size([300.0, 200.0]).show(ctx, |ui| {
                    ui.label("hi");
                });
            }
        });
    }

    /// Regression: this helper once called `layer_id_at` inside `ui.input(...)`, which deadlocks
    /// in egui (the call needs a lock `input` already holds; in debug builds egui panics after
    /// 10 s), and hit the first time the piano drew. It must complete promptly with a pointer
    /// present, and report windows correctly.
    #[test]
    fn pointer_over_other_layer_does_not_deadlock_and_sees_windows() {
        // The window below sizes itself to its label (about 200,100 to 279,163), so probe inside that.
        let over_window = egui::pos2(230.0, 130.0);
        let elsewhere = egui::pos2(20.0, 560.0);
        let mut covered = true;

        // No window anywhere: never covered, with the pointer present so the query really runs.
        let ctx = egui::Context::default();
        for _ in 0..3 {
            frame(&ctx, Some(over_window), false, &mut |ui| covered = pointer_over_other_layer(ui));
        }
        assert!(!covered);

        // With a window open over the pointer (let it settle for a few frames).
        let ctx = egui::Context::default();
        for _ in 0..4 {
            frame(&ctx, Some(over_window), true, &mut |ui| covered = pointer_over_other_layer(ui));
        }
        assert!(covered, "pointer over the window must count as covered");

        // Pointer far from the window: not covered, even though the window is open.
        for _ in 0..2 {
            frame(&ctx, Some(elsewhere), true, &mut |ui| covered = pointer_over_other_layer(ui));
        }
        assert!(!covered);

        // No pointer at all: nothing to be covered.
        let ctx = egui::Context::default();
        for _ in 0..3 {
            frame(&ctx, None, true, &mut |ui| covered = pointer_over_other_layer(ui));
        }
        assert!(!covered);
    }
}
