//! Add or remove a group's armature (skeleton).
//!
//! Adding an armature turns a plain group into a rigged container (`skeleton = Some(default)`);
//! removing one clears it (and all its bones). The previous skeleton is captured on execute so
//! removing an armature is fully undoable — the bones come back on undo.

use crate::action::Action;
use crate::document::Document;
use crate::layer::AnyLayer;
use crate::skeleton::Skeleton;
use uuid::Uuid;

pub struct SetArmatureAction {
    group_id: Uuid,
    /// The skeleton to set (`Some(default)` to add, `None` to remove).
    new: Option<Skeleton>,
    /// The skeleton replaced by this action, captured on execute for rollback.
    old: Option<Skeleton>,
    captured: bool,
}

impl SetArmatureAction {
    /// Add a default (empty) armature to the group.
    pub fn add(group_id: Uuid) -> Self {
        Self { group_id, new: Some(Skeleton::default()), old: None, captured: false }
    }

    /// Remove the group's armature.
    pub fn remove(group_id: Uuid) -> Self {
        Self { group_id, new: None, old: None, captured: false }
    }
}

impl Action for SetArmatureAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        let Some(AnyLayer::Group(group)) = document.get_layer_mut(&self.group_id) else {
            return Err("Armature target is not a group".to_string());
        };
        if !self.captured {
            self.old = group.skeleton.clone();
            self.captured = true;
        }
        group.skeleton = self.new.clone();
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        if let Some(AnyLayer::Group(group)) = document.get_layer_mut(&self.group_id) {
            group.skeleton = self.old.clone();
        }
        Ok(())
    }

    fn description(&self) -> String {
        if self.new.is_some() { "Add armature".to_string() } else { "Remove armature".to_string() }
    }
}
