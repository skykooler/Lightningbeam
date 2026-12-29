/// Virtual Piano Pane - On-screen piano keyboard for live MIDI input
///
/// Provides a clickable/draggable piano keyboard that sends MIDI note events
/// to the currently active MIDI track via daw-backend.

use super::{NodePath, PaneRenderer, SharedPaneState};
use eframe::egui;
use std::collections::{HashMap, HashSet};

/// Where the keys are, for finding the one under a finger
struct KeyGeometry {
    rect: egui::Rect,
    visible_start: u8,
    visible_end: u8,
    white_key_width: f32,
    offset_x: f32,
    black_key_width: f32,
    black_key_height: f32,
}

impl KeyGeometry {
    /// The key at `pos` and its rectangle. Black keys are on top.
    fn key_at(&self, pos: egui::Pos2) -> Option<(u8, egui::Rect)> {
        if !self.rect.contains(pos) {
            return None;
        }
        let mut white_keys_before = 0.0;
        let mut white = None;
        for note in self.visible_start..=self.visible_end {
            let left = self.rect.min.x + self.offset_x + white_keys_before * self.white_key_width;
            if VirtualPianoPane::is_black_key(note) {
                let key = egui::Rect::from_min_size(
                    egui::pos2(left - self.black_key_width / 2.0, self.rect.min.y),
                    egui::vec2(self.black_key_width, self.black_key_height),
                );
                if key.contains(pos) {
                    return Some((note, key));
                }
            } else {
                let key = egui::Rect::from_min_size(
                    egui::pos2(left, self.rect.min.y),
                    egui::vec2(self.white_key_width, self.rect.height()),
                );
                if white.is_none() && key.contains(pos) {
                    white = Some((note, key));
                }
                white_keys_before += 1.0;
            }
        }
        white
    }
}

/// Virtual piano pane state
pub struct VirtualPianoPane {
    /// White key aspect ratio (height:width) - matches JS version
    white_key_aspect_ratio: f32,
    /// Black key width ratio relative to white keys
    black_key_width_ratio: f32,
    /// Black key height ratio relative to white keys
    black_key_height_ratio: f32,
    /// Currently pressed notes (for visual feedback)
    pressed_notes: HashSet<u8>,
    /// Note being held by mouse drag (to prevent retriggering)
    dragging_note: Option<u8>,
    /// Notes from a press and release in the same frame, and when to stop them, so that they're heard
    tapped_notes: Vec<(u8, f64)>,
    /// The note each finger on the keys is playing, by touch ID
    touch_notes: HashMap<u64, u8>,
    /// The key under each of those fingers, if the octave was changed since: the old note plays on until
    /// the finger moves to another key
    touch_keys: HashMap<u64, u8>,
    /// Fingers on the screen, anywhere, by touch ID. While there are any, the keys follow each finger rather than
    /// the one pointer egui makes from them; a mouse or trackpad works as usual the rest of the time.
    fingers_down: HashSet<u64>,
    /// Octave offset for keyboard mapping (default: 0 = C4)
    octave_offset: i8,
    /// Tracks which computer keys are held and which MIDI notes they're playing
    active_key_presses: HashMap<String, u8>,
    /// Current velocity for keyboard input (adjustable with C/V keys)
    keyboard_velocity: u8,
    /// Base keyboard mapping (key string -> MIDI note, before octave offset)
    keyboard_map: HashMap<String, u8>,
    /// Reverse mapping for displaying labels (MIDI note -> key label)
    note_to_key_map: HashMap<u8, String>,
    /// Sustain pedal state (Tab key toggles)
    sustain_active: bool,
    /// Notes being held by sustain pedal (not by active key/mouse press)
    sustained_notes: HashSet<u8>,
    /// Externally-driven highlights (e.g. notes sounding during playback), colored like pressed keys.
    pub playback_notes: HashSet<u8>,
}

impl Default for VirtualPianoPane {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualPianoPane {
    pub fn new() -> Self {
        // Create keyboard mapping (C4-F5 range, MIDI notes 60-77)
        let mut keyboard_map = HashMap::new();
        keyboard_map.insert("a".to_string(), 60);  // C4
        keyboard_map.insert("w".to_string(), 61);  // C#4
        keyboard_map.insert("s".to_string(), 62);  // D4
        keyboard_map.insert("e".to_string(), 63);  // D#4
        keyboard_map.insert("d".to_string(), 64);  // E4
        keyboard_map.insert("f".to_string(), 65);  // F4
        keyboard_map.insert("t".to_string(), 66);  // F#4
        keyboard_map.insert("g".to_string(), 67);  // G4
        keyboard_map.insert("y".to_string(), 68);  // G#4
        keyboard_map.insert("h".to_string(), 69);  // A4
        keyboard_map.insert("u".to_string(), 70);  // A#4
        keyboard_map.insert("j".to_string(), 71);  // B4
        keyboard_map.insert("k".to_string(), 72);  // C5
        keyboard_map.insert("o".to_string(), 73);  // C#5
        keyboard_map.insert("l".to_string(), 74);  // D5
        keyboard_map.insert("p".to_string(), 75);  // D#5
        keyboard_map.insert(";".to_string(), 76);  // E5
        keyboard_map.insert("'".to_string(), 77);  // F5

        // Create reverse mapping for labels (note -> uppercase key)
        let mut note_to_key_map = HashMap::new();
        for (key, note) in &keyboard_map {
            note_to_key_map.insert(*note, key.to_uppercase());
        }

        Self {
            white_key_aspect_ratio: 6.0,
            black_key_width_ratio: 0.6,
            black_key_height_ratio: 0.62,
            pressed_notes: HashSet::new(),
            dragging_note: None,
            tapped_notes: Vec::new(),
            touch_notes: HashMap::new(),
            touch_keys: HashMap::new(),
            fingers_down: HashSet::new(),
            octave_offset: 0, // Center on C4 (MIDI note 60)
            active_key_presses: HashMap::new(),
            keyboard_velocity: 100, // Default MIDI velocity
            keyboard_map,
            note_to_key_map,
            sustain_active: false,
            sustained_notes: HashSet::new(),
            playback_notes: HashSet::new(),
        }
    }

