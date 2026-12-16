//! Set layer properties action
//!
//! Handles changing layer properties (volume, mute, solo, lock, opacity, visible)
//! with undo/redo support.

use crate::action::Action;
use crate::document::Document;
use crate::layer::{AnyLayer, LayerTrait};
use uuid::Uuid;

/// Property that can be set on a layer
#[derive(Clone, Debug)]
pub enum LayerProperty {
    Volume(f64),
    InputGain(f64),
    Muted(bool),
    Soloed(bool),
    Locked(bool),
    Opacity(f64),
    Visible(bool),
    /// Video layer only: toggle live webcam preview
    CameraEnabled(bool),
    /// Rename the layer; sets has_custom_name = true
    Name(String),
}

/// Stored old value for rollback
#[derive(Clone, Debug)]
enum OldValue {
    Volume(f64),
    InputGain(f64),
    Muted(bool),
    Soloed(bool),
    Locked(bool),
    Opacity(f64),
    Visible(bool),
    CameraEnabled(bool),
    Name(String),
}

/// Action that sets a property on one or more layers
pub struct SetLayerPropertiesAction {
    /// Layers to modify, each with the value to set on it. All targets carry the same
    /// property kind; only the value may differ per layer.
    targets: Vec<(Uuid, LayerProperty)>,

    /// Old values for rollback (stored after first execution)
    old_values: Vec<Option<OldValue>>,
}

impl SetLayerPropertiesAction {
    /// Create a new action to set a property on a single layer
    ///
    /// # Arguments
    ///
    /// * `layer_id` - ID of the layer to modify
    /// * `property` - Property to set
    pub fn new(layer_id: Uuid, property: LayerProperty) -> Self {
        Self {
            targets: vec![(layer_id, property)],
            old_values: vec![None],
        }
    }

    /// Create a new action to set a property on multiple layers
    ///
    /// # Arguments
    ///
    /// * `layer_ids` - IDs of layers to modify
    /// * `property` - Property to set on all layers
    pub fn new_batch(layer_ids: Vec<Uuid>, property: LayerProperty) -> Self {
        Self::new_per_layer(
            layer_ids.into_iter().map(|id| (id, property.clone())).collect(),
        )
    }

    /// Create a new action to set a property on multiple layers, with a different value for
    /// each (e.g. several volume sliders moved together by the same offset).
    ///
    /// # Arguments
    ///
    /// * `targets` - Layer IDs paired with the value to set; all the same property kind
    pub fn new_per_layer(targets: Vec<(Uuid, LayerProperty)>) -> Self {
        let old_values = vec![None; targets.len()];
        Self {
            targets,
            old_values,
        }
    }

    /// Create an action for a change that a live preview has already written to the document
    /// (e.g. a slider drag), so the values to roll back to can't be read from the document any
    /// more and are supplied here instead.
    ///
    /// # Arguments
    ///
    /// * `changes` - `(layer_id, old, new)`: the value each layer had before the preview started
    ///   and the value it has now
    pub fn new_previewed(changes: Vec<(Uuid, LayerProperty, LayerProperty)>) -> Self {
        let mut targets = Vec::with_capacity(changes.len());
        let mut old_values = Vec::with_capacity(changes.len());
        for (layer_id, old, new) in changes {
            targets.push((layer_id, new));
            old_values.push(Some(match old {
                LayerProperty::Volume(v) => OldValue::Volume(v),
                LayerProperty::InputGain(g) => OldValue::InputGain(g),
                LayerProperty::Muted(m) => OldValue::Muted(m),
                LayerProperty::Soloed(s) => OldValue::Soloed(s),
                LayerProperty::Locked(l) => OldValue::Locked(l),
                LayerProperty::Opacity(o) => OldValue::Opacity(o),
                LayerProperty::Visible(v) => OldValue::Visible(v),
                LayerProperty::CameraEnabled(c) => OldValue::CameraEnabled(c),
                LayerProperty::Name(n) => OldValue::Name(n),
            }));
        }
        Self {
            targets,
            old_values,
        }
    }
}

