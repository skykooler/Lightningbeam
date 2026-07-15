//! Add a blank raster keyframe at the playhead (the explicit "New Keyframe" command
//! for raster layers — mirrors `SetKeyframeAction` for vector, but inserts an empty
//! cel rather than copying the current graph).

use crate::action::Action;
use crate::document::Document;
use crate::layer::AnyLayer;
use uuid::Uuid;

pub struct AddRasterKeyframeAction {
    layer_id: Uuid,
    time: f64,
    width: u32,
    height: u32,
    /// When true, copy the previous keyframe's pixels instead of inserting a blank cel.
    duplicate: bool,
    /// Id of the keyframe created by the last `execute` (so `rollback` can remove
    /// exactly that one). `None` if a keyframe already existed at `time` (no-op).
    created_id: Option<Uuid>,
}

impl AddRasterKeyframeAction {
    /// A blank cel at `time`.
    pub fn new(layer_id: Uuid, time: f64, width: u32, height: u32) -> Self {
        Self { layer_id, time, width, height, duplicate: false, created_id: None }
    }

    /// A cel at `time` duplicating the previous keyframe's pixels (falls back to blank if there's
    /// nothing before `time`).
    pub fn new_duplicate(layer_id: Uuid, time: f64, width: u32, height: u32) -> Self {
        Self { layer_id, time, width, height, duplicate: true, created_id: None }
    }
}

impl Action for AddRasterKeyframeAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        let layer = document
            .get_layer_mut(&self.layer_id)
            .ok_or_else(|| format!("Layer {} not found", self.layer_id))?;
        let rl = match layer {
            AnyLayer::Raster(rl) => rl,
            _ => return Err("Not a raster layer".to_string()),
        };
        // Inserts a cel only if one doesn't already exist at this time. Duplicate mode copies the
        // previous keyframe's pixels, falling back to blank when there's nothing to copy.
        self.created_id = if self.duplicate {
            rl.insert_duplicate_keyframe_at(self.time)
                .or_else(|| rl.insert_blank_keyframe_at(self.time, self.width, self.height))
        } else {
            rl.insert_blank_keyframe_at(self.time, self.width, self.height)
        };
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        if let Some(id) = self.created_id.take() {
            if let Some(AnyLayer::Raster(rl)) = document.get_layer_mut(&self.layer_id) {
                rl.remove_keyframe(id);
            }
        }
        Ok(())
    }

    fn description(&self) -> String {
        "New keyframe".to_string()
    }
}