    /// Check if a MIDI note is a black key
    fn is_black_key(note: u8) -> bool {
        matches!(note % 12, 1 | 3 | 6 | 8 | 10) // C#, D#, F#, G#, A#
    }

    /// Check if a MIDI note is a white key
    fn is_white_key(note: u8) -> bool {
        !Self::is_black_key(note)
    }

    /// Calculate visible note range and white key width based on pane dimensions
    /// Returns (visible_start_note, visible_end_note, white_key_width, offset_x)
    fn calculate_visible_range(&self, width: f32, height: f32) -> (u8, u8, f32, f32) {
        // Calculate white key width based on height to maintain aspect ratio
        let white_key_width = height / self.white_key_aspect_ratio;

        // Calculate how many white keys can fit in the pane
        let white_keys_fit = (width / white_key_width).ceil() as i32;

        // Keyboard-mapped range is C4 (60) to C5 (72), shifted by octave offset
        // This contains 8 white keys: C, D, E, F, G, A, B, C
        let keyboard_center = 60 + (self.octave_offset as i32 * 12); // C4 + octave shift
        let keyboard_white_keys = 8;

        if white_keys_fit <= keyboard_white_keys {
            // Not enough space to show all keyboard keys, just center what we have
            let visible_start_note = keyboard_center as u8;
            let visible_end_note = (keyboard_center + 12) as u8; // One octave up
            let total_white_key_width = keyboard_white_keys as f32 * white_key_width;
            let offset_x = (width - total_white_key_width) / 2.0;
            return (visible_start_note, visible_end_note, white_key_width, offset_x);
        }

        // Calculate how many extra white keys we have space for
        let extra_white_keys = white_keys_fit - keyboard_white_keys;
        let left_extra = extra_white_keys / 2;
        let right_extra = extra_white_keys - left_extra;

        // Extend left from keyboard center
        let mut start_note = keyboard_center;
        let mut white_count = 0;
        while white_count < left_extra && start_note > 0 {
            start_note -= 1;
            if Self::is_white_key(start_note as u8) {
                white_count += 1;
            }
        }

        // Extend right from keyboard end (C5 = 72)
        let mut end_note = keyboard_center + 12; // C5
        white_count = 0;
        while white_count < right_extra && end_note < 127 {
            end_note += 1;
            if Self::is_white_key(end_note as u8) {
                white_count += 1;
            }
        }

        // No offset - keys start from left edge and fill to the right
        (start_note as u8, end_note as u8, white_key_width, 0.0)
    }

    /// Render keys visually without any input handling (used when a modal is active)
    fn render_keyboard_visual_only(
        &self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        shared: &SharedPaneState,
        visible_start: u8,
        visible_end: u8,
        white_key_width: f32,
        offset_x: f32,
        white_key_height: f32,
        black_key_width: f32,
        black_key_height: f32,
    ) {
        // Draw white keys
        let mut white_pos = 0f32;
        for note in visible_start..=visible_end {
            if !Self::is_white_key(note) {
                continue;
            }
            let x = rect.min.x + offset_x + (white_pos * white_key_width);
            let key_rect = egui::Rect::from_min_size(
                egui::pos2(x, rect.min.y),
                egui::vec2(white_key_width - 1.0, white_key_height),
            );
            let color = if self.pressed_notes.contains(&note) || self.playback_notes.contains(&note) {
                shared.theme.bg_color(&[".piano-white-key", ".pressed"], ui.ctx(), egui::Color32::from_rgb(100, 150, 255))
            } else {
                shared.theme.bg_color(&[".piano-white-key"], ui.ctx(), egui::Color32::WHITE)
            };
            ui.painter().rect_filled(key_rect, 2.0, color);
            let border = shared.theme.border_color(&[".piano-white-key"], ui.ctx(), egui::Color32::BLACK);
            ui.painter().rect_stroke(
                key_rect,
                2.0,
                egui::Stroke::new(1.0, border),
                egui::StrokeKind::Middle,
            );
            white_pos += 1.0;
        }

        // Draw black keys
        for note in visible_start..=visible_end {
            if !Self::is_black_key(note) {
                continue;
            }
            let mut white_keys_before = 0;
            for n in visible_start..note {
                if Self::is_white_key(n) {
                    white_keys_before += 1;
                }
            }
            let x = rect.min.x + offset_x + (white_keys_before as f32 * white_key_width) - (black_key_width / 2.0);
            let key_rect = egui::Rect::from_min_size(
                egui::pos2(x, rect.min.y),
                egui::vec2(black_key_width, black_key_height),
            );
            let color = if self.pressed_notes.contains(&note) || self.playback_notes.contains(&note) {
                shared.theme.bg_color(&[".piano-black-key", ".pressed"], ui.ctx(), egui::Color32::from_rgb(50, 100, 200))
            } else {
                shared.theme.bg_color(&[".piano-black-key"], ui.ctx(), egui::Color32::BLACK)
            };
            ui.painter().rect_filled(key_rect, 2.0, color);
        }
    }

