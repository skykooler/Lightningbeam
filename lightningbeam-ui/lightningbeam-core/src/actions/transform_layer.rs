//! Transform layer action
//!
//! Spatial transform (move / scale / rotate / skew) of a whole layer via its own
//! `Layer::transform`. The layer analogue of [`super::TransformClipInstancesAction`], which
//! transforms clip instances. Like that action, if the layer already has an animation curve for a
//! transform property, the keyframe at the current time is updated too — so dragging a layer that
//! is animated edits the animation rather than a dead base value.

use crate::action::Action;
use crate::animation::{AnimationTarget, Keyframe, TransformProperty};
use crate::document::Document;
use crate::object::Transform;
use uuid::Uuid;

pub struct TransformLayerAction {
    layer_id: Uuid,
    /// Current time, for updating an existing transform keyframe.
    time: f64,
    old_transform: Transform,
    new_transform: Transform,
}

impl TransformLayerAction {
    pub fn new(layer_id: Uuid, time: f64, old_transform: Transform, new_transform: Transform) -> Self {
        Self { layer_id, time, old_transform, new_transform }
    }
}

/// If a curve exists for a transform property, update its keyframe at `time`; otherwise do
/// nothing (an un-animated layer keeps just its base transform).
fn update_keyframes(
    animation_data: &mut crate::animation::AnimationData,
    layer_id: Uuid,
    transform: &Transform,
    time: f64,
) {
    let props = [
        (TransformProperty::X, transform.x),
        (TransformProperty::Y, transform.y),
        (TransformProperty::Rotation, transform.rotation),
        (TransformProperty::ScaleX, transform.scale_x),
        (TransformProperty::ScaleY, transform.scale_y),
        (TransformProperty::SkewX, transform.skew_x),
        (TransformProperty::SkewY, transform.skew_y),
    ];
    for (property, value) in props {
        let target = AnimationTarget::Object { id: layer_id, property };
        if let Some(curve) = animation_data.get_curve_mut(&target) {
            curve.set_keyframe(Keyframe::linear(time, value));
        }
    }
}

impl TransformLayerAction {
    fn apply(&self, document: &mut Document, transform: &Transform) {
        if let Some(layer) = document.get_layer_mut(&self.layer_id) {
            layer.layer_mut().transform = transform.clone();
            update_keyframes(&mut layer.layer_mut().animation_data, self.layer_id, transform, self.time);
        }
    }
}

impl Action for TransformLayerAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        self.apply(document, &self.new_transform.clone());
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        self.apply(document, &self.old_transform.clone());
        Ok(())
    }

    fn description(&self) -> String {
        "Transform layer".to_string()
    }
}
