//! Create a bone in a group's skeleton.
//!
//! Adds a bone to the armature group's `Skeleton`, creating the `Skeleton` itself if the group
//! didn't have one yet (so the first bone drawn with the Bone tool turns a plain group into an
//! armature). Rollback removes the bone and, if this action created the skeleton, clears it.

use crate::action::Action;
use crate::document::Document;
use crate::layer::AnyLayer;
use crate::skeleton::{Bone, Skeleton};
use uuid::Uuid;

pub struct BoneCreateAction {
    group_id: Uuid,
    bone: Bone,
    /// True if this action created the group's skeleton (so rollback removes it).
    created_skeleton: bool,
}

impl BoneCreateAction {
    pub fn new(group_id: Uuid, bone: Bone) -> Self {
        Self { group_id, bone, created_skeleton: false }
    }

    /// The id of the bone this action will create (useful for selecting it after execute).
    pub fn bone_id(&self) -> Uuid {
        self.bone.id
    }
}

impl Action for BoneCreateAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        let Some(AnyLayer::Group(group)) = document.get_layer_mut(&self.group_id) else {
            return Err("Bone target is not a group".to_string());
        };
        if group.skeleton.is_none() {
            group.skeleton = Some(Skeleton::default());
            self.created_skeleton = true;
        }
        group.skeleton.as_mut().unwrap().bones.push(self.bone.clone());
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        if let Some(AnyLayer::Group(group)) = document.get_layer_mut(&self.group_id) {
            if self.created_skeleton {
                group.skeleton = None;
            } else if let Some(skel) = group.skeleton.as_mut() {
                skel.bones.retain(|b| b.id != self.bone.id);
            }
        }
        Ok(())
    }

    fn description(&self) -> String {
        "Create bone".to_string()
    }
}
