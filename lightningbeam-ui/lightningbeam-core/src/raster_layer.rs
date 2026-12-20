//! Raster (pixel-buffer) layer for Lightningbeam
//!
//! Each keyframe holds a PNG-compressed pixel buffer stored in the .beam ZIP
//! under `media/raster/<uuid>.png`. A brush engine renders dabs along strokes
//! and the resulting RGBA image is composited into the Vello scene.

use crate::brush_settings::BrushSettings;
use crate::layer::{Layer, LayerTrait, LayerType};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How a raster stroke blends onto the layer buffer
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RasterBlendMode {
    /// Normal alpha-compositing (paint over)
    Normal,
    /// Erase pixels (reduce alpha)
    Erase,
    /// Smudge / blend surrounding pixels
    Smudge,
    /// Clone stamp: copy pixels from a source region
    CloneStamp,
    /// Healing brush: color-corrected clone stamp (preserves source texture, shifts color to match destination)
    Healing,
    /// Pattern stamp: paint with a repeating procedural tile pattern
    PatternStamp,
    /// Dodge / Burn: lighten (dodge) or darken (burn) existing pixels
    DodgeBurn,
    /// Sponge: saturate or desaturate existing pixels
    Sponge,
    /// Blur / Sharpen: soften or crisp up existing pixels
    BlurSharpen,
}

impl Default for RasterBlendMode {
    fn default() -> Self {
        Self::Normal
    }
}

impl RasterBlendMode {
    /// Returns false for blend modes that operate on existing pixels and don't
    /// use the brush color at all (clone, heal, dodge/burn, sponge).
    /// Used by brush_engine.rs to decide whether color_a should be 1.0 or stroke.color[3].
    pub fn uses_brush_color(self) -> bool {
        !matches!(self, Self::CloneStamp | Self::Healing | Self::DodgeBurn | Self::Sponge | Self::BlurSharpen)
    }
}

/// A single point along a stroke
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StrokePoint {
    pub x: f32,
    pub y: f32,
    /// Pen/tablet pressure 0.0–1.0 (mouse uses 0.5)
    pub pressure: f32,
    /// Pen tilt X in radians
    pub tilt_x: f32,
    /// Pen tilt Y in radians
    pub tilt_y: f32,
    /// Seconds elapsed since start of this stroke
    pub timestamp: f64,
}

/// Record of a single brush stroke applied to a keyframe
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StrokeRecord {
    pub brush_settings: BrushSettings,
    /// RGBA linear color [r, g, b, a]
    pub color: [f32; 4],
    pub blend_mode: RasterBlendMode,
    /// Generic tool parameters — encoding depends on blend_mode:
    /// - CloneStamp / Healing: [offset_x, offset_y, 0, 0]
    /// - PatternStamp:         [pattern_type, pattern_scale, 0, 0]
    /// - DodgeBurn / Sponge:   [mode, 0, 0, 0]
    /// - all others:           [0, 0, 0, 0]
    #[serde(default)]
    pub tool_params: [f32; 4],
    pub points: Vec<StrokePoint>,
}

/// Specifies how a raster keyframe transitions to the next one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TweenType {
    /// Hold the cel's state (pixels + transform) until the next keyframe — stepwise.
    Hold,
    /// Motion tween: the pixels are held, but the cel's *transform* interpolates smoothly toward
    /// the next keyframe's transform, so the drawing slides / rotates / scales between the two.
    Motion,
}

impl Default for TweenType {
    fn default() -> Self {
        Self::Hold
    }
}

/// A low-res decoded RGBA proxy of a keyframe's pixels, shown while the full-res
/// buffer pages in from the container so cold scrubs don't flash blank.
#[derive(Clone, Debug)]
pub struct RasterProxy {
    pub width: u32,
    pub height: u32,
    /// RGBA, `width * height * 4` bytes.
    pub pixels: Vec<u8>,
}