    /// Render the piano keyboard
    fn render_keyboard(&mut self, ui: &mut egui::Ui, rect: egui::Rect, shared: &mut SharedPaneState) {
        // Calculate visible range and key dimensions based on pane size. On mobile use the shared
        // width-driven layout (so the portrait Piano Roll's columns line up with these keys).
        let (visible_start, visible_end, white_key_width, offset_x) = if shared.is_mobile {
            let layout = super::keyboard_layout::KeyboardLayout::from_width(
                rect.min.x, rect.width(), self.octave_offset, *shared.keyboard_pan_x,
            );
            let vs = layout.first_visible_white();
            (vs, layout.last_visible_note(), layout.white_key_width, layout.note_x(vs) - rect.min.x)
        } else {
            self.calculate_visible_range(rect.width(), rect.height())
        };

        let white_key_height = rect.height();
        let black_key_width = white_key_width * self.black_key_width_ratio;
        let black_key_height = white_key_height * self.black_key_height_ratio;

        let now = ui.input(|i| i.time);
        let (ended, pending): (Vec<_>, Vec<_>) = self.tapped_notes.drain(..).partition(|&(_, until)| now >= until);
        self.tapped_notes = pending;
        for (note, _) in ended {
            self.release_note(note, shared);
        }

        // If a modal dialog is open, don't process mouse input — just render keys visually.
        // We read raw input (ui.input) which bypasses egui's modal blocking, so we must check manually.
        let modal_active = ui.ctx().memory(|m| m.top_modal_layer().is_some());
        // This pane reads raw pointer state, so egui can't stop clicks reaching it through a window
        // or popup drawn on top (e.g. the TONE3000 browser). Treat a pointer over any other layer
        // like a modal: no notes, keys drawn only.
        let pointer_covered = crate::widgets::pointer_over_other_layer(ui);
        if modal_active || pointer_covered {
            // Release any held notes so they don't get stuck
            if self.dragging_note.is_some() {
                if let Some(note) = self.dragging_note.take() {
                    self.send_note_off(note, shared);
                }
            }
            self.touch_keys.clear();
            for (_, note) in std::mem::take(&mut self.touch_notes) {
                self.release_note(note, shared);
            }
            self.render_keyboard_visual_only(ui, rect, shared, visible_start, visible_end, white_key_width, offset_x, white_key_height, black_key_width, black_key_height);
            return;
        }

        // Tell egui the whole keyboard takes touches, even in frames that only draw the keys, so it
        // can tell whether something else is on top of the keys where a finger lands
        let keyboard_id = ui.id().with("keyboard");
        ui.interact(rect, keyboard_id, egui::Sense::click_and_drag());

        let geometry = KeyGeometry {
            rect, visible_start, visible_end, white_key_width, offset_x, black_key_width, black_key_height,
        };
        let touches: Vec<(egui::TouchId, egui::TouchPhase, egui::Pos2)> = ui.input(|i| {
            i.events
                .iter()
                .filter_map(|event| match *event {
                    egui::Event::Touch { id, phase, pos, .. } => Some((id, phase, pos)),
                    _ => None,
                })
                .collect()
        });
        for &(id, phase, _) in &touches {
            match phase {
                egui::TouchPhase::Start | egui::TouchPhase::Move => self.fingers_down.insert(id.0),
                egui::TouchPhase::End | egui::TouchPhase::Cancel => self.fingers_down.remove(&id.0),
            };
        }
        if touches.is_empty() && !ui.input(|i| i.pointer.any_down()) {
            self.fingers_down.clear(); // in case a touch's end never arrived
        }
        if !touches.is_empty() || !self.fingers_down.is_empty() {
            self.handle_touches(ui, keyboard_id, &touches, &geometry, shared);
            self.render_keyboard_visual_only(ui, rect, shared, visible_start, visible_end, white_key_width, offset_x, white_key_height, black_key_width, black_key_height);
            return;
        }

        // Only play notes when the press STARTED on the keyboard, so dragging in from the roll above
        // (mobile) doesn't trigger notes. On desktop the whole pane is the keyboard, so a click here
        // always qualifies.
        let started_here = ui.input(|i| i.pointer.press_origin())
            .is_some_and(|p| rect.contains(p) && Self::keys_on_top(ui, keyboard_id, &geometry, p));

        // Count white keys before each note for positioning
        let mut white_key_positions: std::collections::HashMap<u8, f32> = std::collections::HashMap::new();
        let mut white_count = 0;
        for note in visible_start..=visible_end {
            if Self::is_white_key(note) {
                white_key_positions.insert(note, white_count as f32);
                white_count += 1;
            }
        }

        // Check black keys for interaction first (since they render on top and overlap white keys)
        // This prevents white keys underneath from also receiving the click
        let mut black_key_interacted = false;
        let pointer_pos = ui.input(|i| i.pointer.interact_pos());

        if let Some(pos) = pointer_pos {
            for note in visible_start..=visible_end {
                if !Self::is_black_key(note) {
                    continue;
                }

                // Calculate black key rect
                let mut white_keys_before = 0;
                for n in visible_start..note {
                    if Self::is_white_key(n) {
                        white_keys_before += 1;
                    }
                }

                let x = rect.min.x + offset_x + (white_keys_before as f32 * white_key_width) - (black_key_width / 2.0);
                let key_rect = egui::Rect::from_min_size(
                    egui::pos2(x, rect.min.y),
                    egui::vec2(black_key_width, black_key_height),
                );

                if key_rect.contains(pos) {
                    black_key_interacted = true;
                    break;
                }
            }
        }

        // Draw white keys first (so black keys render on top)
        for note in visible_start..=visible_end {
            if !Self::is_white_key(note) {
                continue;
            }

            let white_pos = white_key_positions[&note];
            let x = rect.min.x + offset_x + (white_pos * white_key_width);
            let key_rect = egui::Rect::from_min_size(
                egui::pos2(x, rect.min.y),
                egui::vec2(white_key_width - 1.0, white_key_height),
            );

            // Handle interaction (skip if a black key is being interacted with)
            let key_id = ui.id().with(("white_key", note));
            let _response = ui.interact(key_rect, key_id, egui::Sense::click_and_drag());

            // Visual feedback for pressed keys (check both pressed_notes and current pointer state)
            let pointer_over_key = ui.input(|i| {
                i.pointer.interact_pos().map_or(false, |pos| key_rect.contains(pos))
            });
            let pointer_down = ui.input(|i| i.pointer.primary_down());
            let is_pressed = self.pressed_notes.contains(&note) ||
                             self.playback_notes.contains(&note) ||
                             (started_here && !black_key_interacted && pointer_over_key && pointer_down);
            let color = if is_pressed {
                shared.theme.bg_color(&[".piano-white-key", ".pressed"], ui.ctx(), egui::Color32::from_rgb(100, 150, 255))
            } else {
                shared.theme.bg_color(&[".piano-white-key"], ui.ctx(), egui::Color32::WHITE)
            };

            ui.painter().rect_filled(key_rect, 2.0, color);
            let border = shared.theme.border_color(&[".piano-white-key"], ui.ctx(), egui::Color32::BLACK);
            ui.painter().rect_stroke(
                key_rect,
                2.0,
                egui::Stroke::new(1.0, border),
                egui::StrokeKind::Middle,
            );

            if !black_key_interacted {
                // Mouse down starts note (detect primary button pressed on this key). Gated on
                // `started_here` so a drag that began on the roll above doesn't start notes.
                if started_here && pointer_over_key && ui.input(|i| i.pointer.primary_pressed()) {
                    // Calculate velocity based on mouse Y position
                    let mouse_y = ui.input(|i| i.pointer.interact_pos()).unwrap().y;
                    let velocity = self.calculate_velocity_from_mouse_y(mouse_y, key_rect);

                    self.send_note_on(note, velocity, shared);
                    self.dragging_note = Some(note);
                }

                // Mouse up stops note (detect primary button released). NEVER gated — a held note
                // must always release.
                if ui.input(|i| i.pointer.primary_released()) {
                    if self.dragging_note == Some(note) {
                        self.release_dragged_note(note, ui, shared);
                    }
                }

                // Dragging over a new key (pointer is down and over a different key)
                if started_here && pointer_over_key && pointer_down {
                    if self.dragging_note != Some(note) {
                        // Stop previous note
                        if let Some(prev_note) = self.dragging_note {
                            self.send_note_off(prev_note, shared);
                        }
                        // Start new note with velocity from mouse position
                        let mouse_y = ui.input(|i| i.pointer.interact_pos()).unwrap().y;
                        let velocity = self.calculate_velocity_from_mouse_y(mouse_y, key_rect);

                        self.send_note_on(note, velocity, shared);
                        self.dragging_note = Some(note);
                    }
                }
            }
        }

        // Draw black keys on top
        for note in visible_start..=visible_end {
            if !Self::is_black_key(note) {
                continue;
            }

            // Find the white key immediately before this black key
            let mut white_keys_before = 0;
            for n in visible_start..note {
                if Self::is_white_key(n) {
                    white_keys_before += 1;
                }
            }

            // Position black key at the right edge of the preceding white key
            let x = rect.min.x + offset_x + (white_keys_before as f32 * white_key_width) - (black_key_width / 2.0);
            let key_rect = egui::Rect::from_min_size(
                egui::pos2(x, rect.min.y),
                egui::vec2(black_key_width, black_key_height),
            );

            // Handle interaction (same as white keys)
            let key_id = ui.id().with(("black_key", note));
            let _response = ui.interact(key_rect, key_id, egui::Sense::click_and_drag());

            // Visual feedback for pressed keys (check both pressed_notes and current pointer state)
            let pointer_over_key = ui.input(|i| {
                i.pointer.interact_pos().map_or(false, |pos| key_rect.contains(pos))
            });
            let pointer_down = ui.input(|i| i.pointer.primary_down());
            let is_pressed = self.pressed_notes.contains(&note) ||
                             self.playback_notes.contains(&note) ||
                             (started_here && pointer_over_key && pointer_down);
            let color = if is_pressed {
                shared.theme.bg_color(&[".piano-black-key", ".pressed"], ui.ctx(), egui::Color32::from_rgb(50, 100, 200))
            } else {
                shared.theme.bg_color(&[".piano-black-key"], ui.ctx(), egui::Color32::BLACK)
            };

            ui.painter().rect_filled(key_rect, 2.0, color);

            // Mouse down starts note
            if started_here && pointer_over_key && ui.input(|i| i.pointer.primary_pressed()) {
                // Calculate velocity based on mouse Y position
                let mouse_y = ui.input(|i| i.pointer.interact_pos()).unwrap().y;
                let velocity = self.calculate_velocity_from_mouse_y(mouse_y, key_rect);

                self.send_note_on(note, velocity, shared);
                self.dragging_note = Some(note);
            }

            // Mouse up stops note
            if ui.input(|i| i.pointer.primary_released()) {
                if self.dragging_note == Some(note) {
                    self.release_dragged_note(note, ui, shared);
                }
            }

            // Dragging over a new key
            if started_here && pointer_over_key && pointer_down {
                if self.dragging_note != Some(note) {
                    if let Some(prev_note) = self.dragging_note {
                        self.send_note_off(prev_note, shared);
                    }
                    // Start new note with velocity from mouse position
                    let mouse_y = ui.input(|i| i.pointer.interact_pos()).unwrap().y;
                    let velocity = self.calculate_velocity_from_mouse_y(mouse_y, key_rect);

                    self.send_note_on(note, velocity, shared);
                    self.dragging_note = Some(note);
                }
            }
        }
    }