impl Action for SetLayerPropertiesAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        for (i, (layer_id, property)) in self.targets.iter().enumerate() {
            // Find the layer in the document (searches root + inside movie clips)
            if let Some(layer) = document.get_layer_mut(layer_id) {
                // Store old value if not already stored
                if self.old_values[i].is_none() {
                    self.old_values[i] = Some(match property {
                        LayerProperty::Volume(_) => OldValue::Volume(layer.volume()),
                        LayerProperty::InputGain(_) => OldValue::InputGain(layer.layer().input_gain),
                        LayerProperty::Muted(_) => OldValue::Muted(layer.muted()),
                        LayerProperty::Soloed(_) => OldValue::Soloed(layer.soloed()),
                        LayerProperty::Locked(_) => OldValue::Locked(layer.locked()),
                        LayerProperty::Opacity(_) => OldValue::Opacity(layer.opacity()),
                        LayerProperty::Visible(_) => OldValue::Visible(layer.visible()),
                        LayerProperty::CameraEnabled(_) => {
                            let val = if let AnyLayer::Video(v) = layer {
                                v.camera_enabled
                            } else {
                                false
                            };
                            OldValue::CameraEnabled(val)
                        }
                        LayerProperty::Name(_) => OldValue::Name(layer.name().to_string()),
                    });
                }

                // Set new value
                match property {
                    LayerProperty::Volume(v) => layer.set_volume(*v),
                    LayerProperty::InputGain(g) => layer.layer_mut().input_gain = *g,
                    LayerProperty::Muted(m) => layer.set_muted(*m),
                    LayerProperty::Soloed(s) => layer.set_soloed(*s),
                    LayerProperty::Locked(l) => layer.set_locked(*l),
                    LayerProperty::Opacity(o) => layer.set_opacity(*o),
                    LayerProperty::Visible(v) => layer.set_visible(*v),
                    LayerProperty::CameraEnabled(c) => {
                        if let AnyLayer::Video(v) = layer {
                            v.camera_enabled = *c;
                        }
                    }
                    LayerProperty::Name(n) => {
                        layer.set_name(n.clone());
                        layer.set_has_custom_name(true);
                    }
                }
            }
        }
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        for (i, (layer_id, _)) in self.targets.iter().enumerate() {
            // Find the layer in the document (searches root + inside movie clips)
            if let Some(layer) = document.get_layer_mut(layer_id) {
                // Restore old value if we have one
                if let Some(old_value) = &self.old_values[i] {
                    match old_value {
                        OldValue::Volume(v) => layer.set_volume(*v),
                        OldValue::InputGain(g) => layer.layer_mut().input_gain = *g,
                        OldValue::Muted(m) => layer.set_muted(*m),
                        OldValue::Soloed(s) => layer.set_soloed(*s),
                        OldValue::Locked(l) => layer.set_locked(*l),
                        OldValue::Opacity(o) => layer.set_opacity(*o),
                        OldValue::Visible(v) => layer.set_visible(*v),
                        OldValue::CameraEnabled(c) => {
                            if let AnyLayer::Video(v) = layer {
                                v.camera_enabled = *c;
                            }
                        }
                        OldValue::Name(n) => {
                            layer.set_name(n.clone());
                            layer.set_has_custom_name(false);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn execute_backend(
        &mut self,
        backend: &mut crate::action::BackendContext,
        _document: &crate::document::Document,
    ) -> Result<(), String> {
        let controller = match backend.audio_controller.as_mut() {
            Some(c) => c,
            None => return Ok(()),
        };

        for (layer_id, property) in &self.targets {
            if let Some(&track_id) = backend.layer_to_track_map.get(layer_id) {
                match property {
                    LayerProperty::Volume(v) => controller.set_track_volume(track_id, *v as f32),
                    LayerProperty::InputGain(g) => controller.set_input_gain(*g as f32),
                    LayerProperty::Muted(m) => controller.set_track_mute(track_id, *m),
                    LayerProperty::Soloed(s) => controller.set_track_solo(track_id, *s),
                    _ => {} // Locked/Opacity/Visible/CameraEnabled are UI-only
                }
            }
        }
        Ok(())
    }

    fn rollback_backend(
        &mut self,
        backend: &mut crate::action::BackendContext,
        _document: &crate::document::Document,
    ) -> Result<(), String> {
        let controller = match backend.audio_controller.as_mut() {
            Some(c) => c,
            None => return Ok(()),
        };

        for (i, (layer_id, _)) in self.targets.iter().enumerate() {
            if let Some(&track_id) = backend.layer_to_track_map.get(layer_id) {
                if let Some(old_value) = &self.old_values[i] {
                    match old_value {
                        OldValue::Volume(v) => controller.set_track_volume(track_id, *v as f32),
                        OldValue::InputGain(g) => controller.set_input_gain(*g as f32),
                        OldValue::Muted(m) => controller.set_track_mute(track_id, *m),
                        OldValue::Soloed(s) => controller.set_track_solo(track_id, *s),
                        _ => {} // Locked/Opacity/Visible are UI-only
                    }
                }
            }
        }
        Ok(())
    }

    fn description(&self) -> String {
        let property_name = match self.targets.first().map(|(_, property)| property) {
            Some(LayerProperty::Volume(_)) => "volume",
            Some(LayerProperty::InputGain(_)) => "input gain",
            Some(LayerProperty::Muted(_)) => "mute",
            Some(LayerProperty::Soloed(_)) => "solo",
            Some(LayerProperty::Name(_)) => "name",
            Some(LayerProperty::Locked(_)) => "lock",
            Some(LayerProperty::Opacity(_)) => "opacity",
            Some(LayerProperty::Visible(_)) => "visibility",
            Some(LayerProperty::CameraEnabled(_)) => "camera",
            None => "property",
        };

        if self.targets.len() == 1 {
            format!("Set layer {}", property_name)
        } else {
            format!("Set layer {} on {} layers", property_name, self.targets.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer::{AnyLayer, LayerTrait, VectorLayer};

    #[test]
    fn test_set_volume() {
        let mut document = Document::new("Test");
        let layer = VectorLayer::new("Test Layer");
        let layer_id = document.root_mut().add_child(AnyLayer::Vector(layer));

        // Initial volume should be 1.0
        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.volume(), 1.0);

        // Create and execute action
        let mut action = SetLayerPropertiesAction::new(layer_id, LayerProperty::Volume(0.5));
        action.execute(&mut document).unwrap();

        // Verify volume changed
        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.volume(), 0.5);

        // Rollback
        action.rollback(&mut document).unwrap();

        // Verify volume restored
        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.volume(), 1.0);
    }

    #[test]
    fn test_toggle_mute() {
        let mut document = Document::new("Test");
        let layer = VectorLayer::new("Test Layer");
        let layer_id = document.root_mut().add_child(AnyLayer::Vector(layer));

        // Initial state should be unmuted
        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.muted(), false);

        // Mute
        let mut action = SetLayerPropertiesAction::new(layer_id, LayerProperty::Muted(true));
        action.execute(&mut document).unwrap();

        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.muted(), true);

        // Unmute via rollback
        action.rollback(&mut document).unwrap();

        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.muted(), false);
    }

    #[test]
    fn test_batch_solo() {
        let mut document = Document::new("Test");
        let layer1 = VectorLayer::new("Layer 1");
        let layer2 = VectorLayer::new("Layer 2");
        let id1 = document.root_mut().add_child(AnyLayer::Vector(layer1));
        let id2 = document.root_mut().add_child(AnyLayer::Vector(layer2));

        // Solo both layers
        let mut action = SetLayerPropertiesAction::new_batch(
            vec![id1, id2],
            LayerProperty::Soloed(true),
        );
        action.execute(&mut document).unwrap();

        // Verify both soloed
        assert_eq!(document.root.get_child(&id1).unwrap().soloed(), true);
        assert_eq!(document.root.get_child(&id2).unwrap().soloed(), true);

        // Rollback
        action.rollback(&mut document).unwrap();

        // Verify both unsoloed
        assert_eq!(document.root.get_child(&id1).unwrap().soloed(), false);
        assert_eq!(document.root.get_child(&id2).unwrap().soloed(), false);
    }

    #[test]
    fn test_set_locked() {
        let mut document = Document::new("Test");
        let layer = VectorLayer::new("Test Layer");
        let layer_id = document.root_mut().add_child(AnyLayer::Vector(layer));

        // Initial state should be unlocked
        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.locked(), false);

        // Lock
        let mut action = SetLayerPropertiesAction::new(layer_id, LayerProperty::Locked(true));
        action.execute(&mut document).unwrap();

        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.locked(), true);

        // Unlock via rollback
        action.rollback(&mut document).unwrap();

        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.locked(), false);
    }

    #[test]
    fn test_set_opacity() {
        let mut document = Document::new("Test");
        let layer = VectorLayer::new("Test Layer");
        let layer_id = document.root_mut().add_child(AnyLayer::Vector(layer));

        // Initial opacity should be 1.0
        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.opacity(), 1.0);

        // Set opacity to 0.5
        let mut action = SetLayerPropertiesAction::new(layer_id, LayerProperty::Opacity(0.5));
        action.execute(&mut document).unwrap();

        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.opacity(), 0.5);

        // Rollback
        action.rollback(&mut document).unwrap();

        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.opacity(), 1.0);
    }

    #[test]
    fn test_set_visible() {
        let mut document = Document::new("Test");
        let layer = VectorLayer::new("Test Layer");
        let layer_id = document.root_mut().add_child(AnyLayer::Vector(layer));

        // Initial state should be visible
        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.visible(), true);

        // Hide
        let mut action = SetLayerPropertiesAction::new(layer_id, LayerProperty::Visible(false));
        action.execute(&mut document).unwrap();

        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.visible(), false);

        // Show via rollback
        action.rollback(&mut document).unwrap();

        let layer_ref = document.root.get_child(&layer_id).unwrap();
        assert_eq!(layer_ref.visible(), true);
    }

    #[test]
    fn test_batch_lock() {
        let mut document = Document::new("Test");
        let layer1 = VectorLayer::new("Layer 1");
        let layer2 = VectorLayer::new("Layer 2");
        let id1 = document.root_mut().add_child(AnyLayer::Vector(layer1));
        let id2 = document.root_mut().add_child(AnyLayer::Vector(layer2));

        // Lock both layers
        let mut action = SetLayerPropertiesAction::new_batch(
            vec![id1, id2],
            LayerProperty::Locked(true),
        );
        action.execute(&mut document).unwrap();

        // Verify both locked
        assert_eq!(document.root.get_child(&id1).unwrap().locked(), true);
        assert_eq!(document.root.get_child(&id2).unwrap().locked(), true);

        // Rollback
        action.rollback(&mut document).unwrap();

        // Verify both unlocked
        assert_eq!(document.root.get_child(&id1).unwrap().locked(), false);
        assert_eq!(document.root.get_child(&id2).unwrap().locked(), false);
    }

    #[test]
    fn test_batch_opacity() {
        let mut document = Document::new("Test");
        let layer1 = VectorLayer::new("Layer 1");
        let layer2 = VectorLayer::new("Layer 2");
        let id1 = document.root_mut().add_child(AnyLayer::Vector(layer1));
        let id2 = document.root_mut().add_child(AnyLayer::Vector(layer2));

        // Set opacity on both layers
        let mut action = SetLayerPropertiesAction::new_batch(
            vec![id1, id2],
            LayerProperty::Opacity(0.25),
        );
        action.execute(&mut document).unwrap();

        // Verify both have reduced opacity
        assert_eq!(document.root.get_child(&id1).unwrap().opacity(), 0.25);
        assert_eq!(document.root.get_child(&id2).unwrap().opacity(), 0.25);

        // Rollback
        action.rollback(&mut document).unwrap();

        // Verify both restored to 1.0
        assert_eq!(document.root.get_child(&id1).unwrap().opacity(), 1.0);
        assert_eq!(document.root.get_child(&id2).unwrap().opacity(), 1.0);
    }

    #[test]
    fn test_per_layer_opacity() {
        let mut document = Document::new("Test");
        let layer1 = VectorLayer::new("Layer 1");
        let layer2 = VectorLayer::new("Layer 2");
        let id1 = document.root_mut().add_child(AnyLayer::Vector(layer1));
        let id2 = document.root_mut().add_child(AnyLayer::Vector(layer2));
        document.get_layer_mut(&id2).unwrap().set_opacity(0.5);

        // Set a different opacity on each layer
        let mut action = SetLayerPropertiesAction::new_per_layer(vec![
            (id1, LayerProperty::Opacity(0.75)),
            (id2, LayerProperty::Opacity(0.25)),
        ]);
        action.execute(&mut document).unwrap();

        assert_eq!(document.root.get_child(&id1).unwrap().opacity(), 0.75);
        assert_eq!(document.root.get_child(&id2).unwrap().opacity(), 0.25);
        assert_eq!(action.description(), "Set layer opacity on 2 layers");

        // Rollback restores each layer's own value
        action.rollback(&mut document).unwrap();

        assert_eq!(document.root.get_child(&id1).unwrap().opacity(), 1.0);
        assert_eq!(document.root.get_child(&id2).unwrap().opacity(), 0.5);
    }

    #[test]
    fn test_previewed_rolls_back_to_supplied_values() {
        let mut document = Document::new("Test");
        let layer = VectorLayer::new("Test Layer");
        let layer_id = document.root_mut().add_child(AnyLayer::Vector(layer));

        // A live preview already wrote the new value to the document
        document.get_layer_mut(&layer_id).unwrap().set_opacity(0.25);

        let mut action = SetLayerPropertiesAction::new_previewed(vec![(
            layer_id,
            LayerProperty::Opacity(1.0),
            LayerProperty::Opacity(0.25),
        )]);
        action.execute(&mut document).unwrap();
        assert_eq!(document.root.get_child(&layer_id).unwrap().opacity(), 0.25);

        // Rollback goes to the pre-preview value, not the value found at execute time
        action.rollback(&mut document).unwrap();
        assert_eq!(document.root.get_child(&layer_id).unwrap().opacity(), 1.0);
    }

    #[test]
    fn test_description() {
        let layer_id = uuid::Uuid::new_v4();

        let action1 = SetLayerPropertiesAction::new(layer_id, LayerProperty::Volume(0.5));
        assert_eq!(action1.description(), "Set layer volume");

        let action2 = SetLayerPropertiesAction::new(layer_id, LayerProperty::Muted(true));
        assert_eq!(action2.description(), "Set layer mute");

        let action3 = SetLayerPropertiesAction::new(layer_id, LayerProperty::Soloed(true));
        assert_eq!(action3.description(), "Set layer solo");

        let action4 = SetLayerPropertiesAction::new(layer_id, LayerProperty::Locked(true));
        assert_eq!(action4.description(), "Set layer lock");

        let action5 = SetLayerPropertiesAction::new(layer_id, LayerProperty::Opacity(0.5));
        assert_eq!(action5.description(), "Set layer opacity");

        let action6 = SetLayerPropertiesAction::new(layer_id, LayerProperty::Visible(false));
        assert_eq!(action6.description(), "Set layer visibility");

        // Test batch description
        let action_batch = SetLayerPropertiesAction::new_batch(
            vec![uuid::Uuid::new_v4(), uuid::Uuid::new_v4()],
            LayerProperty::Locked(true),
        );
        assert_eq!(action_batch.description(), "Set layer lock on 2 layers");
    }

    #[test]
    fn test_nonexistent_layer() {
        let mut document = Document::new("Test");
        let fake_id = uuid::Uuid::new_v4();

        let mut action = SetLayerPropertiesAction::new(fake_id, LayerProperty::Locked(true));

        // Should not panic
        action.execute(&mut document).unwrap();
        action.rollback(&mut document).unwrap();
    }
}