/// Source of globally-unique [`BoneWeights`] revisions.
static NEXT_WEIGHTS_REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn next_weights_revision() -> u64 {
    NEXT_WEIGHTS_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// A cel's per-bone weight maps (bone id → single-channel `width * height` map), with a
/// **revision** that changes whenever the maps may have changed.
///
/// It reads like the `HashMap` it wraps. Any *mutable* access (`insert`, `remove`, `entry`,
/// `values_mut`, …) goes through `DerefMut`, which gives the map a fresh revision, so no mutation
/// path can forget to signal a change. Revisions come from one global counter, so two different
/// contents never share one — even if the whole value is replaced — which makes the revision a
/// safe cache key for anything derived from the weights (the skinning mesh).
#[derive(Clone, Debug)]
pub struct BoneWeights {
    maps: std::collections::HashMap<Uuid, Vec<u8>>,
    revision: u64,
}

impl BoneWeights {
    /// Identifies this exact content; changes on any mutable access.
    pub fn revision(&self) -> u64 {
        self.revision
    }
}

impl Default for BoneWeights {
    fn default() -> Self {
        Self { maps: std::collections::HashMap::new(), revision: next_weights_revision() }
    }
}

impl From<std::collections::HashMap<Uuid, Vec<u8>>> for BoneWeights {
    fn from(maps: std::collections::HashMap<Uuid, Vec<u8>>) -> Self {
        Self { maps, revision: next_weights_revision() }
    }
}

impl std::ops::Deref for BoneWeights {
    type Target = std::collections::HashMap<Uuid, Vec<u8>>;
    fn deref(&self) -> &Self::Target {
        &self.maps
    }
}

impl std::ops::DerefMut for BoneWeights {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.revision = next_weights_revision();
        &mut self.maps
    }
}

/// A single keyframe of a raster layer
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RasterKeyframe {
    /// Unique ID for this keyframe (used as pixel-cache key)
    pub id: Uuid,
    /// Time position in seconds
    pub time: f64,
    pub width: u32,
    pub height: u32,
    /// Stroke history (for potential replay / future non-destructive editing)
    pub stroke_log: Vec<StrokeRecord>,
    pub tween_after: TweenType,
    /// The layer's transform for this cel (position / rotation / scale / skew), pivoting about
    /// the document centre. A raster layer's effective transform is the transform of the keyframe
    /// at-or-before the current time (stepwise / hold), so a transform edit only affects that
    /// cel's span. `#[serde(default)]` keeps older `.beam` files loading.
    #[serde(default)]
    pub transform: crate::object::Transform,
    /// Raw RGBA pixel buffer (width × height × 4 bytes).
    ///
    /// This is the working in-memory representation used by the brush engine and renderer.
    /// NOT serialized to the document JSON — populated from the ZIP's PNG on load,
    /// and encoded back to PNG on save.  An empty Vec means the canvas is blank (transparent).
    #[serde(skip)]
    pub raw_pixels: Vec<u8>,
    /// Set to `true` whenever `raw_pixels` changes so the GPU texture cache can re-upload.
    /// Always `true` after load; cleared by the renderer after uploading.
    #[serde(skip, default = "default_true")]
    pub texture_dirty: bool,
    /// Phase 3 paging: the keyframe's pixels live in the container and must be
    /// faulted in (`raw_pixels` empty *and* this true ⇒ page in from the store).
    /// A *new* keyframe is `false` (intentionally blank/resident, nothing to load);
    /// set true on load and again when evicted. Never serialized.
    #[serde(skip)]
    pub needs_fault_in: bool,
    /// Phase 3a eviction: set `true` whenever user editing mutates `raw_pixels`
    /// (brush, fill, paint-bucket, floating-selection commit/lift, undo/redo of
    /// those). A dirty keyframe's current pixels are NOT yet persisted in the
    /// container, so it must NEVER be evicted (doing so would silently lose the
    /// unsaved edit). Cleared on a successful save. Never serialized.
    #[serde(skip)]
    pub dirty: bool,
    /// Phase 3a-3: low-res proxy decoded from the container on load, rendered while
    /// the full pixels page in (removes the cold-scrub blank flash). `None` if the
    /// keyframe has no persisted proxy yet (new/unsaved, or pre-proxy project).
    #[serde(skip)]
    pub proxy: Option<RasterProxy>,
    /// Per-bone influence weight maps for skeletal skinning (phase 2b). One single-channel
    /// (`u8`, 0..=255) map per bone id, each `width * height` in this cel's **local** pixel space
    /// so the weights move with the art. Painted with the brush tools in weight-paint mode and
    /// normalized across bones at deform time (2c). Bulk binary — persisted alongside the pixels in
    /// the container, never in the document JSON.
    #[serde(skip)]
    pub bone_weights: BoneWeights,
}