    /// Play a note for each finger on the keys. A finger that slides onto another key plays that one
    /// instead.
    /// Whether a press at `pos` is for the keys: whether nothing is on top of them there, such as a
    /// popup or menu, or a button in this layer like the omnibutton. This pane reads raw input, which
    /// egui doesn't stop at whatever's on top, so it asks egui's own hit test, as egui does for the
    /// pointer. That way nothing drawn over the keys has to remember to block them.
    fn keys_on_top(ui: &egui::Ui, keyboard_id: egui::Id, geometry: &KeyGeometry, pos: egui::Pos2) -> bool {
        let ours = |id: egui::Id| {
            id == keyboard_id
                || (geometry.visible_start..=geometry.visible_end)
                    .any(|note| id == ui.id().with(("white_key", note)) || id == ui.id().with(("black_key", note)))
        };
        let hits = ui.ctx().hits_at(pos);
        ui.ctx().layer_id_at(pos).is_none_or(|layer| layer == ui.layer_id())
            && [hits.click, hits.drag].iter().flatten().all(|widget| ours(widget.id))
    }

    fn handle_touches(
        &mut self,
        ui: &egui::Ui,
        keyboard_id: egui::Id,
        touches: &[(egui::TouchId, egui::TouchPhase, egui::Pos2)],
        geometry: &KeyGeometry,
        shared: &mut SharedPaneState,
    ) {
        for &(id, phase, pos) in touches {
            match phase {
                egui::TouchPhase::Start => {
                    let on_top = Self::keys_on_top(ui, keyboard_id, geometry, pos);
                    if let Some((note, key_rect)) = geometry.key_at(pos).filter(|_| on_top) {
                        let velocity = self.calculate_velocity_from_mouse_y(pos.y, key_rect);
                        self.send_note_on(note, velocity, shared);
                        self.touch_notes.insert(id.0, note);
                    }
                }
                egui::TouchPhase::Move => {
                    let Some(&old) = self.touch_notes.get(&id.0) else { continue };
                    let Some((note, key_rect)) = geometry.key_at(pos) else { continue };
                    if note != self.touch_keys.get(&id.0).copied().unwrap_or(old) {
                        self.touch_keys.remove(&id.0);
                        self.touch_notes.insert(id.0, note);
                        self.release_note(old, shared);
                        let velocity = self.calculate_velocity_from_mouse_y(pos.y, key_rect);
                        self.send_note_on(note, velocity, shared);
                    }
                }
                egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                    self.touch_keys.remove(&id.0);
                    let Some(note) = self.touch_notes.remove(&id.0) else { continue };
                    let started_now = touches.iter().any(|&(other, phase, _)| other == id && phase == egui::TouchPhase::Start);
                    if started_now {
                        self.stop_later(note, ui);
                    } else {
                        self.release_note(note, shared);
                    }
                }
            }
        }
    }

