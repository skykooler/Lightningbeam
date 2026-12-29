//! The mobile top bar: the project filename on the left, and on the right undo, redo, ⌕ (command
//! palette) and ⋯ (overflow commands). The last two open a modal sheet whose items dispatch `MenuAction`s (which
//! `main.rs::handle_menu_action` already implements). Per the wireframe these are the
//! "commands/destinations", as opposed to the omnibutton's "tools/objects".

use eframe::egui;

use super::{icons, MobileState, Palette};
use crate::menu::{MenuAction, MenuDef, MenuItemDef};
use crate::RenderContext;

const BTN: f32 = 40.0;
/// Undo, redo, search and overflow
const BUTTONS: f32 = 4.0;

/// Curated overflow (⋯) commands.
fn overflow_items() -> [(&'static str, MenuAction); 7] {
    [
        ("Save", MenuAction::Save),
        ("Save As…", MenuAction::SaveAs),
        ("Open File…", MenuAction::OpenFile),
        ("New file…", MenuAction::NewFile),
        ("Import…", MenuAction::Import),
        ("Export…", MenuAction::Export),
        ("Preferences", MenuAction::Preferences),
    ]
}

/// Flatten the whole menu tree into (path-label, action) for the command palette.
fn flatten(defs: &'static [MenuDef], prefix: &str, out: &mut Vec<(String, MenuAction)>) {
    for d in defs {
        match d {
            MenuDef::Item(item) => out.push((format!("{prefix}{}", item.label), item.action)),
            MenuDef::Submenu { label, children } => {
                flatten(children, &format!("{prefix}{label} › "), out);
            }
            MenuDef::Separator => {}
        }
    }
}

fn all_commands() -> Vec<(String, MenuAction)> {
    let mut v = Vec::new();
    flatten(MenuItemDef::menu_structure(), "", &mut v);
    // Same rule as the desktop menu: only offered while the project has TONE3000 models.
    if !crate::t3k::project_has_tone3000_models() {
        v.retain(|(_, action)| *action != MenuAction::SaveCopyWithoutTone3000);
    }
    v
}

pub fn render(
    ui: &mut egui::Ui,
    bar: egui::Rect,
    full: egui::Rect,
    rc: &mut RenderContext,
    state: &mut MobileState,
    pal: &Palette,
) {
    ui.painter().rect_filled(bar, 0.0, super::chrome_fill(ui.ctx(), pal));
    ui.painter().hline(bar.x_range(), bar.bottom(), egui::Stroke::new(1.0, pal.line));

    // Filename (or app name when unsaved).
    let name = rc
        .shared
        .container_path
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Lightningbeam".to_string());
    let name_left = bar.left() + 14.0;
    let galley = elided_name(ui, name, bar.right() - BUTTONS * BTN - name_left, pal);
    ui.painter().galley(egui::pos2(name_left, bar.center().y - galley.rect.height() / 2.0), galley, pal.text);

    let size = egui::vec2(BTN, bar.height());
    render_buttons(ui, egui::pos2(bar.right() - BUTTONS * BTN, bar.top()), size, full, rc, state, pal);
}

/// Undo, redo, ⌕ (palette) and ⋯ (overflow) in a row from `left_top`, and what the last two open
fn render_buttons(
    ui: &mut egui::Ui,
    left_top: egui::Pos2,
    size: egui::Vec2,
    full: egui::Rect,
    rc: &mut RenderContext,
    state: &mut MobileState,
    pal: &Palette,
) {
    let can_undo = rc.shared.can_undo();
    let can_redo = rc.shared.can_redo();
    let button = |i: usize, id: &str, icon: &str, enabled: bool, active: bool| {
        let rect = egui::Rect::from_min_size(left_top + egui::vec2(i as f32 * size.x, 0.0), size);
        let resp = ui.interact(rect, ui.id().with(("mobile_topbar", id)), egui::Sense::click());
        let color = match (enabled, active || resp.hovered()) {
            (false, _) => pal.text_dim.gamma_multiply(0.35),
            (true, true) => pal.text,
            (true, false) => pal.text_dim,
        };
        ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, icon, icons::font(17.0), color);
        enabled && resp.clicked()
    };
    let undo = button(0, "undo", icons::UNDO_2, can_undo, false);
    let redo = button(1, "redo", icons::REDO_2, can_redo, false);
    let palette = button(2, "search", icons::SEARCH, true, state.palette_open);
    let overflow = button(3, "overflow", icons::ELLIPSIS, true, state.overflow_open);

    if undo {
        rc.shared.pending_menu_actions.push(MenuAction::Undo);
    }
    if redo {
        rc.shared.pending_menu_actions.push(MenuAction::Redo);
    }
    if palette {
        state.palette_open = !state.palette_open;
        state.overflow_open = false;
        state.palette_query.clear();
    }
    if overflow {
        state.overflow_open = !state.overflow_open;
        state.palette_open = false;
    }

    if state.overflow_open {
        render_overflow(ui, full, rc, state, pal);
    } else if state.palette_open {
        render_palette(ui, full, rc, state, pal);
    }
}