fn default_true() -> bool { true }

/// Linear interpolation between two transforms, component-wise, for motion tweens.
fn lerp_transform(a: &crate::object::Transform, b: &crate::object::Transform, t: f64) -> crate::object::Transform {
    let l = |x: f64, y: f64| x + (y - x) * t;
    crate::object::Transform {
        x: l(a.x, b.x),
        y: l(a.y, b.y),
        rotation: l(a.rotation, b.rotation),
        scale_x: l(a.scale_x, b.scale_x),
        scale_y: l(a.scale_y, b.scale_y),
        skew_x: l(a.skew_x, b.skew_x),
        skew_y: l(a.skew_y, b.skew_y),
    }
}

impl RasterKeyframe {
    /// Returns true when the pixel buffer has been initialised (non-blank).
    pub fn has_pixels(&self) -> bool {
        !self.raw_pixels.is_empty()
    }

    pub fn new(time: f64, width: u32, height: u32) -> Self {
        let id = Uuid::new_v4();
        Self {
            id,
            time,
            width,
            height,
            stroke_log: Vec::new(),
            tween_after: TweenType::Hold,
            transform: crate::object::Transform::default(),
            raw_pixels: Vec::new(),
            texture_dirty: true,
            needs_fault_in: false,
            dirty: false,
            proxy: None,
            bone_weights: BoneWeights::default(),
        }
    }

    /// The influence-weight map for `bone_id` (single channel, `width * height`, 0..=255), or
    /// `None` if this cel has never been weight-painted for that bone.
    pub fn weight_map(&self, bone_id: Uuid) -> Option<&[u8]> {
        self.bone_weights.get(&bone_id).map(|v| v.as_slice())
    }

    /// The influence-weight map for `bone_id`, creating a zero-filled (`width * height`) map if this
    /// cel had none. Used by the weight-paint brush to accumulate influence.
    pub fn weight_map_mut(&mut self, bone_id: Uuid) -> &mut Vec<u8> {
        let len = (self.width as usize) * (self.height as usize);
        self.bone_weights.entry(bone_id).or_insert_with(|| vec![0u8; len])
    }

    /// True if any bone has a weight map painted on this cel.
    pub fn has_weights(&self) -> bool {
        self.bone_weights.values().any(|m| m.iter().any(|&w| w != 0))
    }