    /// Stop `note`, unless a finger or the pointer is still playing it
    fn release_note(&mut self, note: u8, shared: &mut SharedPaneState) {
        let still_held = self.dragging_note == Some(note)
            || self.touch_notes.values().any(|&held| held == note)
            || self.tapped_notes.iter().any(|&(tapped, _)| tapped == note);
        if !still_held {
            self.send_note_off(note, shared);
        }
    }

    /// A note pressed and released in the same frame, as when iOS delivers a touch late: keep it on
    /// long enough to hear
    fn stop_later(&mut self, note: u8, ui: &egui::Ui) {
        const TAP_SECS: f64 = 0.15;
        self.tapped_notes.push((note, ui.input(|i| i.time) + TAP_SECS));
        ui.ctx().request_repaint_after(std::time::Duration::from_secs_f64(TAP_SECS));
    }

    /// The pointer that was playing `note` has let go
    fn release_dragged_note(&mut self, note: u8, ui: &egui::Ui, shared: &mut SharedPaneState) {
        self.dragging_note = None;
        if ui.input(|i| i.pointer.primary_pressed()) {
            self.stop_later(note, ui);
        } else {
            self.release_note(note, shared);
        }
    }

    /// Send note-on event to daw-backend
    fn send_note_on(&mut self, note: u8, velocity: u8, shared: &mut SharedPaneState) {
        // Played again, so it mustn't be stopped early
        self.tapped_notes.retain(|&(tapped, _)| tapped != note);
        self.pressed_notes.insert(note);

        // Get active MIDI layer from shared state
        if let Some(active_layer_id) = *shared.active_layer_id {
            // Look up daw-backend track ID from layer ID
            if let Some(&track_id) = shared.layer_to_track_map.get(&active_layer_id) {
                if let Some(controller_arc) = shared.audio_controller {
                    let mut controller = controller_arc.lock().unwrap();
                    controller.send_midi_note_on(track_id, note, velocity);
                }
            }
        }
    }

