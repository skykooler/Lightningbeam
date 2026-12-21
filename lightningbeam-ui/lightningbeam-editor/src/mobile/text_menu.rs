//! Cut, Copy, Paste and Select All for text fields on touchscreens, which have no keyboard
//! shortcuts for them. The menu opens on a long press in the field being edited, or when a finger
//! selects text in it, by dragging or with a double tap. It stays open after Select All, as a long
//! press would move the cursor and lose the selection.
//!
//! The chosen command goes to the field as the same event a keyboard shortcut makes, on the next
//! frame, so text fields need nothing special to support it.

use eframe::egui::{self, text_edit::TextEditState, Id, Pos2, Rect};
use std::sync::{Arc, Mutex};

/// Text being read from the clipboard for a field, and the field. `None` inside until it's read.
type IncomingPaste = (Id, Arc<Mutex<Option<Option<String>>>>);

#[derive(Clone, Default)]
struct TextMenu {
    /// The field the menu is for, and where to show it; `None` while closed
    open: Option<(Id, Pos2)>,
    /// Where the menu was drawn last frame, to tell presses on it from presses elsewhere
    rect: Option<Rect>,
    /// Events for the field, given to it at the start of the next frame
    pending: Vec<egui::Event>,
    /// How egui dropped focus before the menu opened
    surrender_focus_on: Option<egui::SurrenderFocusOn>,
    /// Text on its way to a field after Paste
    incoming: Option<IncomingPaste>,
}

fn state_id() -> Id {
    Id::new("lightningbeam_text_menu")
}

/// Whether a text field is being edited, so that copy and paste are for its text and not for the
/// document's selection
pub fn text_field_focused(ctx: &egui::Context) -> bool {
    ctx.memory(|m| m.focused()).is_some_and(|id| TextEditState::load(ctx, id).is_some())
}

