//! Set a keyframe on a layer's own transform.
//!
//! The layer analogue of the clip-instance keyframing in [`super::SetKeyframeAction`]: at the
//! current time, ensure a curve exists for each of the 7 transform properties (keyed by the
//! layer's own id) and set a keyframe there capturing the layer's current transform. This is what
//! "Add Motion Tween" does for a layer — after it, dragging the layer with the Transform tool
//! updates the keyframe at whatever time the playhead is on, and the layer tweens between them.

use crate::action::Action;
use crate::animation::{AnimationCurve, AnimationTarget, Keyframe, TransformProperty};
use crate::document::Document;
use crate::object::Transform;
use uuid::Uuid;

const TRANSFORM_PROPERTIES: &[TransformProperty] = &[
    TransformProperty::X,
    TransformProperty::Y,
    TransformProperty::Rotation,
    TransformProperty::ScaleX,
    TransformProperty::ScaleY,
    TransformProperty::SkewX,
    TransformProperty::SkewY,
];

fn prop_value(t: &Transform, prop: &TransformProperty) -> f64 {
    match prop {
        TransformProperty::X => t.x,
        TransformProperty::Y => t.y,
        TransformProperty::Rotation => t.rotation,
        TransformProperty::ScaleX => t.scale_x,
        TransformProperty::ScaleY => t.scale_y,
        TransformProperty::SkewX => t.skew_x,
        TransformProperty::SkewY => t.skew_y,
        TransformProperty::Opacity => 1.0,
    }
}

struct UndoEntry {
    target: AnimationTarget,
    old_keyframe: Option<Keyframe>,
    curve_created: bool,
    /// A start-anchor keyframe this action added (see below); removed on rollback.
    anchored_start: Option<f64>,
}

pub struct SetLayerTransformKeyframeAction {
    layer_id: Uuid,
    time: f64,
    undo: Vec<UndoEntry>,
}

impl SetLayerTransformKeyframeAction {
    pub fn new(layer_id: Uuid, time: f64) -> Self {
        Self { layer_id, time, undo: Vec::new() }
    }
}

impl Action for SetLayerTransformKeyframeAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        self.undo.clear();
        let Some(layer) = document.get_layer_mut(&self.layer_id) else {
            return Ok(());
        };
        let base = layer.layer().transform.clone();
        let anim = &mut layer.layer_mut().animation_data;

        for prop in TRANSFORM_PROPERTIES {
            let target = AnimationTarget::Object { id: self.layer_id, property: *prop };
            // Capture the layer's current transform — "keyframe the visible state". The layer's
            // transform is baked from the curves each frame, so during normal use this equals the
            // evaluated value; capturing it directly is also correct right after a tool drag.
            let base_val = prop_value(&base, prop);
            let value = base_val;

            let curve_created = anim.get_curve(&target).is_none();
            if curve_created {
                anim.set_curve(AnimationCurve::new(target.clone(), base_val));
            }

            let curve = anim.get_curve_mut(&target).unwrap();
            let old_keyframe = curve.get_keyframe_at(self.time, 0.001).cloned();

            // First keyframe past t=0: anchor one at the start with the base value, so a lone
            // keyframe doesn't Hold-extrapolate backward and shift the layer on earlier frames.
            let anchored_start = if curve_created && self.time > 0.001 {
                curve.set_keyframe(Keyframe::linear(0.0, base_val));
                Some(0.0)
            } else {
                None
            };
            curve.set_keyframe(Keyframe::linear(self.time, value));

            self.undo.push(UndoEntry { target, old_keyframe, curve_created, anchored_start });
        }
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        let Some(layer) = document.get_layer_mut(&self.layer_id) else {
            return Ok(());
        };
        let anim = &mut layer.layer_mut().animation_data;
        for entry in self.undo.drain(..).rev() {
            if entry.curve_created {
                anim.remove_curve(&entry.target);
            } else if let Some(curve) = anim.get_curve_mut(&entry.target) {
                curve.remove_keyframe(self.time, 0.001);
                if let Some(start) = entry.anchored_start {
                    curve.remove_keyframe(start, 0.001);
                }
                if let Some(old) = entry.old_keyframe {
                    curve.set_keyframe(old);
                }
            }
        }
        Ok(())
    }

    fn description(&self) -> String {
        "Set layer transform keyframe".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::Document;
    use crate::layer::{AnyLayer, LayerTrait};
    use crate::raster_layer::RasterLayer;

    fn raster_layer_doc() -> (Document, Uuid) {
        let mut doc = Document::new("t");
        let rl = RasterLayer::new("r");
        let id = rl.layer.id;
        doc.root.add_child(AnyLayer::Raster(rl));
        (doc, id)
    }

    #[test]
    fn keyframe_creates_curves_and_tweens_then_rolls_back() {
        let (mut doc, id) = raster_layer_doc();

        // Keyframe at t=0 with x=0.
        SetLayerTransformKeyframeAction::new(id, 0.0).execute(&mut doc).unwrap();

        // Move the layer to x=100 and keyframe at t=10.
        doc.get_layer_mut(&id).unwrap().transform_mut().x = 100.0;
        let mut kf10 = SetLayerTransformKeyframeAction::new(id, 10.0);
        kf10.execute(&mut doc).unwrap();

        // The X curve should now interpolate: at t=5, x = 50.
        let anim = &doc.get_layer(&id).unwrap().layer().animation_data;
        let mid = anim.eval_layer_transform(id, 5.0, &crate::object::Transform::default());
        assert!((mid.x - 50.0).abs() < 1e-6, "expected tween to 50, got {}", mid.x);

        // Rollback the t=10 keyframe: the t=5 value should fall back to the t=0 hold (0).
        kf10.rollback(&mut doc).unwrap();
        let anim = &doc.get_layer(&id).unwrap().layer().animation_data;
        let after = anim.eval_layer_transform(id, 5.0, &crate::object::Transform::default());
        assert!((after.x - 0.0).abs() < 1e-6, "expected 0 after rollback, got {}", after.x);
    }
}
