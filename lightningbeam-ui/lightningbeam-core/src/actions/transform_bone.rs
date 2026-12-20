//! Pose a bone: keyframe its animated local transform.
//!
//! Skeletal animation is keyframe-and-tween, so posing a bone always writes a keyframe (unlike the
//! cel-based raster layer transform). The bone's `rest` is its bind pose and is never changed here;
//! posing animates the bone's local transform via curves keyed by the bone id, stored in the
//! armature group's `AnimationData`. The first keyframe past t=0 anchors a keyframe at t=0 with the
//! rest value, so earlier frames stay at rest rather than Hold-extrapolating the new pose backward.

use crate::action::Action;
use crate::animation::{AnimationCurve, AnimationTarget, Keyframe, TransformProperty};
use crate::document::Document;
use crate::layer::AnyLayer;
use crate::object::Transform;
use uuid::Uuid;

const PROPS: &[TransformProperty] = &[
    TransformProperty::X,
    TransformProperty::Y,
    TransformProperty::Rotation,
    TransformProperty::ScaleX,
    TransformProperty::ScaleY,
    TransformProperty::SkewX,
    TransformProperty::SkewY,
];

fn prop(t: &Transform, p: &TransformProperty) -> f64 {
    match p {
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
    anchored_start: bool,
}

pub struct TransformBoneAction {
    group_id: Uuid,
    bone_id: Uuid,
    time: f64,
    /// The bone's animated local transform at pose-start (the undo value / earlier-frame anchor).
    old: Transform,
    /// The posed local transform to keyframe at `time`.
    new: Transform,
    undo: Vec<UndoEntry>,
}

impl TransformBoneAction {
    pub fn new(group_id: Uuid, bone_id: Uuid, time: f64, old: Transform, new: Transform) -> Self {
        Self { group_id, bone_id, time, old, new, undo: Vec::new() }
    }
}

impl Action for TransformBoneAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        self.undo.clear();
        let Some(AnyLayer::Group(group)) = document.get_layer_mut(&self.group_id) else {
            return Err("Bone target is not a group".to_string());
        };
        let anim = &mut group.layer.animation_data;

        for p in PROPS {
            let target = AnimationTarget::Object { id: self.bone_id, property: *p };
            let old_val = prop(&self.old, p);
            let new_val = prop(&self.new, p);

            let curve_created = anim.get_curve(&target).is_none();
            if curve_created {
                anim.set_curve(AnimationCurve::new(target.clone(), old_val));
            }
            let curve = anim.get_curve_mut(&target).unwrap();
            let old_keyframe = curve.get_keyframe_at(self.time, 0.001).cloned();

            // Anchor earlier frames at the pre-pose value on the first keyframe past t=0.
            let anchored_start = if curve_created && self.time > 0.001 {
                curve.set_keyframe(Keyframe::linear(0.0, old_val));
                true
            } else {
                false
            };
            curve.set_keyframe(Keyframe::linear(self.time, new_val));

            self.undo.push(UndoEntry { target, old_keyframe, curve_created, anchored_start });
        }
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        let Some(AnyLayer::Group(group)) = document.get_layer_mut(&self.group_id) else {
            return Ok(());
        };
        let anim = &mut group.layer.animation_data;
        for entry in self.undo.drain(..).rev() {
            if entry.curve_created {
                anim.remove_curve(&entry.target);
            } else if let Some(curve) = anim.get_curve_mut(&entry.target) {
                curve.remove_keyframe(self.time, 0.001);
                if entry.anchored_start {
                    curve.remove_keyframe(0.0, 0.001);
                }
                if let Some(old) = entry.old_keyframe {
                    curve.set_keyframe(old);
                }
            }
        }
        Ok(())
    }

    fn description(&self) -> String {
        "Pose bone".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layer::{AnyLayer, GroupLayer};
    use crate::skeleton::Bone;

    fn group_with_bone() -> (Document, Uuid, Uuid) {
        let mut doc = Document::new("t");
        let mut group = GroupLayer::new("armature");
        let gid = group.layer.id;
        let bone = Bone::new("b", None, Transform::default(), 20.0);
        let bid = bone.id;
        group.skeleton = Some(crate::skeleton::Skeleton { bones: vec![bone] });
        doc.root.add_child(AnyLayer::Group(group));
        (doc, gid, bid)
    }

    #[test]
    fn posing_at_t60_leaves_earlier_frames_at_rest_and_rolls_back() {
        let (mut doc, gid, bid) = group_with_bone();
        let rest = Transform::default();
        let posed = Transform { rotation: 45.0, ..Transform::default() };

        let mut action = TransformBoneAction::new(gid, bid, 60.0, rest.clone(), posed.clone());
        action.execute(&mut doc).unwrap();

        // Evaluate the bone's animated local via the group's animation_data.
        let anim = match doc.get_layer(&gid).unwrap() {
            AnyLayer::Group(g) => &g.layer.animation_data,
            _ => unreachable!(),
        };
        // The anchor at t=0 keeps frame 1 near rest (it tweens 0->45 over 0..60, so ~0.75°),
        // NOT the 45° it would Hold-extrapolate to without the anchor.
        assert!((anim.eval_object_transform(bid, 1.0, &rest).rotation) < 2.0, "frame 1 near rest, tweening");
        assert!((anim.eval_object_transform(bid, 60.0, &rest).rotation - 45.0).abs() < 1e-6, "frame 60 posed");

        action.rollback(&mut doc).unwrap();
        let anim = match doc.get_layer(&gid).unwrap() {
            AnyLayer::Group(g) => &g.layer.animation_data,
            _ => unreachable!(),
        };
        assert!(!anim.has_object_transform(bid), "rollback removes the auto-created curves");
    }
}
