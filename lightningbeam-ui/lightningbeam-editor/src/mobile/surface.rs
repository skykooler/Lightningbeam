//! Full-bleed hero surface rendering: maps a mobile surface to an existing pane and renders
//! its content into a rect with no header/divider chrome. This is the de-chromed core of
//! `render_pane` (main.rs) — see the get-or-create + `render_content` pattern there.

use eframe::egui;
use lightningbeam_core::pane::PaneType;

use crate::panes::{NodePath, PaneInstance, PaneRenderer};
use crate::RenderContext;

/// Render `pane_type` full-bleed into `rect`, reusing (or creating) the cached pane instance
/// keyed by `path`. The pane clips its own drawing to `rect`, so no extra clipping is needed.
pub fn render_surface_fullbleed(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    path: &NodePath,
    pane_type: PaneType,
    rc: &mut RenderContext,
) {
    instance(path, pane_type, rc.pane_instances).render_content(ui, rect, path, &mut rc.shared);
}

/// The pane instance for a slot, created if there's none or its type changed
pub fn instance<'a>(
    path: &NodePath,
    pane_type: PaneType,
    instances: &'a mut std::collections::HashMap<NodePath, PaneInstance>,
) -> &'a mut PaneInstance {
    let instance = instances.entry(path.clone()).or_insert_with(|| PaneInstance::new(pane_type));
    if instance.pane_type() != pane_type {
        *instance = PaneInstance::new(pane_type);
    }
    instance
}