/// Call once per frame, before any panes are drawn.
pub fn show(ctx: &egui::Context) {
    let mut menu: TextMenu = ctx.data(|d| d.get_temp(state_id())).unwrap_or_default();

    // Drop focus on presses elsewhere again once the menu has closed. Not in the frame it closes,
    // because the click that chose a command is still being handled then.
    if menu.open.is_none() {
        if let Some(previous) = menu.surrender_focus_on.take() {
            ctx.options_mut(|o| o.input_options.surrender_focus_on = previous);
        }
    }

    // Paste once the clipboard has been read
    if let Some((field, result)) = menu.incoming.clone() {
        let read = result.lock().unwrap().take();
        if let Some(text) = read {
            menu.incoming = None;
            if let Some(text) = text {
                ctx.memory_mut(|m| m.request_focus(field));
                menu.pending.push(egui::Event::Paste(text));
            }
        }
    }

    // Give the field what was chosen last frame
    if !menu.pending.is_empty() {
        let events = std::mem::take(&mut menu.pending);
        ctx.input_mut(|i| i.events.extend(events));
    }

    let focused = ctx.memory(|m| m.focused()).filter(|&id| TextEditState::load(ctx, id).is_some());

    // Open on a long press, or when a finger finishes selecting text
    if let Some(id) = focused {
        if let Some(response) = ctx.read_response(id) {
            let selected = has_selection(ctx, id);
            let by_touch = ctx.input(|i| i.any_touches()) || ctx.data(|d| d.get_temp::<bool>(state_id().with("touch"))).unwrap_or(false);
            let selected_by_finger = by_touch && selected && (response.drag_stopped() || response.double_clicked());
            if response.long_touched() || selected_by_finger {
                let at = response.interact_pointer_pos().or_else(|| ctx.input(|i| i.pointer.latest_pos())).unwrap_or(response.rect.center_top());
                open(ctx, &mut menu, id, at);
            }
        }
    }
    // Whether the latest pointer came from a finger, which a drag that has just ended no longer shows
    if ctx.input(|i| i.any_touches()) {
        ctx.data_mut(|d| d.insert_temp(state_id().with("touch"), true));
    } else if ctx.input(|i| i.pointer.any_pressed()) {
        ctx.data_mut(|d| d.insert_temp(state_id().with("touch"), false));
    }

    if let Some((field, at)) = menu.open {
        // Close when another widget takes focus, or a press lands outside the menu. The field keeps
        // focus while the menu is open, so drop it here for presses outside the field too.
        let press = ctx.input(|i| if i.pointer.any_pressed() { i.pointer.interact_pos() } else { None });
        let field_rect = ctx.read_response(field).map(|r| r.rect);
        let other_focused = focused.is_some_and(|id| id != field) || ctx.memory(|m| m.focused()).is_some_and(|id| id != field);
        let outside = press.is_some_and(|p| !menu.rect.is_some_and(|r| r.contains(p)));
        if other_focused || outside {
            if let Some(p) = press.filter(|_| outside) {
                if !field_rect.is_some_and(|r| r.contains(p)) {
                    ctx.memory_mut(|m| m.surrender_focus(field));
                }
            }
            close(&mut menu);
        } else {
            let mut chosen = None;
            let mut stay_open = false;
            let mut paste_requested = false;
            let selected = has_selection(ctx, field);
            let area = egui::Area::new(state_id().with("area"))
                .order(egui::Order::Foreground)
                .pivot(egui::Align2::CENTER_BOTTOM)
                .fixed_pos(position(ctx, at))
                .constrain(true)
                .show(ctx, |ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                        ui.horizontal(|ui| {
                            if selected && ui.button("Cut").clicked() {
                                chosen = Some(egui::Event::Cut);
                            }
                            if selected && ui.button("Copy").clicked() {
                                chosen = Some(egui::Event::Copy);
                            }
                            if crate::system::clipboard_has_text() && ui.button("Paste").clicked() {
                                let result = Arc::new(Mutex::new(None));
                                let to = result.clone();
                                crate::system::read_clipboard_text(move |text| *to.lock().unwrap() = Some(text));
                                menu.incoming = Some((field, result));
                                paste_requested = true;
                            }
                            if ui.button("Select All").clicked() {
                                stay_open = true;
                                chosen = Some(egui::Event::Key {
                                    key: egui::Key::A,
                                    physical_key: None,
                                    pressed: true,
                                    repeat: false,
                                    modifiers: egui::Modifiers::COMMAND,
                                });
                            }
                        });
                    });
                });
            menu.rect = Some(area.response.rect);
            if paste_requested {
                close(&mut menu);
            }
            if let Some(event) = chosen {
                ctx.memory_mut(|m| m.request_focus(field));
                menu.pending.push(event);
                if !stay_open {
                    close(&mut menu);
                }
            }
        }
    }

    ctx.data_mut(|d| d.insert_temp(state_id(), menu));
}

fn has_selection(ctx: &egui::Context, id: Id) -> bool {
    TextEditState::load(ctx, id).and_then(|s| s.cursor.char_range()).is_some_and(|r| !r.is_empty())
}

/// Above the finger, so it isn't hidden under it, or below if there's no room above
fn position(ctx: &egui::Context, at: Pos2) -> Pos2 {
    let gap = 44.0;
    if at.y - gap > ctx.content_rect().top() + 48.0 {
        Pos2::new(at.x, at.y - gap)
    } else {
        Pos2::new(at.x, at.y + gap + 48.0)
    }
}

fn open(ctx: &egui::Context, menu: &mut TextMenu, field: Id, at: Pos2) {
    menu.open = Some((field, at));
    menu.rect = None;
    // Tapping the menu must not take focus from the field, which would hide the keyboard
    if menu.surrender_focus_on.is_none() {
        ctx.options_mut(|o| {
            menu.surrender_focus_on = Some(o.input_options.surrender_focus_on);
            o.input_options.surrender_focus_on = egui::SurrenderFocusOn::Never;
        });
    }
}

fn close(menu: &mut TextMenu) {
    menu.open = None;
    menu.rect = None;
}