/// Landscape: the app bar folded into the middle of the top pane header — filename + buttons as a
/// centered cluster (the pane's own grip/label sits to the left, its buttons to the right). No bar
/// background or divider line; the header already drew them. `right` is where a sheet covers the header,
/// if one does.
pub fn render_inline(
    ui: &mut egui::Ui,
    header: egui::Rect,
    right: f32,
    full: egui::Rect,
    rc: &mut RenderContext,
    state: &mut MobileState,
    pal: &Palette,
) {
    let name = rc
        .shared
        .container_path
        .as_ref()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Lightningbeam".to_string());
    let btn = header.height().min(BTN);
    let gap = 6.0;
    // Reserve gutters so the cluster never overlaps the pane header's own grip/label (left) or its
    // fullscreen / node-toggle buttons (right).
    let left_gutter = 150.0;
    let right_gutter = 2.0 * BTN + 16.0;
    let span_left = header.left() + left_gutter;
    let span_right = (header.right() - right_gutter).min(right - 8.0).max(span_left);
    let span_w = span_right - span_left;

    // Filename elided to fit whatever's left after the buttons.
    let max_name_w = (span_w - gap - BUTTONS * btn).max(0.0);
    let galley = elided_name(ui, name, max_name_w, pal);
    let name_w = galley.rect.width();
    let name_h = galley.rect.height();
    let cluster_w = name_w + gap + BUTTONS * btn;
    // Center within the reserved span, then clamp so the right edge stays inside it.
    let x0 = (span_left + (span_w - cluster_w) / 2.0).clamp(span_left, (span_right - cluster_w).max(span_left));
    let cy = header.center().y;
    let bt = header.top() + (header.height() - btn) / 2.0;

    ui.painter().galley(egui::pos2(x0, cy - name_h / 2.0), galley, pal.text);

    render_buttons(ui, egui::pos2(x0 + name_w + gap, bt), egui::Vec2::splat(btn), full, rc, state, pal);
}

/// The file name on one line, shortened to fit `max_width`
fn elided_name(ui: &egui::Ui, name: String, max_width: f32, pal: &Palette) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(name, egui::FontId::proportional(14.0), pal.text);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_width);
    ui.painter().layout_job(job)
}

/// Common modal scrim + panel. Returns (backdrop-tapped, panel inner rect). Over a wallpaper
/// (Sailfish), the panel is a page filling the screen on the wallpaper instead, as a native one
/// is: `title` at the top right in the highlight colour, and the glowing dot at the top left that
/// goes back (here, closes it) in place of the backdrop.
fn open_panel(ui: &mut egui::Ui, full: egui::Rect, id: &str, title: &str, pal: &Palette) -> (bool, egui::Rect) {
    if super::has_wallpaper(ui.ctx()) {
        // Taps anywhere else mustn't reach what's underneath. Swiping right goes back, as on a
        // native page: the page follows the finger, showing the app underneath, and goes once
        // it's past a quarter of the screen. (The pointer's position is gone by the time a finger
        // lifts, so the swipe is added up as it goes.)
        let page = ui.interact(full, ui.id().with(("mobile_topbar_page", id)), egui::Sense::click_and_drag());
        let swipe_id = ui.id().with(("mobile_topbar_swipe", id));
        let mut swipe: egui::Vec2 = ui.ctx().data(|d| d.get_temp(swipe_id)).unwrap_or_default();
        if page.drag_started() {
            swipe = egui::Vec2::ZERO;
        }
        if page.dragged() || page.drag_stopped() {
            swipe += page.drag_delta();
        }
        let horizontal = swipe.x > 2.0 * swipe.y.abs();
        let swiped = page.drag_stopped() && horizontal && swipe.x > full.width() * 0.25;
        // On the frame a swipe ends the page is still drawn, where the finger left it
        let offset = if (page.dragged() && horizontal) || swiped { swipe.x.max(0.0) } else { 0.0 };
        ui.ctx().data_mut(|d| d.insert_temp(swipe_id, if page.dragged() { swipe } else { egui::Vec2::ZERO }));
        let full = full.translate(egui::vec2(offset, 0.0));
        super::paint_wallpaper(ui.painter(), full);
        const HEADER_H: f32 = 52.0;
        ui.painter().text(
            egui::pos2(full.right() - 16.0, full.top() + HEADER_H / 2.0),
            egui::Align2::RIGHT_CENTER,
            title,
            egui::FontId::proportional(20.0),
            pal.accent,
        );
        // The back dot sits half off the left edge, glowing
        let back = egui::Rect::from_min_size(full.min, egui::vec2(56.0, HEADER_H));
        let resp = ui.interact(back, ui.id().with(("mobile_topbar_back", id)), egui::Sense::click());
        let dot = egui::pos2(full.left() + 2.0, back.center().y);
        for (radius, alpha) in [(9.0, 0.12), (6.5, 0.25), (4.5, 0.5), (3.0, 1.0)] {
            ui.painter().circle_filled(dot, radius, pal.text.gamma_multiply(alpha));
        }
        let panel = egui::Rect::from_min_max(egui::pos2(full.left() + 8.0, back.bottom() + 4.0), egui::pos2(full.right() - 8.0, full.bottom() - 8.0));
        return (resp.clicked() || swiped, panel);
    }
    let scrim = ui.interact(full, ui.id().with(("mobile_topbar_scrim", id)), egui::Sense::click_and_drag());
    ui.painter().rect_filled(full, 0.0, pal.scrim);
    let panel = egui::Rect::from_min_max(
        egui::pos2(full.left() + 16.0, full.top() + 44.0),
        egui::pos2(full.right() - 16.0, full.bottom() - 60.0),
    );
    ui.painter().rect_filled(panel, 14.0, pal.surface);
    ui.painter().rect_stroke(panel, 14.0, egui::Stroke::new(1.0, pal.line), egui::StrokeKind::Inside);
    (scrim.clicked(), panel)
}

