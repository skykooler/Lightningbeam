//! Skeleton (bones) for a group layer.
//!
//! A `Skeleton` is an optional property of a `GroupLayer` (Moho-style container): a rigged group
//! deforms the layers inside it. A `Bone` is a keyframed transform with a parent bone — its local
//! origin **is its joint**, so `Transform::to_affine()` (origin pivot) yields
//! `translate(joint) * rotate(angle)`, i.e. rotation about the joint. Bones are animated exactly
//! like layers/clip instances: their curves live in the armature group's `AnimationData`, keyed by
//! the bone's uuid (see [`AnimationData::eval_object_transform`]).
//!
//! Phase 2a: bones exist, pose (FK), and animate. They don't deform pixels yet — per-pixel
//! weight-blend skinning is phase 2b/2c, which will additionally use each bone's rest world and
//! `delta = world_posed * world_rest.inverse()`.

use crate::animation::AnimationData;
use crate::object::Transform;
use kurbo::Affine;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

/// A single bone in a skeleton.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Bone {
    pub id: Uuid,
    pub name: String,
    /// Parent bone id; `None` for a root bone.
    pub parent: Option<Uuid>,
    /// Rest pose relative to the parent joint. `(x, y)` is the joint offset from the parent joint,
    /// `rotation` the bone angle (degrees). Animated via curves keyed by `id`.
    pub rest: Transform,
    /// Bone length in document pixels — presentational only (draws the tip, drives hit-testing).
    pub length: f64,
    /// The bone's posed world affine, filled by the per-frame bake so the stage/info panel read a
    /// stable value. Not serialized.
    #[serde(skip)]
    pub posed_world: Option<Affine>,
}

impl Bone {
    pub fn new(name: impl Into<String>, parent: Option<Uuid>, rest: Transform, length: f64) -> Self {
        Self {
            id: Uuid::new_v4(),
            name: name.into(),
            parent,
            rest,
            length,
            posed_world: None,
        }
    }

    /// The bone's tip in its own local space (`length` along +X from the joint at the origin).
    pub fn local_tip(&self) -> kurbo::Point {
        kurbo::Point::new(self.length, 0.0)
    }
}

/// A skeleton: a flat list of bones forming a tree via `Bone::parent`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Skeleton {
    pub bones: Vec<Bone>,
}

impl Skeleton {
    pub fn bone(&self, id: Uuid) -> Option<&Bone> {
        self.bones.iter().find(|b| b.id == id)
    }

    pub fn bone_mut(&mut self, id: Uuid) -> Option<&mut Bone> {
        self.bones.iter_mut().find(|b| b.id == id)
    }

    /// Direct children of `id`.
    pub fn children_of(&self, id: Uuid) -> impl Iterator<Item = &Bone> {
        self.bones.iter().filter(move |b| b.parent == Some(id))
    }

    /// Root bones (no parent).
    pub fn roots(&self) -> impl Iterator<Item = &Bone> {
        self.bones.iter().filter(|b| b.parent.is_none())
    }

    /// Compute every bone's posed world affine at `time`, evaluating each bone's animated local
    /// transform from `anim` (curves keyed by bone id) and composing down the parent chain:
    /// `world(bone) = world(parent) * local_posed(bone).to_affine()`.
    ///
    /// Robust to bad `parent` links (missing/cyclic parents fall back to identity so a malformed
    /// skeleton can't hang the renderer).
    pub fn compute_world(&self, time: f64, anim: &AnimationData) -> HashMap<Uuid, Affine> {
        self.compute_world_with(time, anim, &HashMap::new())
    }

    /// Like [`Self::compute_world`], but bones listed in `overrides` use the given local transform
    /// instead of their animated value. Used to preview an in-progress pose (the dragged bone plus
    /// its descendants) without mutating any curves.
    pub fn compute_world_with(
        &self,
        time: f64,
        anim: &AnimationData,
        overrides: &HashMap<Uuid, Transform>,
    ) -> HashMap<Uuid, Affine> {
        let mut world: HashMap<Uuid, Affine> = HashMap::with_capacity(self.bones.len());
        for bone in &self.bones {
            self.world_of(bone.id, time, anim, overrides, &mut world, 0);
        }
        world
    }