    /// Send note-off event to daw-backend (or add to sustain if active)
    fn send_note_off(&mut self, note: u8, shared: &mut SharedPaneState) {
        // If sustain is active, move note to sustained set instead of releasing
        if self.sustain_active {
            self.sustained_notes.insert(note);
            // Keep note in pressed_notes for visual feedback
            return;
        }

        // Normal release: remove from all note sets
        self.pressed_notes.remove(&note);
        self.sustained_notes.remove(&note);

        if let Some(active_layer_id) = *shared.active_layer_id {
            if let Some(&track_id) = shared.layer_to_track_map.get(&active_layer_id) {
                if let Some(controller_arc) = shared.audio_controller {
                    let mut controller = controller_arc.lock().unwrap();
                    controller.send_midi_note_off(track_id, note);
                }
            }
        }
    }

    /// Release sustain pedal - stop all sustained notes that aren't currently being held
    fn release_sustain(&mut self, shared: &mut SharedPaneState) {
        self.sustain_active = false;

        // Collect currently active notes (keyboard + mouse)
        let mut currently_playing = HashSet::new();

        // Add notes from keyboard
        for &note in self.active_key_presses.values() {
            currently_playing.insert(note);
        }

        // Add note from mouse drag
        if let Some(note) = self.dragging_note {
            currently_playing.insert(note);
        }

        // Release sustained notes that aren't currently being played
        let notes_to_release: Vec<u8> = self.sustained_notes
            .iter()
            .filter(|&&note| !currently_playing.contains(&note))
            .copied()
            .collect();

        for note in notes_to_release {
            self.send_note_off(note, shared);
        }

        self.sustained_notes.clear();
    }

    /// Calculate MIDI velocity based on mouse Y position within key
    ///
    /// - Top of key: velocity 1
    /// - Top 75% of key: Linear scaling from velocity 1 to 127
    /// - Bottom 25% of key: Full velocity (127)
    ///
    /// # Arguments
    /// * `mouse_y` - Y coordinate of mouse cursor
    /// * `key_rect` - Rectangle bounds of the key
    ///
    /// # Returns
    /// MIDI velocity value clamped to range [1, 127]
    fn calculate_velocity_from_mouse_y(&self, mouse_y: f32, key_rect: egui::Rect) -> u8 {
        // Calculate relative position (0.0 at top, 1.0 at bottom)
        let key_height = key_rect.height();
        let relative_y = (mouse_y - key_rect.min.y) / key_height;
        let relative_y = relative_y.clamp(0.0, 1.0);

        // Bottom 25% of key = full velocity
        if relative_y >= 0.75 {
            return 127;
        }

        // Top 75% = linear scale from 1 to 127
        let velocity = 1.0 + (relative_y / 0.75) * 126.0;
        velocity.round().clamp(1.0, 127.0) as u8
    }

    /// Process keyboard input for virtual piano
    /// Returns true if the event was consumed
    fn handle_keyboard_input(&mut self, ui: &mut egui::Ui, shared: &mut SharedPaneState) -> bool {
        // Check if we have an active MIDI layer - don't process input if not
        let has_active_midi_layer = if let Some(active_layer_id) = *shared.active_layer_id {
            shared.layer_to_track_map.contains_key(&active_layer_id)
        } else {
            false
        };

        if !has_active_midi_layer {
            return false;
        }

        let mut consumed = false;

        ui.input(|i| {
            // Handle octave shift keys (Z/X)
            if i.key_pressed(egui::Key::Z) {
                if self.octave_offset > -2 {
                    self.octave_offset -= 1;
                    consumed = true;
                }
            }
            if i.key_pressed(egui::Key::X) {
                if self.octave_offset < 2 {
                    self.octave_offset += 1;
                    consumed = true;
                }
            }

            // Handle velocity adjustment (C/V)
            if i.key_pressed(egui::Key::C) {
                self.keyboard_velocity = self.keyboard_velocity.saturating_sub(10).max(1);
                consumed = true;
            }
            if i.key_pressed(egui::Key::V) {
                self.keyboard_velocity = self.keyboard_velocity.saturating_add(10).min(127);
                consumed = true;
            }

            // Handle sustain pedal (Tab key)
            if i.key_pressed(egui::Key::Tab) {
                self.sustain_active = true;
                consumed = true;
            }
            if i.key_released(egui::Key::Tab) {
                self.release_sustain(shared);
                consumed = true;
            }

            // Process raw events for piano keys (need to track press/release separately)
            for event in &i.events {
                if let egui::Event::Key { key, pressed, repeat, .. } = event {
                    if *repeat {
                        continue; // Ignore key repeats
                    }

                    // Convert egui::Key to string representation
                    let key_str = match key {
                        egui::Key::A => "a",
                        egui::Key::S => "s",
                        egui::Key::D => "d",
                        egui::Key::F => "f",
                        egui::Key::G => "g",
                        egui::Key::H => "h",
                        egui::Key::J => "j",
                        egui::Key::K => "k",
                        egui::Key::L => "l",
                        egui::Key::W => "w",
                        egui::Key::E => "e",
                        egui::Key::T => "t",
                        egui::Key::Y => "y",
                        egui::Key::U => "u",
                        egui::Key::O => "o",
                        egui::Key::P => "p",
                        egui::Key::Semicolon => ";",
                        egui::Key::Quote => "'",
                        _ => continue,
                    };

                    if let Some(&base_note) = self.keyboard_map.get(key_str) {
                        if *pressed {
                            // Key down - start note
                            if !self.active_key_presses.contains_key(key_str) {
                                let note = (base_note as i32 + self.octave_offset as i32 * 12)
                                    .clamp(0, 127) as u8;
                                self.active_key_presses.insert(key_str.to_string(), note);
                                self.send_note_on(note, self.keyboard_velocity, shared);
                                consumed = true;
                            }
                        } else {
                            // Key up - stop note
                            if let Some(note) = self.active_key_presses.remove(key_str) {
                                self.send_note_off(note, shared);
                                consumed = true;
                            }
                        }
                    }
                }
            }
        });

        consumed
    }