    /// Change the canvas to `(new_w, new_h)`. `Scale` resamples the content (Lanczos3) to fill the
    /// new size; `Canvas` keeps the content at native resolution anchored top-left, padding with
    /// transparent (expand) or trimming (crop). No-op if the size is unchanged. If pixels aren't
    /// resident the buffer is left empty and only the declared size changes — the caller must fault
    /// pixels in first (a later load would otherwise mismatch the new size).
    pub fn resize_to(&mut self, new_w: u32, new_h: u32, mode: RasterResizeMode) {
        if new_w == 0 || new_h == 0 || (self.width == new_w && self.height == new_h) {
            return;
        }
        // Resample/recanvas the buffer only when pixels are resident. A blank keyframe (no content
        // and no store row) just takes the new declared size — there's nothing to corrupt. Paged-out
        // keyframes are loaded by the caller (ResizeRasterLayerAction) before this runs.
        if !self.raw_pixels.is_empty() {
            let old = std::mem::take(&mut self.raw_pixels);
            self.raw_pixels = match mode {
                RasterResizeMode::Scale => match image::RgbaImage::from_raw(self.width, self.height, old) {
                    Some(img) => image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Lanczos3).into_raw(),
                    None => vec![0u8; (new_w as usize) * (new_h as usize) * 4],
                },
                RasterResizeMode::Canvas => {
                    // Copy the old pixels into a transparent new buffer, anchored top-left (matching
                    // the raster's (0,0) document anchor); right/bottom is padded or trimmed.
                    let mut buf = vec![0u8; (new_w as usize) * (new_h as usize) * 4];
                    let copy_w = self.width.min(new_w) as usize;
                    let copy_h = self.height.min(new_h) as usize;
                    let (ow, nw) = (self.width as usize, new_w as usize);
                    for y in 0..copy_h {
                        let src = y * ow * 4;
                        let dst = y * nw * 4;
                        buf[dst..dst + copy_w * 4].copy_from_slice(&old[src..src + copy_w * 4]);
                    }
                    buf
                }
            };
            self.proxy = None; // invalidate any downsampled proxy
        }
        // Resample each bone weight map to the new size so it stays aligned with the pixels (single
        // channel; nearest/Lanczos as for pixels). Maps that don't match the old dims are dropped.
        if !self.bone_weights.is_empty() {
            let (ow, oh) = (self.width, self.height);
            for map in self.bone_weights.values_mut() {
                if map.len() != (ow as usize) * (oh as usize) {
                    *map = vec![0u8; (new_w as usize) * (new_h as usize)];
                    continue;
                }
                let old = std::mem::take(map);
                *map = match mode {
                    RasterResizeMode::Scale => match image::GrayImage::from_raw(ow, oh, old) {
                        Some(img) => image::imageops::resize(&img, new_w, new_h, image::imageops::FilterType::Lanczos3).into_raw(),
                        None => vec![0u8; (new_w as usize) * (new_h as usize)],
                    },
                    RasterResizeMode::Canvas => {
                        let mut buf = vec![0u8; (new_w as usize) * (new_h as usize)];
                        let (copy_w, copy_h) = (ow.min(new_w) as usize, oh.min(new_h) as usize);
                        let (owu, nwu) = (ow as usize, new_w as usize);
                        for y in 0..copy_h {
                            buf[y * nwu..y * nwu + copy_w].copy_from_slice(&old[y * owu..y * owu + copy_w]);
                        }
                        buf
                    }
                };
            }
        }
        self.width = new_w;
        self.height = new_h;
        self.texture_dirty = true;
        self.dirty = true;
    }
}

/// How a raster canvas resize treats existing pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RasterResizeMode {
    /// Resample the content to fill the new size (changes pixel resolution).
    Scale,
    /// Keep content at native resolution, anchored top-left; pad/trim the canvas.
    Canvas,
}

/// A pixel-buffer painting layer
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RasterLayer {
    /// Base layer properties (id, name, opacity, visibility, …)
    pub layer: Layer,
    /// Keyframes sorted by time
    pub keyframes: Vec<RasterKeyframe>,
}