fn command_button(ui: &mut egui::Ui, r: egui::Rect, label: &str, key: (&str, usize), pal: &Palette) -> bool {
    let resp = ui.interact(r, ui.id().with(("mobile_cmd", key.0, key.1)), egui::Sense::click());
    if super::has_wallpaper(ui.ctx()) {
        // On the wallpaper, as a native list: larger text, no dividers, and only the row under a
        // finger that's down tinted (hover stays put on a touchscreen once the finger lifts), until
        // the finger has moved enough to be swiping
        const SWIPE_FROM: f32 = 12.0;
        let moved = ui.input(|i| match (i.pointer.press_origin(), i.pointer.latest_pos()) {
            (Some(from), Some(to)) => from.distance(to),
            _ => 0.0,
        });
        if resp.is_pointer_button_down_on() && moved < SWIPE_FROM {
            ui.painter().rect_filled(r, 8.0, pal.accent.gamma_multiply(0.25));
        }
        ui.painter().text(
            egui::pos2(r.left() + 16.0, r.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(17.0),
            pal.text,
        );
        return resp.clicked();
    }
    ui.painter().rect_filled(r, 8.0, if resp.hovered() { pal.surface_alt } else { pal.surface });
    ui.painter().hline(r.x_range(), r.bottom(), egui::Stroke::new(1.0, pal.line));
    ui.painter().text(
        egui::pos2(r.left() + 14.0, r.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.0),
        pal.text,
    );
    resp.clicked()
}

fn render_overflow(ui: &mut egui::Ui, full: egui::Rect, rc: &mut RenderContext, state: &mut MobileState, pal: &Palette) {
    let (backdrop, panel) = open_panel(ui, full, "overflow", "Menu", pal);
    let mut close = backdrop;
    let items = overflow_items();
    // Native list rows are roomier
    let row_h = if super::has_wallpaper(ui.ctx()) { 52.0 } else { 44.0 };
    let inner = panel.shrink(8.0);
    for (i, (label, action)) in items.iter().enumerate() {
        let r = egui::Rect::from_min_size(
            egui::pos2(inner.left(), inner.top() + i as f32 * row_h),
            egui::vec2(inner.width(), row_h),
        );
        if r.bottom() > inner.bottom() {
            break;
        }
        if command_button(ui, r, label, ("of", i), pal) {
            rc.shared.pending_menu_actions.push(*action);
            close = true;
        }
    }
    if close {
        state.overflow_open = false;
    }
}

fn render_palette(ui: &mut egui::Ui, full: egui::Rect, rc: &mut RenderContext, state: &mut MobileState, pal: &Palette) {
    let (backdrop, panel) = open_panel(ui, full, "palette", "Commands", pal);
    let mut close = backdrop;
    let inner = panel.shrink(8.0);

    // Search field (real egui widget).
    let field = egui::Rect::from_min_size(inner.min, egui::vec2(inner.width(), 30.0));
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(field).layout(egui::Layout::left_to_right(egui::Align::Center)));
    let te = child.add(
        egui::TextEdit::singleline(&mut state.palette_query)
            .hint_text("Search commands…")
            .desired_width(inner.width()),
    );
    // Focus the field only when it isn't already focused — re-requesting every frame would stomp
    // focus and prevent anything else in the panel from taking it.
    if !te.has_focus() {
        te.request_focus();
    }

    // Filtered list.
    let q = state.palette_query.to_lowercase();
    let cmds = all_commands();
    let row_h = if super::has_wallpaper(ui.ctx()) { 48.0 } else { 38.0 };
    let list_top = inner.top() + 38.0;
    let mut y = list_top;
    for (i, (label, action)) in cmds.iter().enumerate() {
        if !q.is_empty() && !label.to_lowercase().contains(&q) {
            continue;
        }
        let r = egui::Rect::from_min_size(egui::pos2(inner.left(), y), egui::vec2(inner.width(), row_h));
        if r.bottom() > inner.bottom() {
            break;
        }
        if command_button(ui, r, label, ("pal", i), pal) {
            rc.shared.pending_menu_actions.push(*action);
            close = true;
        }
        y += row_h;
    }
    if close {
        state.palette_open = false;
    }
}