    /// Release all keyboard-held notes (call when losing focus or switching tracks)
    fn release_all_keyboard_notes(&mut self, shared: &mut SharedPaneState) {
        let notes_to_release: Vec<u8> = self.active_key_presses.values().copied().collect();
        for note in notes_to_release {
            // Force release, bypassing sustain
            self.pressed_notes.remove(&note);
            if let Some(active_layer_id) = *shared.active_layer_id {
                if let Some(&track_id) = shared.layer_to_track_map.get(&active_layer_id) {
                    if let Some(controller_arc) = shared.audio_controller {
                        let mut controller = controller_arc.lock().unwrap();
                        controller.send_midi_note_off(track_id, note);
                    }
                }
            }
        }
        self.active_key_presses.clear();

        // Also release all sustained notes
        for note in &self.sustained_notes {
            self.pressed_notes.remove(note);
            if let Some(active_layer_id) = *shared.active_layer_id {
                if let Some(&track_id) = shared.layer_to_track_map.get(&active_layer_id) {
                    if let Some(controller_arc) = shared.audio_controller {
                        let mut controller = controller_arc.lock().unwrap();
                        controller.send_midi_note_off(track_id, *note);
                    }
                }
            }
        }
        self.sustained_notes.clear();
        self.sustain_active = false;
    }

    /// Render keyboard letter labels on piano keys
    fn render_key_labels(
        &self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        shared: &SharedPaneState,
        visible_start: u8,
        visible_end: u8,
        white_key_width: f32,
        offset_x: f32,
    ) {
        let white_key_height = rect.height();
        let black_key_width = white_key_width * self.black_key_width_ratio;
        let black_key_height = white_key_height * self.black_key_height_ratio;

        // Render labels on white keys
        for note in visible_start..=visible_end {
            if !Self::is_white_key(note) {
                continue;
            }

            // Calculate base note (subtract octave offset to get unmapped note)
            let base_note = (note as i32 - self.octave_offset as i32 * 12).clamp(0, 127) as u8;

            // Check if this note has a keyboard mapping
            if let Some(label) = self.note_to_key_map.get(&base_note) {
                // Count white keys before this note for positioning
                let mut white_keys_before = 0;
                for n in visible_start..note {
                    if Self::is_white_key(n) {
                        white_keys_before += 1;
                    }
                }

                let x = rect.min.x + offset_x + (white_keys_before as f32 * white_key_width);
                let label_pos = egui::pos2(
                    x + white_key_width / 2.0,
                    rect.min.y + rect.height() - 30.0,
                );

                // Check if key is currently pressed
                let is_pressed = self.pressed_notes.contains(&note);
                let color = if is_pressed {
                    shared.theme.text_color(&[".piano-white-key", ".pressed"], ui.ctx(), egui::Color32::BLACK)
                } else {
                    shared.theme.text_color(&[".piano-white-key"], ui.ctx(), egui::Color32::from_gray(51))
                };

                ui.painter().text(
                    label_pos,
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::proportional(16.0),
                    color,
                );
            }
        }

        // Render labels on black keys
        for note in visible_start..=visible_end {
            if !Self::is_black_key(note) {
                continue;
            }

            let base_note = (note as i32 - self.octave_offset as i32 * 12).clamp(0, 127) as u8;

            if let Some(label) = self.note_to_key_map.get(&base_note) {
                // Count white keys before this note for positioning
                let mut white_keys_before = 0;
                for n in visible_start..note {
                    if Self::is_white_key(n) {
                        white_keys_before += 1;
                    }
                }

                let x = rect.min.x + offset_x + (white_keys_before as f32 * white_key_width)
                    - (black_key_width / 2.0);
                let label_pos = egui::pos2(
                    x + black_key_width / 2.0,
                    rect.min.y + black_key_height - 20.0,
                );

                let is_pressed = self.pressed_notes.contains(&note);
                let color = if is_pressed {
                    shared.theme.text_color(&[".piano-black-key", ".pressed"], ui.ctx(), egui::Color32::WHITE)
                } else {
                    shared.theme.text_color(&[".piano-black-key"], ui.ctx(), egui::Color32::from_rgba_premultiplied(255, 255, 255, 178))
                };

                ui.painter().text(
                    label_pos,
                    egui::Align2::CENTER_CENTER,
                    label,
                    egui::FontId::proportional(14.0),
                    color,
                );
            }
        }
    }
}

impl PaneRenderer for VirtualPianoPane {
    fn render_header(&mut self, ui: &mut egui::Ui, shared: &mut SharedPaneState) -> bool {
        ui.horizontal(|ui| {
            ui.label("Octave Shift:");
            if ui.button("-").clicked() && self.octave_offset > -2 {
                self.octave_offset -= 1;
            }
            let center_note = 60 + (self.octave_offset as i32 * 12);
            let octave_name = format!("C{}", center_note / 12 - 1);
            ui.label(octave_name);
            if ui.button("+").clicked() && self.octave_offset < 2 {
                self.octave_offset += 1;
            }

            ui.separator();

            ui.label("Velocity:");
            if ui.button("-").clicked() {
                self.keyboard_velocity = self.keyboard_velocity.saturating_sub(10).max(1);
            }
            ui.label(format!("{}", self.keyboard_velocity));
            if ui.button("+").clicked() {
                self.keyboard_velocity = self.keyboard_velocity.saturating_add(10).min(127);
            }

            ui.separator();

            // Sustain pedal indicator
            ui.label("Sustain:");
            let sustain_text = if self.sustain_active {
                egui::RichText::new("ON").color(
                    shared.theme.text_color(&[".sustain-indicator", ".active"], ui.ctx(), egui::Color32::from_rgb(100, 200, 100))
                )
            } else {
                egui::RichText::new("OFF").color(
                    shared.theme.text_color(&[".sustain-indicator"], ui.ctx(), egui::Color32::GRAY)
                )
            };
            ui.label(sustain_text);

            if !self.sustained_notes.is_empty() {
                ui.label(format!("({} notes)", self.sustained_notes.len()));
            }
        });

        true // We rendered a header
    }

