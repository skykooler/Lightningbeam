//! Set a raster keyframe's tween mode (Hold vs Motion).
//!
//! "Add Motion Tween" on a raster layer sets the active cel's `tween_after` to
//! [`TweenType::Motion`], so its transform interpolates toward the next cel's transform instead of
//! holding stepwise.

use crate::action::Action;
use crate::document::Document;
use crate::layer::AnyLayer;
use crate::raster_layer::TweenType;
use uuid::Uuid;

pub struct SetRasterKeyframeTweenAction {
    layer_id: Uuid,
    keyframe_id: Uuid,
    new_tween: TweenType,
    old_tween: Option<TweenType>,
}

impl SetRasterKeyframeTweenAction {
    pub fn new(layer_id: Uuid, keyframe_id: Uuid, new_tween: TweenType) -> Self {
        Self { layer_id, keyframe_id, new_tween, old_tween: None }
    }

    fn set(&self, document: &mut Document, tween: TweenType) {
        if let Some(AnyLayer::Raster(rl)) = document.get_layer_mut(&self.layer_id) {
            if let Some(kf) = rl.keyframes.iter_mut().find(|k| k.id == self.keyframe_id) {
                kf.tween_after = tween;
            }
        }
    }
}

impl Action for SetRasterKeyframeTweenAction {
    fn execute(&mut self, document: &mut Document) -> Result<(), String> {
        self.old_tween = match document.get_layer(&self.layer_id) {
            Some(AnyLayer::Raster(rl)) => rl
                .keyframes
                .iter()
                .find(|k| k.id == self.keyframe_id)
                .map(|k| k.tween_after),
            _ => None,
        };
        self.set(document, self.new_tween);
        Ok(())
    }

    fn rollback(&mut self, document: &mut Document) -> Result<(), String> {
        if let Some(old) = self.old_tween {
            self.set(document, old);
        }
        Ok(())
    }

    fn description(&self) -> String {
        "Set cel tween".to_string()
    }
}
