//! Set the transform of a single raster keyframe (cel).
//!
//! A raster layer animates its transform stepwise per keyframe (the Flash cel model): each
//! `RasterKeyframe` carries its own transform, and the layer's effective transform is that of the
//! cel at-or-before the current time. Transforming a raster layer therefore edits one cel's
//! transform — this action — rather than a layer-wide value, so the edit only affects that cel's
//! span.

use crate::action::Action;
use crate::document::Document;
use crate::layer::AnyLayer;
use crate::object::Transform;
use uuid::Uuid;

pub struct SetRasterKeyframeTransformAction {
    layer_id: Uuid,
    keyframe_id: Uuid,
    old_transform: Transform,
    new_transform: Transform,
}

impl SetRasterKeyframeTransformAction {
    pub fn new(layer_id: Uuid, keyframe_id: Uuid, old_transform: Transform, new_transform: Transform) -> Self {
        Self { layer_id, keyframe_id, old_transform, new_transform }
    }

    fn set(&self, document: &mut Document, t: &Transform) {
        if let Some(AnyLayer::Raster(rl)) = document.get_layer_mut(&self.layer_id) {
            if let Some(kf) = rl.keyframes.iter_mut().find(|k| k.id == self.keyframe_id) {
                kf.transform = t.clone();
            }
        }
    }
}

impl Action for SetRasterKeyframeTransformAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        self.set(document, &self.new_transform.clone());
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        self.set(document, &self.old_transform.clone());
        Ok(())
    }

    fn description(&self) -> String {
        "Transform cel".to_string()
    }
}