    fn world_of(
        &self,
        id: Uuid,
        time: f64,
        anim: &AnimationData,
        overrides: &HashMap<Uuid, Transform>,
        cache: &mut HashMap<Uuid, Affine>,
        depth: usize,
    ) -> Affine {
        if let Some(w) = cache.get(&id) {
            return *w;
        }
        // Depth guard against a cyclic parent chain.
        if depth > self.bones.len() {
            return Affine::IDENTITY;
        }
        let Some(bone) = self.bone(id) else {
            return Affine::IDENTITY;
        };
        let local = match overrides.get(&id) {
            Some(t) => t.to_affine(),
            None => anim.eval_object_transform(id, time, &bone.rest).to_affine(),
        };
        let parent_world = match bone.parent {
            Some(pid) => self.world_of(pid, time, anim, overrides, cache, depth + 1),
            None => Affine::IDENTITY,
        };
        let world = parent_world * local;
        cache.insert(id, world);
        world
    }

    /// Every bone's **rest** (bind-pose) world affine — the pose the weights were painted against.
    /// Composes `bone.rest` down the parent chain with no animation. 2c skinning uses each bone's
    /// `delta = posed_world * rest_world.inverse()` to move painted pixels.
    pub fn compute_rest_world(&self) -> HashMap<Uuid, Affine> {
        self.compute_world_with(0.0, &AnimationData::new(), &HashMap::new())
    }

    /// The animated local transform of a bone at `time` (its curves, falling back to rest).
    pub fn local_posed(&self, id: Uuid, time: f64, anim: &AnimationData) -> Transform {
        match self.bone(id) {
            Some(b) => anim.eval_object_transform(id, time, &b.rest),
            None => Transform::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::animation::{AnimationCurve, AnimationTarget, Keyframe, TransformProperty};

    #[test]
    fn compute_world_composes_the_chain_at_rest() {
        // root at (10,0), child offset (5,0) from root's joint.
        let mut skel = Skeleton::default();
        let root = Bone::new("root", None, Transform { x: 10.0, ..Transform::default() }, 5.0);
        let root_id = root.id;
        let child = Bone::new("child", Some(root_id), Transform { x: 5.0, ..Transform::default() }, 5.0);
        let child_id = child.id;
        skel.bones.push(root);
        skel.bones.push(child);

        let anim = AnimationData::new();
        let world = skel.compute_world(0.0, &anim);
        // Child world joint = root(10) * child(5) => translate (15, 0).
        let cw = world[&child_id];
        let p = cw * kurbo::Point::new(0.0, 0.0);
        assert!((p.x - 15.0).abs() < 1e-9 && p.y.abs() < 1e-9, "child joint at (15,0), got {p:?}");
    }

    #[test]
    fn posing_the_root_moves_the_child() {
        let mut skel = Skeleton::default();
        let root = Bone::new("root", None, Transform::default(), 10.0);
        let root_id = root.id;
        // child joint is 10px out along the root.
        let child = Bone::new("child", Some(root_id), Transform { x: 10.0, ..Transform::default() }, 10.0);
        let child_id = child.id;
        skel.bones.push(root);
        skel.bones.push(child);

        // Animate the root's rotation to 90° at t=0.
        let mut anim = AnimationData::new();
        let mut curve = AnimationCurve::new(
            AnimationTarget::Object { id: root_id, property: TransformProperty::Rotation },
            0.0,
        );
        curve.set_keyframe(Keyframe::linear(0.0, 90.0));
        anim.set_curve(curve);

        let world = skel.compute_world(0.0, &anim);
        // Root rotated 90° about origin → child joint (was at +10 X) swings to +10 Y.
        let p = world[&child_id] * kurbo::Point::new(0.0, 0.0);
        assert!(p.x.abs() < 1e-6 && (p.y - 10.0).abs() < 1e-6, "child joint should swing to (0,10), got {p:?}");
    }
}
