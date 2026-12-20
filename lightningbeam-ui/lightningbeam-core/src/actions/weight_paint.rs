//! Undoable weight-paint stroke: replace a raster cel's per-bone influence map.
//!
//! Weight painting (phase 2b) edits the single-channel `bone_weights` map of a specific raster
//! keyframe (cel). A whole stroke is committed as one action holding the before/after buffers, so
//! undo/redo restores the exact prior influence (including "no map existed" via `Option`).

use crate::action::Action;
use crate::document::Document;
use crate::layer::AnyLayer;
use uuid::Uuid;

pub struct WeightPaintAction {
    layer_id: Uuid,
    keyframe_id: Uuid,
    bone_id: Uuid,
    /// The bone's weight map before the stroke (`None` = the cel had no map for this bone).
    before: Option<Vec<u8>>,
    /// The bone's weight map after the stroke.
    after: Vec<u8>,
}

impl WeightPaintAction {
    pub fn new(
        layer_id: Uuid,
        keyframe_id: Uuid,
        bone_id: Uuid,
        before: Option<Vec<u8>>,
        after: Vec<u8>,
    ) -> Self {
        Self { layer_id, keyframe_id, bone_id, before, after }
    }

    fn set_map(&self, document: &mut Document, map: Option<&Vec<u8>>) {
        if let Some(AnyLayer::Raster(rl)) = document.get_layer_mut(&self.layer_id) {
            if let Some(kf) = rl.keyframes.iter_mut().find(|k| k.id == self.keyframe_id) {
                match map {
                    Some(m) => {
                        kf.bone_weights.insert(self.bone_id, m.clone());
                    }
                    None => {
                        kf.bone_weights.remove(&self.bone_id);
                    }
                }
                kf.dirty = true;
            }
        }
    }
}

impl Action for WeightPaintAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        self.set_map(document, Some(&self.after));
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        self.set_map(document, self.before.as_ref());
        Ok(())
    }

    fn description(&self) -> String {
        "Paint weights".to_string()
    }
}