impl RasterLayer {
    /// Create a new raster layer with the given name
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            layer: Layer::new(LayerType::Raster, name),
            keyframes: Vec::new(),
        }
    }

    // === Keyframe accessors ===

    /// Get the active keyframe at-or-before `time`
    pub fn keyframe_at(&self, time: f64) -> Option<&RasterKeyframe> {
        let idx = self.keyframes.partition_point(|kf| kf.time <= time);
        if idx > 0 { Some(&self.keyframes[idx - 1]) } else { None }
    }

    /// Get a mutable reference to the active keyframe at-or-before `time`
    pub fn keyframe_at_mut(&mut self, time: f64) -> Option<&mut RasterKeyframe> {
        let idx = self.keyframes.partition_point(|kf| kf.time <= time);
        if idx > 0 { Some(&mut self.keyframes[idx - 1]) } else { None }
    }

    /// Find the index of a keyframe at exactly `time` (within tolerance)
    fn keyframe_index_at_exact(&self, time: f64, tolerance: f64) -> Option<usize> {
        self.keyframes.iter().position(|kf| (kf.time - time).abs() < tolerance)
    }

    /// Ensure a keyframe exists at `time`; create one (with given dimensions) if not.
    ///
    /// If `width`/`height` are 0 the new keyframe inherits dimensions from the
    /// previous active keyframe, falling back to 1920×1080.
    pub fn ensure_keyframe_at(&mut self, time: f64, width: u32, height: u32) -> &mut RasterKeyframe {
        let tolerance = 0.001;
        if let Some(idx) = self.keyframe_index_at_exact(time, tolerance) {
            return &mut self.keyframes[idx];
        }

        let (w, h) = if width == 0 || height == 0 {
            self.keyframe_at(time)
                .map(|kf| (kf.width, kf.height))
                .unwrap_or((1920, 1080))
        } else {
            (width, height)
        };

        let insert_idx = self.keyframes.partition_point(|kf| kf.time < time);
        self.keyframes.insert(insert_idx, RasterKeyframe::new(time, w, h));
        &mut self.keyframes[insert_idx]
    }

    /// Insert a blank keyframe at `time` if none exists there (within tolerance).
    /// Returns the new keyframe's id if one was created, `None` if a keyframe already
    /// existed. Used by the explicit "New Keyframe" command (blank cel).
    pub fn insert_blank_keyframe_at(&mut self, time: f64, width: u32, height: u32) -> Option<Uuid> {
        if self.keyframe_index_at_exact(time, 0.001).is_some() {
            return None;
        }
        let (w, h) = if width == 0 || height == 0 {
            self.keyframe_at(time)
                .map(|kf| (kf.width, kf.height))
                .unwrap_or((1920, 1080))
        } else {
            (width, height)
        };
        // A blank cel keeps the previous transform so the layer doesn't snap back to identity —
        // only the pixels are blank.
        let transform = self.effective_transform(time);
        let insert_idx = self.keyframes.partition_point(|kf| kf.time < time);
        let mut kf = RasterKeyframe::new(time, w, h);
        kf.transform = transform;
        let id = kf.id;
        self.keyframes.insert(insert_idx, kf);
        Some(id)
    }

    /// The layer's effective transform at `time`. Normally the transform of the keyframe
    /// at-or-before `time` (stepwise / hold). When that keyframe's `tween_after` is
    /// [`TweenType::Motion`] and a next keyframe exists, the transform interpolates linearly toward
    /// the next keyframe's transform. Identity if there's no keyframe yet.
    pub fn effective_transform(&self, time: f64) -> crate::object::Transform {
        let idx = self.keyframes.partition_point(|kf| kf.time <= time);
        if idx == 0 {
            return crate::object::Transform::default();
        }
        let prev = &self.keyframes[idx - 1];
        if prev.tween_after == TweenType::Motion {
            if let Some(next) = self.keyframes.get(idx) {
                let span = next.time - prev.time;
                if span > 1e-9 {
                    let t = ((time - prev.time) / span).clamp(0.0, 1.0);
                    return lerp_transform(&prev.transform, &next.transform, t);
                }
            }
        }
        prev.transform.clone()
    }

    /// True when `time` is strictly inside a motion-tween span (the active cel has
    /// `tween_after == Motion` and there's a next cel). Editing a cel's transform mid-tween would
    /// be confusing (the handles show the interpolated pose but writes hit the start cel), so the
    /// transform tool locks there — you edit at the keyframes instead.
    pub fn is_transform_tweened_at(&self, time: f64) -> bool {
        let tol = 0.001;
        let idx = self.keyframes.partition_point(|kf| kf.time <= time);
        if idx == 0 {
            return false;
        }
        let prev = &self.keyframes[idx - 1];
        prev.tween_after == TweenType::Motion
            && (time - prev.time).abs() > tol
            && self.keyframes.get(idx).map_or(false, |next| (next.time - time).abs() > tol)
    }

    /// Insert a keyframe at `time` that duplicates the keyframe currently shown at `time` (the one
    /// at-or-before it) — its pixels AND its transform. Returns the new keyframe's id, or `None`
    /// if a keyframe already exists at `time` or there's nothing to copy. Used by "New Keyframe"
    /// so a new cel starts from the previous drawing rather than blank (blank is a separate
    /// command).
    pub fn insert_duplicate_keyframe_at(&mut self, time: f64) -> Option<Uuid> {
        if self.keyframe_index_at_exact(time, 0.001).is_some() {
            return None;
        }
        // Snapshot the source keyframe's pixels/dims/transform/weights.
        let source = self.keyframe_at(time)?;
        let (w, h, pixels, transform, weights) = (
            source.width,
            source.height,
            source.raw_pixels.clone(),
            source.transform.clone(),
            source.bone_weights.clone(),
        );

        let insert_idx = self.keyframes.partition_point(|kf| kf.time < time);
        let mut kf = RasterKeyframe::new(time, w, h);
        kf.raw_pixels = pixels;
        kf.transform = transform;
        kf.bone_weights = weights;
        kf.texture_dirty = true;
        let id = kf.id;
        self.keyframes.insert(insert_idx, kf);
        Some(id)
    }

    /// Remove the keyframe with the given id, returning it if found.
    pub fn remove_keyframe(&mut self, id: Uuid) -> Option<RasterKeyframe> {
        self.keyframes
            .iter()
            .position(|kf| kf.id == id)
            .map(|pos| self.keyframes.remove(pos))
    }

}