    fn render_content(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        _path: &NodePath,
        shared: &mut SharedPaneState,
    ) {
        // On mobile, the octave is shared with the Piano Roll so they stay aligned.
        if shared.is_mobile {
            // Playing notes leaves the inspector as it is
            crate::mobile::inspector::ignore_taps_in(ui.ctx(), rect);
            let shift = (*shared.keyboard_octave as i32 - self.octave_offset as i32) * 12;
            if shift != 0 {
                for (&id, &note) in &self.touch_notes {
                    let key = self.touch_keys.entry(id).or_insert(note);
                    *key = (*key as i32 + shift).clamp(0, 127) as u8;
                }
            }
            self.octave_offset = *shared.keyboard_octave;
        }

        // Check if there's an active MIDI layer
        let has_active_midi_layer = if let Some(active_layer_id) = *shared.active_layer_id {
            shared.layer_to_track_map.contains_key(&active_layer_id)
        } else {
            false
        };

        if !has_active_midi_layer {
            // Release any held notes before showing error message
            if !self.active_key_presses.is_empty() {
                self.release_all_keyboard_notes(shared);
            }

            // Draw message centered in rect using painter — avoids allocating in the full
            // parent UI (which could block header interactions in other panes).
            ui.painter_at(rect).text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No MIDI track selected. Create a MIDI track to use the virtual piano.",
                egui::FontId::proportional(16.0),
                crate::theme::color(ui.ctx(), "text-secondary"),
            );
            return;
        }

        // Request keyboard focus to prevent tool shortcuts from firing,
        // but yield to text input widgets (node finder search, group rename, etc.)
        let piano_id = ui.id().with("virtual_piano_keyboard");
        let other_has_focus = ui.memory(|m| {
            m.focused().map_or(false, |id| id != piano_id)
        });
        if !other_has_focus {
            ui.memory_mut(|m| m.request_focus(piano_id));
        }

        // Handle keyboard input (skip when a text field has focus)
        if other_has_focus {
            if !self.active_key_presses.is_empty() {
                self.release_all_keyboard_notes(shared);
            }
        } else {
            self.handle_keyboard_input(ui, shared);
        }

        // Calculate visible range (needed for both rendering and labels)
        let (visible_start, visible_end, white_key_width, offset_x) = if shared.is_mobile {
            let layout = super::keyboard_layout::KeyboardLayout::from_width(
                rect.min.x, rect.width(), self.octave_offset, *shared.keyboard_pan_x,
            );
            let vs = layout.first_visible_white();
            (vs, layout.last_visible_note(), layout.white_key_width, layout.note_x(vs) - rect.min.x)
        } else {
            self.calculate_visible_range(rect.width(), rect.height())
        };

        // Render the keyboard
        self.render_keyboard(ui, rect, shared);

        // Render keyboard labels on top — but not on mobile (no physical keyboard to hint at).
        if !shared.is_mobile {
            self.render_key_labels(ui, rect, shared, visible_start, visible_end, white_key_width, offset_x);
        }

        // Which octave the keys are in
        if shared.is_mobile && rect.height() > 60.0 {
            let layout = super::keyboard_layout::KeyboardLayout::from_width(
                rect.min.x, rect.width(), self.octave_offset, *shared.keyboard_pan_x,
            );
            for note in layout.visible_notes().filter(|note| note % 12 == 0) {
                ui.painter_at(rect).text(
                    egui::pos2(layout.note_center_x(note), rect.max.y - 6.0),
                    egui::Align2::CENTER_BOTTOM,
                    format!("C{}", note as i32 / 12 - 1),
                    egui::FontId::proportional(12.0),
                    egui::Color32::from_gray(90),
                );
            }
        }

        // Publish the octave so the portrait Piano Roll aligns to these keys.
        if shared.is_mobile {
            *shared.keyboard_octave = self.octave_offset;
        }
    }

    fn name(&self) -> &str {
        "Virtual Piano"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn black_keys_are_found_before_the_white_keys_under_them() {
        // C4 to E4: three white keys 30 wide, with black keys 18 wide and 60 tall between them
        let geometry = KeyGeometry {
            rect: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(90.0, 100.0)),
            visible_start: 60,
            visible_end: 64,
            white_key_width: 30.0,
            offset_x: 0.0,
            black_key_width: 18.0,
            black_key_height: 60.0,
        };
        let note = |x, y| geometry.key_at(egui::pos2(x, y)).map(|(note, _)| note);
        assert_eq!(note(5.0, 90.0), Some(60)); // C, at the left edge
        assert_eq!(note(30.0, 20.0), Some(61)); // C#, over the C/D boundary
        assert_eq!(note(31.0, 80.0), Some(62)); // below C#, so D
        assert_eq!(note(88.0, 50.0), Some(64)); // E, at the right edge
        assert_eq!(note(95.0, 50.0), None); // off the keyboard
    }
}