// Delegate all LayerTrait methods to self.layer
impl LayerTrait for RasterLayer {
    fn id(&self) -> Uuid { self.layer.id }
    fn name(&self) -> &str { &self.layer.name }
    fn set_name(&mut self, name: String) { self.layer.name = name; }
    fn has_custom_name(&self) -> bool { self.layer.has_custom_name }
    fn set_has_custom_name(&mut self, custom: bool) { self.layer.has_custom_name = custom; }
    fn visible(&self) -> bool { self.layer.visible }
    fn set_visible(&mut self, visible: bool) { self.layer.visible = visible; }
    fn opacity(&self) -> f64 { self.layer.opacity }
    fn set_opacity(&mut self, opacity: f64) { self.layer.opacity = opacity; }
    fn volume(&self) -> f64 { self.layer.volume }
    fn set_volume(&mut self, volume: f64) { self.layer.volume = volume; }
    fn muted(&self) -> bool { self.layer.muted }
    fn set_muted(&mut self, muted: bool) { self.layer.muted = muted; }
    fn soloed(&self) -> bool { self.layer.soloed }
    fn set_soloed(&mut self, soloed: bool) { self.layer.soloed = soloed; }
    fn locked(&self) -> bool { self.layer.locked }
    fn set_locked(&mut self, locked: bool) { self.layer.locked = locked; }
}

#[cfg(test)]
mod transform_tests {
    use super::*;

    #[test]
    fn effective_transform_is_stepwise_per_cel() {
        let mut rl = RasterLayer::new("r");
        // Seed a t=0 keyframe (mirrors layer creation) and a t=60 duplicate.
        rl.keyframes.push(RasterKeyframe::new(0.0, 100, 100));
        let kf60 = rl.insert_duplicate_keyframe_at(60.0).expect("dup at 60");

        // Move only the t=60 cel.
        rl.keyframes.iter_mut().find(|k| k.id == kf60).unwrap().transform.x = 100.0;

        // Stepwise: before 60 holds the t=0 cel (x=0); at/after 60 uses the t=60 cel (x=100).
        assert_eq!(rl.effective_transform(1.0).x, 0.0, "frame 1 keeps the original cel");
        assert_eq!(rl.effective_transform(59.9).x, 0.0);
        assert_eq!(rl.effective_transform(60.0).x, 100.0, "frame 60 uses the edited cel");
        assert_eq!(rl.effective_transform(120.0).x, 100.0);
    }

    #[test]
    fn motion_tween_interpolates_transform_between_cels() {
        let mut rl = RasterLayer::new("r");
        rl.keyframes.push(RasterKeyframe::new(0.0, 100, 100));
        let kf10 = rl.insert_duplicate_keyframe_at(10.0).unwrap();
        rl.keyframes.iter_mut().find(|k| k.id == kf10).unwrap().transform.x = 100.0;

        // Stepwise by default: mid-span holds the start cel.
        assert_eq!(rl.effective_transform(5.0).x, 0.0);

        // Turn the t=0 cel into a motion tween → transform interpolates 0..100 over 0..10.
        rl.keyframes[0].tween_after = TweenType::Motion;
        assert!((rl.effective_transform(5.0).x - 50.0).abs() < 1e-6, "expected 50 at the midpoint");
        assert_eq!(rl.effective_transform(0.0).x, 0.0);
        assert_eq!(rl.effective_transform(10.0).x, 100.0);
        // Past the last keyframe there is nothing to tween to → hold.
        assert_eq!(rl.effective_transform(20.0).x, 100.0);

        assert!(rl.is_transform_tweened_at(5.0), "mid-span is locked for editing");
        assert!(!rl.is_transform_tweened_at(0.0), "at a keyframe is editable");
        assert!(!rl.is_transform_tweened_at(10.0));
    }
}
