/// Stage pane - main animation canvas with Vello rendering
///
/// Renders composited layers using Vello GPU renderer via egui callbacks.
/// Supports HDR compositing pipeline with per-layer buffers and effects.

use crate::tools::{SourcePick, ToolRequest};
use eframe::egui;
use daw_backend::Seconds;
use lightningbeam_core::action::Action;
use lightningbeam_core::clip::{ClipDuration, ClipInstance};
use lightningbeam_core::gpu::{BufferPool, BufferFormat, BufferSpec, Compositor, EffectProcessor, SrgbToLinearConverter};
use lightningbeam_core::layer::{AnyLayer, AudioLayer};
use lightningbeam_core::renderer::RenderedLayerType;
use super::{DragClipType, NodePath, PaneRenderer, SharedPaneState};
use std::sync::{Arc, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};

/// When set to `true` (via `--cpu-renderer`), forces Vello to use its CPU
/// rendering path regardless of GPU capability.
pub static FORCE_CPU_RENDERER: AtomicBool = AtomicBool::new(false);

/// The stage's antialiasing, as set by `LB_STAGE_AA` (`msaa16`, `msaa8`, `area` or `cpu`, which also
/// renders on the CPU), for trying them where there's no command line.
pub fn stage_antialiasing_override() -> Option<&'static str> {
    static SETTING: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    SETTING.get_or_init(|| std::env::var("LB_STAGE_AA").ok().map(|s| s.to_lowercase())).as_deref()
}

/// Which antialiasing Vello renderers get shaders for. Sailfish phones only draw with area
/// antialiasing, and building the MSAA shaders crashes the Xperia X's driver, short of memory.
pub fn vello_aa_support() -> vello::AaSupport {
    if cfg!(sailfish) { vello::AaSupport::area_only() } else { vello::AaSupport::all() }
}

fn stage_antialiasing(is_cpu_renderer: bool) -> vello::AaConfig {
    match stage_antialiasing_override() {
        Some("msaa16") => return vello::AaConfig::Msaa16,
        Some("msaa8") => return vello::AaConfig::Msaa8,
        Some("area") => return vello::AaConfig::Area,
        _ => {}
    }
    // On the CPU renderer Msaa16 runs the rasterizer 16× per frame. iPhone GPUs fault and stop
    // responding when Vello draws vector shapes with MSAA. Sailfish has only area shaders.
    if is_cpu_renderer || cfg!(any(target_os = "ios", sailfish)) {
        vello::AaConfig::Area
    } else {
        vello::AaConfig::Msaa16
    }
}

/// Upload a tiny-skia `Pixmap` directly to a wgpu texture (no Vello involved).
/// Used by the CPU render path to bypass `render_to_texture` overhead.
fn upload_pixmap_to_texture(queue: &wgpu::Queue, texture: &wgpu::Texture, pixmap: &tiny_skia::Pixmap) {
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        pixmap.data(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(4 * pixmap.width()),
            rows_per_image: None,
        },
        wgpu::Extent3d {
            width: pixmap.width(),
            height: pixmap.height(),
            depth_or_array_layers: 1,
        },
    );
}

/// Enable HDR compositing pipeline (per-layer rendering with proper opacity)
/// Set to true to use the new pipeline, false for legacy single-scene rendering
const USE_HDR_COMPOSITING: bool = true; // Enabled for testing

/// Caches GPU textures for decoded video frames, keyed by the frame buffer's `Arc`
/// identity. A static/paused video then costs ~nothing per repaint (cache hit → no
/// per-pixel CPU sRGB→linear conversion, no texture allocation, no upload). The
/// cached texture holds premultiplied-linear RGBA8 — exactly what `canvas_blit`
/// expects. During playback each new decoded frame is a fresh `Arc` → one
/// conversion+upload per frame (not per repaint).
struct CachedVideoFrame {
    /// Keep the source buffer alive so its pointer (our cache key) can't be reused.
    _keep: std::sync::Arc<Vec<u8>>,
    texture: wgpu::Texture,
    last_seen: u64,
}

struct VideoFrameTexCache {
    entries: std::collections::HashMap<usize, CachedVideoFrame>,
    frame: u64,
}

impl VideoFrameTexCache {
    fn new() -> Self {
        Self { entries: std::collections::HashMap::new(), frame: 0 }
    }

    fn begin_frame(&mut self) {
        self.frame = self.frame.wrapping_add(1);
    }

    /// View of the cached (or freshly converted+uploaded) texture for `rgba`.
    fn texture_view(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        rgba: &std::sync::Arc<Vec<u8>>,
        w: u32,
        h: u32,
    ) -> wgpu::TextureView {
        let key = std::sync::Arc::as_ptr(rgba) as usize;
        let frame = self.frame;
        if let Some(e) = self.entries.get_mut(&key) {
            e.last_seen = frame;
            return e.texture.create_view(&wgpu::TextureViewDescriptor::default());
        }
        // Miss: upload the raw sRGB straight-alpha bytes verbatim into an sRGB
        // texture. The GPU decodes sRGB→linear on sample (free), so there is no
        // per-pixel CPU conversion — the cost that used to dominate playback/export.
        // Blit this with `blit_straight` (it must NOT unpremultiply).
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("video_frame_tex"),
            size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.entries.insert(key, CachedVideoFrame { _keep: rgba.clone(), texture, last_seen: frame });
        view
    }

    /// Drop textures not used in the last couple of frames (bounds VRAM).
    fn evict_stale(&mut self) {
        let frame = self.frame;
        self.entries.retain(|_, e| e.last_seen + 2 >= frame);
    }
}

/// Shared Vello resources (created once, reused by all Stage panes)
struct SharedVelloResources {
    renderer: Arc<Mutex<vello::Renderer>>,
    blit_pipeline: wgpu::RenderPipeline,
    blit_bind_group_layout: wgpu::BindGroupLayout,
    /// HDR to sRGB blit pipeline (linear→sRGB conversion for display)
    hdr_blit_pipeline: wgpu::RenderPipeline,
    /// Variant of `hdr_blit_pipeline` with highlight rolloff (document HDR output mode).
    hdr_blit_pipeline_rolloff: wgpu::RenderPipeline,
    /// Draws the overlay's Vello render (straight-alpha sRGB, as the stage's output is) over
    /// the output, in the output's own pass
    overlay_blit_pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    /// Shared image cache for avoiding re-decoding images every frame
    image_cache: Mutex<lightningbeam_core::renderer::ImageCache>,
    /// Video manager for video decoding and frame caching
    video_manager: std::sync::Arc<std::sync::Mutex<lightningbeam_core::video::VideoManager>>,
    /// Buffer pool for HDR compositing pipeline
    buffer_pool: Mutex<BufferPool>,
    /// Compositor for layer blending
    compositor: Compositor,
    /// Effect processor for GPU shader effects
    effect_processor: Mutex<EffectProcessor>,
    /// sRGB to linear color converter (for Vello output)
    srgb_to_linear: SrgbToLinearConverter,
    /// GPU raster brush engine (compute pipeline + canvas texture cache)
    gpu_brush: Mutex<crate::gpu_brush::GpuBrushEngine>,
    /// Canvas blit pipeline (renders GPU canvas to layer sRGB buffer)
    canvas_blit: crate::gpu_brush::CanvasBlitPipeline,
    /// NV12→linear blit for hardware-decoded video frames (GPU plane textures → HDR layer).
    nv12_blit: crate::nv12_blit::Nv12BlitPipeline,
    /// True when Vello is running its CPU software renderer (either forced or GPU fallback).
    /// Used to select cheaper antialiasing — Msaa16 on CPU costs 16× as much as Area.
    is_cpu_renderer: bool,
    /// GPU timestamp timer for the composite section (F3 debug). Lazily created on
    /// the first frame (needs the device/queue); `None` if unsupported.
    gpu_timer: Mutex<Option<crate::gpu_timer::FrameGpuTimer>>,
    /// Per-frame video texture cache (skips re-converting/uploading a static frame).
    video_frame_cache: Mutex<VideoFrameTexCache>,
    /// Mask of the floating raster selection, kept between frames
    float_mask: Mutex<FloatMaskCache>,
}

/// The part of the floating selection that shows, as an R8 texture the size of the float.
///
/// Building it visits every pixel of the float, which for a pasted photo is millions, so it's kept
/// until the selection's shape changes. Moving the selection and float together doesn't change it.
#[derive(Default)]
struct FloatMaskCache {
    built: Option<BuiltFloatMask>,
}

struct BuiltFloatMask {
    canvas_id: uuid::Uuid,
    size: (u32, u32),
    /// The selection it was built from, and where the float was then
    selection: lightningbeam_core::selection::RasterSelection,
    float_pos: (i32, i32),
    view: wgpu::TextureView,
}

impl FloatMaskCache {
    /// `None` when nothing is hidden, so no mask is needed.
    fn view_for(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        float: Option<&lightningbeam_core::selection::RasterFloatingSelection>,
        selection: Option<&lightningbeam_core::selection::RasterSelection>,
    ) -> Option<wgpu::TextureView> {
        let (Some(float), Some(selection)) = (float, selection) else {
            self.built = None;
            return None;
        };
        let size = (float.width, float.height);
        let float_pos = (float.x, float.y);
        if selection_covers(selection, float_pos, size) {
            self.built = None;
            return None;
        }
        let reusable = self.built.as_ref().is_some_and(|b| {
            b.canvas_id == float.canvas_id
                && b.size == size
                && selection.is_moved(&b.selection, float_pos.0 - b.float_pos.0, float_pos.1 - b.float_pos.1)
        });
        if !reusable {
            let extent = wgpu::Extent3d { width: size.0, height: size.1, depth_or_array_layers: 1 };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("float_mask_tex"),
                size: extent,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                texture.as_image_copy(),
                &float_mask_pixels(selection, float_pos, size),
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(size.0), rows_per_image: Some(size.1) },
                extent,
            );
            self.built = Some(BuiltFloatMask {
                canvas_id: float.canvas_id,
                size,
                selection: selection.clone(),
                float_pos,
                view: texture.create_view(&Default::default()),
            });
        }
        self.built.as_ref().map(|b| b.view.clone())
    }
}

/// Whether a selection is a rectangle that contains the whole float
fn selection_covers(
    selection: &lightningbeam_core::selection::RasterSelection,
    (x, y): (i32, i32),
    (w, h): (u32, u32),
) -> bool {
    matches!(*selection, lightningbeam_core::selection::RasterSelection::Rect(x0, y0, x1, y1)
        if x0 <= x && y0 <= y && x1 >= x + w as i32 && y1 >= y + h as i32)
}

/// 255 for each pixel of the float inside the selection, 0 for the rest
fn float_mask_pixels(
    selection: &lightningbeam_core::selection::RasterSelection,
    (x, y): (i32, i32),
    (w, h): (u32, u32),
) -> Vec<u8> {
    let mut pixels = vec![0u8; w as usize * h as usize];
    let (x0, y0, x1, y1) = selection.bounding_rect();
    let columns = (x0 - x).clamp(0, w as i32)..(x1 - x).clamp(0, w as i32);
    for py in (y0 - y).clamp(0, h as i32)..(y1 - y).clamp(0, h as i32) {
        for px in columns.clone() {
            if selection.contains_pixel(x + px, y + py) {
                pixels[py as usize * w as usize + px as usize] = 255;
            }
        }
    }
    pixels
}

/// Per-instance Vello resources (created for each Stage pane)
struct InstanceVelloResources {
    /// Output texture (Rgba8Unorm for legacy, used for final blit)
    texture: Option<wgpu::Texture>,
    texture_view: Option<wgpu::TextureView>,
    blit_bind_group: Option<wgpu::BindGroup>,
    /// HDR composite texture (Rgba16Float for internal compositing)
    hdr_texture: Option<wgpu::Texture>,
    hdr_texture_view: Option<wgpu::TextureView>,
    /// Bind group for HDR to sRGB conversion
    hdr_blit_bind_group: Option<wgpu::BindGroup>,
    /// The background's and the overlay's last Vello renders, kept in the buffer pool with the
    /// fingerprint of the scene each came from, so an unchanged scene isn't rendered again (a
    /// Vello render costs a phone's GL driver ~8 ms however little it draws)
    background_cache: Option<(u64, lightningbeam_core::gpu::BufferHandle)>,
    overlay_cache: Option<(u64, lightningbeam_core::gpu::BufferHandle)>,
}

/// A fingerprint of everything a Vello render of `scene` at this size depends on, or None for a
/// scene that draws images, gradients or glyphs (their data isn't all in the encoding)
fn scene_fingerprint(scene: &vello::Scene, width: u32, height: u32, aa: vello::AaConfig) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let e = scene.encoding();
    let r = &e.resources;
    if !(r.patches.is_empty() && r.color_stops.is_empty() && r.glyphs.is_empty() && r.glyph_runs.is_empty()) {
        return None;
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (width, height, std::mem::discriminant(&aa), e.n_paths, e.n_path_segments, e.n_clips, e.n_open_clips, e.flags).hash(&mut h);
    for bytes in [
        bytemuck::cast_slice::<_, u8>(&e.path_tags),
        bytemuck::cast_slice(&e.path_data),
        bytemuck::cast_slice(&e.draw_tags),
        bytemuck::cast_slice(&e.draw_data),
        bytemuck::cast_slice(&e.transforms),
        bytemuck::cast_slice(&e.styles),
    ] {
        bytes.hash(&mut h);
    }
    Some(h.finish())
}

/// Container for all Vello instances, stored in egui's CallbackResources
pub struct VelloResourcesMap {
    shared: Arc<OnceLock<Result<Arc<SharedVelloResources>, String>>>,
    instances: std::collections::HashMap<u64, InstanceVelloResources>,
}

/// How many threads compile Vello's shaders, `None` being one per core. More than one doesn't help on Macs.
const SHADER_THREADS: Option<std::num::NonZeroUsize> =
    if cfg!(target_os = "android") { None } else { std::num::NonZeroUsize::new(1) };

/// Whether [`prepare_renderer`] has finished
static RENDERER_PREPARED: AtomicBool = AtomicBool::new(false);

/// Get everything ready that the stage needs to draw. Its shaders can take the graphics driver seconds to
/// compile the first time, so this happens on another thread, and stages show a spinner until it's done.
pub fn prepare_renderer(
    render_state: &egui_wgpu::RenderState,
    video_manager: Arc<Mutex<lightningbeam_core::video::VideoManager>>,
) {
    let shared = Arc::new(OnceLock::new());
    render_state.renderer.write().callback_resources.insert(VelloResourcesMap {
        shared: shared.clone(),
        instances: std::collections::HashMap::new(),
    });
    let (device, target_format) = (render_state.device.clone(), render_state.target_format);
    let prepare = move || {
        let started = std::time::Instant::now();
        // wgpu panics if anything's wrong with a shader. The stage then reports that, as it can't draw.
        let resources = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            SharedVelloResources::new(&device, video_manager, target_format).map(Arc::new)
        }));
        let _ = shared.set(resources.unwrap_or_else(|_| Err("Couldn't prepare the stage's shaders".to_string())));
        println!("🎨 Prepared the stage in {:.1}s", started.elapsed().as_secs_f32());
        RENDERER_PREPARED.store(true, Ordering::Release);
        crate::system::request_repaint();
    };
    std::thread::spawn(prepare);
}

impl SharedVelloResources {
    fn new(device: &wgpu::Device, video_manager: std::sync::Arc<std::sync::Mutex<lightningbeam_core::video::VideoManager>>, target_format: wgpu::TextureFormat) -> Result<Self, String> {
        let use_cpu = FORCE_CPU_RENDERER.load(Ordering::Relaxed);

        // wgpu panics (rather than returning Err) when shader validation fails, so we
        // catch panics here and fall back to Vello's CPU renderer.  This commonly
        // happens on old GPUs lacking SHADER_FLOAT16_IN_FLOAT32 (required by Vello's
        // flatten shader via unpack2x16float).  The CPU path uses pre-compiled Rust
        // implementations of the same compute shaders, so no GPU shader compilation
        // occurs and the capability check is bypassed entirely.
        let gpu_result = if use_cpu {
            // Skip GPU attempt entirely when forced via --cpu-renderer.
            Err(Box::new("cpu-renderer flag set") as Box<dyn std::any::Any + Send>)
        } else {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                vello::Renderer::new(
                    device,
                    vello::RendererOptions {
                        use_cpu: false,
                        antialiasing_support: vello_aa_support(),
                        num_init_threads: SHADER_THREADS,
                        pipeline_cache: None,
                    },
                )
            }))
        };
        let (renderer, is_cpu_renderer) = match gpu_result {
            Ok(Ok(r)) => (r, false),
            Ok(Err(e)) => return Err(format!("Failed to create Vello renderer: {e}")),
            Err(_) => {
                if !use_cpu {
                    eprintln!(
                        "WARNING: GPU Vello renderer failed to initialise (missing shader \
                         capability). Falling back to CPU renderer — performance may be reduced."
                    );
                }
                let r = vello::Renderer::new(
                    device,
                    vello::RendererOptions {
                        use_cpu: true,
                        antialiasing_support: vello_aa_support(),
                        num_init_threads: SHADER_THREADS,
                        pipeline_cache: None,
                    },
                ).map_err(|e| format!("CPU fallback renderer also failed: {e}"))?;
                (r, true)
            }
        };

        // Create blit shader for rendering texture to screen
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("vello_blit_shader"),
            source: wgpu::ShaderSource::Wgsl(include_str!("shaders/blit.wgsl").into()),
        });

        // Create bind group layout for texture + sampler
        let blit_bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("vello_blit_bind_group_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        // Create pipeline layout
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("vello_blit_pipeline_layout"),
            bind_group_layouts: &[&blit_bind_group_layout],
            push_constant_ranges: &[],
        });

        // Create render pipeline for blitting
        let blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("vello_blit_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format, // Use egui's actual target format
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        // Create HDR blit pipeline (linear→sRGB conversion for display output)
        // Uses linear_to_srgb.wgsl which reads from Rgba16Float HDR texture
        let hdr_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("hdr_blit_shader"),
            source: wgpu::ShaderSource::Wgsl(
                format!("{}\n{}", lightningbeam_core::gpu::COLOR_WGSL, include_str!("shaders/linear_to_srgb.wgsl")).into(),
            ),
        });

        let hdr_blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("hdr_blit_pipeline"),
            layout: Some(&pipeline_layout), // Reuse same layout (texture + sampler)
            vertex: wgpu::VertexState {
                module: &hdr_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &hdr_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm, // Intermediate texture format (not swapchain)
                    blend: None, // No blending - direct replacement
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        // Variant with highlight rolloff (document HDR output mode); identical but `fs_main_rolloff`.
        let hdr_blit_pipeline_rolloff = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("hdr_blit_pipeline_rolloff"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &hdr_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &hdr_shader,
                entry_point: Some("fs_main_rolloff"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                strip_index_format: None,
                front_face: wgpu::FrontFace::Ccw,
                cull_mode: None,
                unclipped_depth: false,
                polygon_mode: wgpu::PolygonMode::Fill,
                conservative: false,
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        // Create sampler
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("vello_blit_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });

        // Initialize buffer pool for HDR compositing
        let buffer_pool = BufferPool::new();

        // Initialize compositor for layer blending
        // Use HDR format for internal compositing
        let compositor = Compositor::new(device, lightningbeam_core::gpu::HDR_FORMAT);

        // Initialize effect processor for GPU shader effects
        let effect_processor = EffectProcessor::new(device, lightningbeam_core::gpu::HDR_FORMAT);

        // Initialize sRGB to linear converter for Vello output
        let srgb_to_linear = SrgbToLinearConverter::new(device);

        // Initialize GPU raster brush engine
        let gpu_brush = crate::gpu_brush::GpuBrushEngine::new(device);
        let canvas_blit = crate::gpu_brush::CanvasBlitPipeline::new(device);
        let nv12_blit = crate::nv12_blit::Nv12BlitPipeline::new(device);

        println!("✅ Vello shared resources initialized (renderer, shaders, HDR compositor, effect processor, color converter, and GPU brush engine)");

        let overlay_blit_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("overlay_blit_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        Ok(Self {
            renderer: Arc::new(Mutex::new(renderer)),
            overlay_blit_pipeline,
            blit_pipeline,
            blit_bind_group_layout,
            hdr_blit_pipeline,
            hdr_blit_pipeline_rolloff,
            sampler,
            image_cache: Mutex::new(lightningbeam_core::renderer::ImageCache::new()),
            video_manager,
            buffer_pool: Mutex::new(buffer_pool),
            compositor,
            effect_processor: Mutex::new(effect_processor),
            srgb_to_linear,
            gpu_brush: Mutex::new(gpu_brush),
            canvas_blit,
            nv12_blit,
            is_cpu_renderer: use_cpu || is_cpu_renderer,
            gpu_timer: Mutex::new(None),
            video_frame_cache: Mutex::new(VideoFrameTexCache::new()),
            float_mask: Mutex::default(),
        })
    }
}

impl InstanceVelloResources {
    pub fn new() -> Self {
        Self {
            texture: None,
            texture_view: None,
            blit_bind_group: None,
            hdr_texture: None,
            hdr_texture_view: None,
            hdr_blit_bind_group: None,
            background_cache: None,
            overlay_cache: None,
        }
    }

    fn ensure_texture(&mut self, device: &wgpu::Device, shared: &SharedVelloResources, width: u32, height: u32) {
        // Clamp to GPU limits (most GPUs support up to 8192)
        let max_texture_size = 8192;
        let width = width.min(max_texture_size);
        let height = height.min(max_texture_size);

        // Only recreate if size changed
        if let Some(tex) = &self.texture {
            if tex.width() == width && tex.height() == height {
                return;
            }
        }

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("vello_output"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            // RENDER_ATTACHMENT needed for HDR blit, STORAGE_BINDING for Vello
            usage: wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });

        let texture_view = texture.create_view(&wgpu::TextureViewDescriptor::default());

        // Create bind group for blit pipeline (using shared layout and sampler)
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("vello_blit_bind_group"),
            layout: &shared.blit_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&texture_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&shared.sampler),
                },
            ],
        });

        self.texture = Some(texture);
        self.texture_view = Some(texture_view);
        self.blit_bind_group = Some(bind_group);
    }

    /// Ensure HDR texture exists for compositing pipeline
    fn ensure_hdr_texture(&mut self, device: &wgpu::Device, shared: &SharedVelloResources, width: u32, height: u32) {
        // Clamp to GPU limits
        let max_texture_size = 8192;
        let width = width.min(max_texture_size);
        let height = height.min(max_texture_size);

        // Only recreate if size changed
        if let Some(tex) = &self.hdr_texture {
            if tex.width() == width && tex.height() == height {
                return;
            }
        }

        // Create HDR texture (Rgba16Float for internal compositing)
        let hdr_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("hdr_composite_output"),
            size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: lightningbeam_core::gpu::HDR_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });

        let hdr_texture_view = hdr_texture.create_view(&wgpu::TextureViewDescriptor::default());

        // Create bind group for HDR to sRGB conversion (uses same layout as blit)
        let hdr_blit_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("hdr_blit_bind_group"),
            layout: &shared.blit_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&hdr_texture_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&shared.sampler),
                },
            ],
        });

        self.hdr_texture = Some(hdr_texture);
        self.hdr_texture_view = Some(hdr_texture_view);
        self.hdr_blit_bind_group = Some(hdr_blit_bind_group);
    }
}

/// Context for Vello rendering — groups all state needed for the paint callback
struct VelloRenderContext {
    /// Viewport rectangle in screen coordinates
    rect: egui::Rect,
    /// Camera pan offset
    pan_offset: egui::Vec2,
    /// Camera zoom level
    zoom: f32,
    /// Unique instance ID for GPU resource caching
    instance_id: u64,
    /// Document snapshot
    document: std::sync::Arc<lightningbeam_core::document::Document>,
    /// Current tool interaction state
    tool_state: lightningbeam_core::tool::ToolState,
    /// Onion-skinning settings (already gated off during playback).
    onion: crate::panes::OnionSkinSettings,
    /// `.beam` container path for lazily paging image-asset bytes in the ImageCache.
    container_path: Option<std::path::PathBuf>,
    /// Whether playback is active (gates image prefetch).
    is_playing: bool,
    /// Active layer for tool operations
    active_layer_id: Option<uuid::Uuid>,
    /// Text layer being edited in place, with the caret + selection as byte offsets
    /// into its text (start, end). Drives the Vello-drawn caret/selection.
    text_edit: Option<(uuid::Uuid, usize, usize)>,
    /// Delta for drag preview (world space)
    drag_delta: Option<vello::kurbo::Vec2>,
    /// Current selection state
    selection: lightningbeam_core::selection::Selection,
    /// Current fill color for shape previews
    fill_color: egui::Color32,
    /// Current stroke color for shape previews
    stroke_color: egui::Color32,
    /// Current stroke width for shape previews
    stroke_width: f64,
    /// Current tool (for rendering mode-specific UI)
    selected_tool: lightningbeam_core::tool::Tool,
    /// Whether fill is enabled for shape creation previews
    fill_enabled: bool,
    /// Pending eyedropper sample request
    eyedropper_request: Option<(egui::Pos2, super::ColorMode)>,
    /// Current playback time for animation evaluation
    playback_time: f64,
    /// Video frame manager
    video_manager: std::sync::Arc<std::sync::Mutex<lightningbeam_core::video::VideoManager>>,
    /// Surface format for blit pipelines
    target_format: wgpu::TextureFormat,
    /// Which VectorClip is being edited (None = document root)
    #[allow(dead_code)]
    editing_clip_id: Option<uuid::Uuid>,
    /// The clip instance ID being edited (for skip + re-render)
    editing_instance_id: Option<uuid::Uuid>,
    /// The parent layer ID containing the clip instance being edited
    editing_parent_layer_id: Option<uuid::Uuid>,
    /// Mouse position in document-local (clip-local) world coordinates, for hover hit testing
    mouse_world_pos: Option<vello::kurbo::Point>,
    /// Latest webcam frame for live preview (if any camera is active)
    webcam_frame: Option<lightningbeam_core::webcam::CaptureFrame>,
    /// GPU brush dabs to dispatch in this frame's prepare() call.
    pending_raster_dabs: Option<PendingRasterDabs>,
    /// GPU affine-resample dispatch for the raster transform tool.
    pending_transform_dispatch: Option<PendingTransformDispatch>,
    /// When Some, override the float canvas blit with the display canvas during transform.
    transform_display: Option<TransformDisplayInfo>,
    /// GPU ops for Warp/Liquify tools to dispatch in prepare().
    pending_warp_ops: Vec<PendingWarpOp>,
    /// When Some, override the layer's raster blit with the warp display canvas.
    warp_display: Option<(uuid::Uuid, uuid::Uuid)>,  // (layer_id, display_canvas_id)
    /// A bone being posed by an in-progress drag (group, bone, posed local transform): the skinned
    /// art follows the mouse live instead of waiting for the release to commit.
    bone_pose_preview: Option<(uuid::Uuid, uuid::Uuid, lightningbeam_core::object::Transform)>,
    /// Pending GPU gradient fill dispatch for next prepare() frame.
    pending_gradient_op: Option<PendingGradientOp>,
    /// Instance ID (for storing readback results in the global map).
    instance_id_for_readback: u64,
    /// The (layer_id, keyframe_id) of the raster layer with a live GPU canvas.
    /// Present for the entire stroke duration, not just frames with new dabs.
    painting_canvas: Option<(uuid::Uuid, uuid::Uuid)>,
    /// GPU canvas keyframe to remove at the top of this prepare() call.
    pending_canvas_removal: Option<uuid::Uuid>,
    /// True while the current stroke targets the float buffer (B) rather than
    /// the layer canvas (A).  Used in prepare() to route the GPU canvas blit.
    painting_float: bool,
    /// Shared pixel buffer for brush preview thumbnails.
    /// `prepare()` renders all presets here on the first frame;
    /// the infopanel converts the pixel data to egui TextureHandles.
    /// Each entry is `(width, height, sRGB-premultiplied RGBA bytes)`.
    brush_preview_pixels: std::sync::Arc<std::sync::Mutex<Vec<(u32, u32, Vec<u8>)>>>,

    // ── New unified raster tool rendering ─────────────────────────────────────

    /// When `Some`, the compositor blits B (the tool output canvas) at the layer
    /// or float slot described here, instead of the Vello scene / idle raster texture.
    active_tool_render: Option<crate::raster_tool::ActiveToolRender>,
    /// Canvas UUIDs to remove from `GpuBrushEngine` at the top of the next `prepare()`.
    /// Replaced the single `pending_canvas_removal` field.
    pending_canvas_removals: Vec<uuid::Uuid>,
    /// First-frame canvas initialization for the active raster tool workspace.
    /// `prepare()` creates A/B/C canvases and uploads source pixels on the same frame
    /// the tool starts (mousedown).  Cleared after one consume.
    pending_workspace_init: Option<crate::raster_tool::WorkspaceInitPacket>,
    /// GPU work extracted from the active `RasterTool` this frame via
    /// `take_pending_gpu_work()`.  Executed in `prepare()` before compositing.
    pending_tool_gpu_work: Option<Box<dyn crate::raster_tool::PendingGpuWork>>,
    /// Raster layer keyframe UUIDs whose `raster_layer_cache` entry should be
    /// removed at the top of `prepare()` so the fresh `raw_pixels` are re-uploaded.
    /// Populated by the pre-callback dirty-keyframe scan (for undo/redo) and by
    /// stroke/fill/warp commit handlers.
    pending_layer_cache_removals: Vec<uuid::Uuid>,
    /// When `Some`, readback this B-canvas into `RASTER_READBACK_RESULTS` after
    /// dispatching GPU tool work.  Set on mouseup by the unified raster tool commit path.
    pending_tool_readback_b: Option<uuid::Uuid>,
    /// (keyframe, B canvas): a stroke committed exactly B's pixels to the keyframe, so B becomes
    /// its display texture
    pending_layer_texture_adoption: Option<(uuid::Uuid, uuid::Uuid)>,
    /// Miss-sink for on-demand raster keyframe pixel faulting (Phase 3 paging).
    /// When the compositor wants to upload an idle raster keyframe whose `raw_pixels`
    /// aren't resident, it inserts the keyframe id here; the App drains this at the
    /// top of the next `update()` and faults the pixels in from the project container.
    raster_fault_requests:
        std::sync::Arc<std::sync::Mutex<std::collections::HashSet<uuid::Uuid>>>,
}

/// Callback for Vello rendering within egui
struct VelloCallback {
    ctx: VelloRenderContext,
}

impl egui_wgpu::CallbackTrait for VelloCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let started = std::time::Instant::now();
        crate::frame_log::stage_started();
        #[allow(clippy::redundant_closure_call)]
        let out = (|| -> Vec<wgpu::CommandBuffer> {
        // `prepare_renderer` adds it at launch, and stages only draw once that's finished
        let Some(map) = resources.get_mut::<VelloResourcesMap>() else { return Vec::new() };
        let shared = match map.shared.get() {
            Some(Ok(shared)) => shared.clone(),
            Some(Err(e)) => panic!("{e}"),
            None => return Vec::new(),
        };

        // Get or create per-instance resources
        let instance_resources = map.instances.entry(self.ctx.instance_id).or_insert_with(|| {
            println!("✅ Creating instance resources for Stage pane #{}", self.ctx.instance_id);
            InstanceVelloResources::new()
        });

        // Ensure texture is the right size
        let width = self.ctx.rect.width() as u32;
        let height = self.ctx.rect.height() as u32;

        if width == 0 || height == 0 {
            return Vec::new();
        }

        instance_resources.ensure_texture(device, &shared, width, height);

        // Build camera transform: translate for pan, scale for zoom
        use vello::kurbo::Affine;
        let camera_transform = Affine::translate((self.ctx.pan_offset.x as f64, self.ctx.pan_offset.y as f64))
            * Affine::scale(self.ctx.zoom as f64);
        crate::frame_log::parts(&[("zoom%", self.ctx.zoom as f64 * 100.0)]);

        // Overlay transform: camera + clip instance transform (for rendering overlays in clip-local space)
        let overlay_transform = if let (Some(parent_layer_id), Some(instance_id)) = (self.ctx.editing_parent_layer_id, self.ctx.editing_instance_id) {
            let clip_affine = self.ctx.document.get_layer(&parent_layer_id)
                .and_then(|layer| {
                    if let lightningbeam_core::layer::AnyLayer::Vector(vl) = layer {
                        vl.clip_instances.iter().find(|ci| ci.id == instance_id)
                    } else {
                        None
                    }
                })
                .map(|ci| ci.transform.to_affine())
                .unwrap_or(Affine::IDENTITY);
            camera_transform * clip_affine
        } else {
            camera_transform
        };

        // Timing instrumentation: track where frame budget is spent.
        // Prints to stderr when any section exceeds 2 ms, or total > 8 ms.
        let _t_prepare_start = std::time::Instant::now();

        let aa_method = stage_antialiasing(shared.is_cpu_renderer);

        // Choose rendering path based on HDR compositing flag
        let mut scene = if USE_HDR_COMPOSITING {
            // HDR Compositing Pipeline: render each layer separately for proper opacity
            // Uses incremental compositing: render layer → composite onto accumulator → release buffer
            // This means we only need 1 layer buffer at a time (plus the HDR accumulator)
            instance_resources.ensure_hdr_texture(device, &shared, width, height);

            // --- Deferred GPU canvas removal ---
            // The previous frame's render_content consumed a readback result and updated
            // raw_pixels.  Now that the Vello scene is current we can safely drop the
            // GPU canvas; painting_canvas was already cleared so the compositor will use
            // the Vello scene from here on.
            if let Some(kf_id) = self.ctx.pending_canvas_removal {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    gpu_brush.remove_canvas(&kf_id);
                }
            }
            // A committed stroke's output canvas becomes its keyframe's display texture (below,
            // once the keyframe's stale one is removed), so it isn't uploaded again
            let adopted = self.ctx.pending_layer_texture_adoption.and_then(|(kf, b)| {
                shared.gpu_brush.lock().ok()?.canvases.get(&b).cloned().map(|canvas| (kf, canvas))
            });
            // Process the bulk-removal list (A/B/C canvases from finished tool ops).
            // The Vec was moved into this callback by StagePane via std::mem::take,
            // so it is already gone from StagePane; no drain needed.
            if !self.ctx.pending_canvas_removals.is_empty() {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    for id in &self.ctx.pending_canvas_removals {
                        gpu_brush.remove_canvas(id);
                    }
                }
            }
            // Invalidate raster_layer_cache entries whose raw_pixels changed (undo/redo,
            // stroke commit, fill commit, etc.).  Removing the entry here causes the
            // raster-cache section below to re-upload the fresh pixels on the same frame.
            if !self.ctx.pending_layer_cache_removals.is_empty() {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    for id in &self.ctx.pending_layer_cache_removals {
                        gpu_brush.remove_layer_texture(id);
                    }
                }
            }
            if let Some((kf, canvas)) = adopted {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    gpu_brush.adopt_layer_texture(kf, canvas);
                }
            }
            let _t_after_removals = std::time::Instant::now();

            // First-frame canvas initialization for the unified raster tool workspace.
            // Creates A (source), B (output) and C (scratch) canvases; uploads pixels to A.
            // B and C start zero-initialized (transparent).
            if let Some(ref init) = self.ctx.pending_workspace_init {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    // A canvas: source pixels. The layer's display texture already holds them, ready
                    // to read; converting and uploading them again stalls a phone ~300 ms.
                    let shown = init.source_keyframe
                        .and_then(|kf| gpu_brush.layer_texture(&kf, init.width, init.height));
                    if let Some(shown) = shown {
                        gpu_brush.canvases.insert(init.a_canvas_id, shown);
                    } else {
                        gpu_brush.ensure_canvas(device, init.a_canvas_id, init.width, init.height);
                        if let Some(canvas) = gpu_brush.canvases.get(&init.a_canvas_id) {
                            canvas.upload(queue, &init.a_pixels);
                        }
                    }
                    // B canvas: output (zero-initialized by GPU allocation).
                    gpu_brush.ensure_canvas(device, init.b_canvas_id, init.width, init.height);
                    // C canvas: scratch (zero-initialized by GPU allocation).
                    gpu_brush.ensure_canvas(device, init.c_canvas_id, init.width, init.height);
                }
            }

            // Unified raster tool GPU dispatch (dab shaders, composite pass, etc.).
            if let Some(ref work) = self.ctx.pending_tool_gpu_work {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    work.execute(device, queue, &mut *gpu_brush);
                }
            }

            // Unified tool B-canvas readback on mouseup (commit path).
            // Triggered when the active RasterTool's finish() returns true.
            if let Some(b_id) = self.ctx.pending_tool_readback_b {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    let dims = gpu_brush.canvases.get(&b_id).map(|c| (c.width, c.height));
                    if let Some((_w, _h)) = dims {
                        if let Some(pixels) = gpu_brush.readback_canvas(device, queue, b_id) {
                            let results = RASTER_READBACK_RESULTS.get_or_init(|| {
                                Arc::new(Mutex::new(std::collections::HashMap::new()))
                            });
                            if let Ok(mut map) = results.lock() {
                                map.insert(self.ctx.instance_id_for_readback, RasterReadbackResult {
                                    pixels,
                                });
                            }
                        }
                    }
                }
            }

            // Lazy float GPU canvas initialization.
            // If a float exists but its GPU canvas hasn't been created yet, upload float.pixels now.
            if let Some(ref float_sel) = self.ctx.selection.raster_floating {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    if !gpu_brush.canvases.contains_key(&float_sel.canvas_id) {
                        gpu_brush.ensure_canvas(device, float_sel.canvas_id, float_sel.width, float_sel.height);
                        if let Some(canvas) = gpu_brush.canvases.get(&float_sel.canvas_id) {
                            if float_sel.pixels.is_empty() {
                                canvas.upload(queue, &vec![0u8; (float_sel.width * float_sel.height * 4) as usize]);
                            } else {
                                canvas.upload(queue, &float_sel.pixels);
                            }
                        }
                    }
                }
            }

            // --- GPU brush dispatch ---
            // Dispatch the compute shader for any pending raster dabs from this frame's
            // input event.  Must happen before compositing so the updated canvas texture
            // is sampled correctly when the layer is blitted.
            if let Some(ref pending) = self.ctx.pending_raster_dabs {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    // Ensure the canvas pair exists (creates it if missing or wrong size)
                    gpu_brush.ensure_canvas(
                        device,
                        pending.keyframe_id,
                        pending.canvas_width,
                        pending.canvas_height,
                    );
                    // On stroke start, upload the pre-stroke pixel data to both textures
                    if let Some(ref pixels) = pending.initial_pixels {
                        if let Some(canvas) = gpu_brush.canvases.get(&pending.keyframe_id) {
                            canvas.upload(queue, pixels);
                        }
                    }
                    // Dispatch the compute shader for this frame's dabs
                    if !pending.dabs.is_empty() {
                        gpu_brush.render_dabs(
                            device,
                            queue,
                            pending.keyframe_id,
                            &pending.dabs,
                            pending.dab_bbox,
                            pending.canvas_width,
                            pending.canvas_height,
                        );
                    }
                    // On stroke end, read back the finished canvas and store it so
                    // the next ui() call can create the undo action.
                    if pending.wants_final_readback {
                        if let Some(pixels) = gpu_brush.readback_canvas(
                            device,
                            queue,
                            pending.keyframe_id,
                        ) {
                            let results = RASTER_READBACK_RESULTS.get_or_init(|| {
                                Arc::new(Mutex::new(std::collections::HashMap::new()))
                            });
                            if let Ok(mut map) = results.lock() {
                                map.insert(self.ctx.instance_id_for_readback, RasterReadbackResult {
                                    pixels,
                                });
                            }
                            // Canvas is kept alive: the compositor will still blit it
                            // this frame (painting_canvas is still Some).  render_content
                            // will clear painting_canvas and set pending_canvas_removal,
                            // so the texture is freed at the top of the next prepare().
                        }
                    }
                }
            }

            // --- Raster transform dispatch ---
            // Runs after dab dispatch; uploads anchor pixels and runs the affine-resample
            // shader from anchor → display canvas.
            if let Some(ref dispatch) = self.ctx.pending_transform_dispatch {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    // Ensure anchor canvas at original dimensions.
                    gpu_brush.ensure_canvas(device, dispatch.anchor_canvas_id, dispatch.anchor_w, dispatch.anchor_h);
                    if let Some(canvas) = gpu_brush.canvases.get(&dispatch.anchor_canvas_id) {
                        canvas.upload(queue, &dispatch.anchor_pixels);
                    }
                    // Ensure display canvas at new (transformed) dimensions.
                    gpu_brush.ensure_canvas(device, dispatch.display_canvas_id, dispatch.new_w, dispatch.new_h);
                    // Dispatch the affine-resample shader.
                    let params = crate::gpu_brush::RasterTransformGpuParams {
                        a00: dispatch.a00, a01: dispatch.a01,
                        a10: dispatch.a10, a11: dispatch.a11,
                        b0:  dispatch.b0,  b1:  dispatch.b1,
                        src_w: dispatch.anchor_w, src_h: dispatch.anchor_h,
                        dst_w: dispatch.new_w,    dst_h: dispatch.new_h,
                        _pad0: 0, _pad1: 0,
                    };
                    gpu_brush.render_transform(device, queue, &dispatch.anchor_canvas_id, &dispatch.display_canvas_id, params);

                    // Final commit: readback the display canvas so render_content() can swap it in as the new float.
                    if dispatch.is_final_commit {
                        if let Some(pixels) = gpu_brush.readback_canvas(device, queue, dispatch.display_canvas_id) {
                            let results = TRANSFORM_READBACK_RESULTS.get_or_init(|| {
                                Arc::new(Mutex::new(std::collections::HashMap::new()))
                            });
                            if let Ok(mut map) = results.lock() {
                                map.insert(self.ctx.instance_id_for_readback, TransformReadbackResult {
                                    pixels,
                                    width:  dispatch.new_w,
                                    height: dispatch.new_h,
                                    x: dispatch.new_x,
                                    y: dispatch.new_y,
                                    display_canvas_id: dispatch.display_canvas_id,
                                });
                            }
                        }
                    }
                }
            }

            // --- Gradient fill GPU dispatch ---
            if let Some(ref op) = self.ctx.pending_gradient_op {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    // Ensure both canvases exist.
                    gpu_brush.ensure_canvas(device, op.anchor_canvas_id, op.w, op.h);
                    gpu_brush.ensure_canvas(device, op.display_canvas_id, op.w, op.h);
                    // Upload anchor pixels on the first frame (drag start).
                    if let Some(ref pixels) = op.anchor_pixels {
                        if let Some(canvas) = gpu_brush.canvases.get(&op.anchor_canvas_id) {
                            canvas.upload(queue, pixels);
                        }
                    }
                    // Dispatch gradient fill shader.
                    gpu_brush.apply_gradient_fill(
                        device, queue,
                        &op.anchor_canvas_id,
                        &op.display_canvas_id,
                        &op.stops,
                        (op.start_x, op.start_y),
                        (op.end_x,   op.end_y),
                        op.opacity,
                        op.extend_mode,
                        op.kind,
                    );
                }
            }

            // --- Warp / Liquify GPU dispatch ---
            if !self.ctx.pending_warp_ops.is_empty() {
                if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                    let mut final_commit_result: Option<WarpReadbackResult> = None;

                    for op in self.ctx.pending_warp_ops.iter() {
                        match op {
                            PendingWarpOp::Init { anchor_canvas_id, display_canvas_id, disp_buf_id, w, h, anchor_pixels, is_liquify } => {
                                let (w, h) = (*w, *h);
                                // Always upload anchor_pixels: the GPU canvas may be stale
                                // (e.g. merge-down updated kf.raw_pixels but left GPU canvas with old content).
                                gpu_brush.ensure_canvas(device, *anchor_canvas_id, w, h);
                                if let Some(canvas) = gpu_brush.canvases.get(anchor_canvas_id) {
                                    canvas.upload(queue, anchor_pixels);
                                }
                                gpu_brush.ensure_canvas(device, *display_canvas_id, w, h);
                                // Initialise displacement buffer and populate display canvas = anchor.
                                if !gpu_brush.displacement_bufs.contains_key(disp_buf_id) {
                                    if *is_liquify {
                                        // Liquify needs a full per-pixel buffer.
                                        gpu_brush.create_displacement_buf(device, *disp_buf_id, w, h);
                                    } else {
                                        // Warp uses a 1×1 grid buffer (zero = identity).
                                        gpu_brush.create_displacement_buf(device, *disp_buf_id, 1, 1);
                                    }
                                    gpu_brush.clear_displacement_buf(queue, disp_buf_id);
                                }
                                // Apply identity warp so display canvas immediately shows the anchor.
                                let (gc, gr) = if *is_liquify { (0, 0) } else { (1, 1) };
                                gpu_brush.apply_warp(device, queue, anchor_canvas_id, disp_buf_id, display_canvas_id, None, gc, gr);
                            }
                            PendingWarpOp::WarpApply { anchor_canvas_id, disp_buf_id, display_canvas_id, disp_data, grid_cols, grid_rows, final_commit, layer_id, time, is_float_warp, .. } => {
                                // Resize displacement buffer if grid dimensions changed.
                                let needs_resize = gpu_brush.displacement_bufs.get(disp_buf_id)
                                    .map_or(true, |db| db.width != *grid_cols || db.height != *grid_rows);
                                if needs_resize {
                                    gpu_brush.remove_displacement_buf(disp_buf_id);
                                    gpu_brush.create_displacement_buf(device, *disp_buf_id, *grid_cols, *grid_rows);
                                }
                                gpu_brush.apply_warp(device, queue, anchor_canvas_id, disp_buf_id, display_canvas_id, disp_data.as_deref(), *grid_cols, *grid_rows);
                                if *final_commit {
                                    let after_pixels  = gpu_brush.readback_canvas(device, queue, *display_canvas_id);
                                    let before_pixels = gpu_brush.readback_canvas(device, queue, *anchor_canvas_id);
                                    if let (Some(after), Some(before)) = (after_pixels, before_pixels) {
                                        let canvas = gpu_brush.canvases.get(display_canvas_id);
                                        let (fw, fh) = canvas.map(|c| (c.width, c.height)).unwrap_or((0, 0));
                                        final_commit_result = Some(WarpReadbackResult { layer_id: *layer_id, time: *time, before_pixels: before, after_pixels: after, width: fw, height: fh, display_canvas_id: *display_canvas_id, anchor_canvas_id: *anchor_canvas_id, is_float_warp: *is_float_warp });
                                    }
                                }
                            }
                            PendingWarpOp::LiquifyBrushStep { disp_buf_id, params } => {
                                gpu_brush.liquify_brush_step(device, queue, disp_buf_id, *params);
                            }
                            PendingWarpOp::LiquifyApply { anchor_canvas_id, disp_buf_id, display_canvas_id, final_commit, layer_id, time, is_float_warp, .. } => {
                                // Per-pixel mode: grid_cols = 0.
                                gpu_brush.apply_warp(device, queue, anchor_canvas_id, disp_buf_id, display_canvas_id, None, 0, 0);
                                if *final_commit {
                                    let after_pixels  = gpu_brush.readback_canvas(device, queue, *display_canvas_id);
                                    let before_pixels = gpu_brush.readback_canvas(device, queue, *anchor_canvas_id);
                                    if let (Some(after), Some(before)) = (after_pixels, before_pixels) {
                                        let canvas = gpu_brush.canvases.get(display_canvas_id);
                                        let (fw, fh) = canvas.map(|c| (c.width, c.height)).unwrap_or((0, 0));
                                        final_commit_result = Some(WarpReadbackResult { layer_id: *layer_id, time: *time, before_pixels: before, after_pixels: after, width: fw, height: fh, display_canvas_id: *display_canvas_id, anchor_canvas_id: *anchor_canvas_id, is_float_warp: *is_float_warp });
                                    }
                                }
                            }
                        }
                    }

                    if let Some(result) = final_commit_result {
                        let results = WARP_READBACK_RESULTS.get_or_init(|| {
                            Arc::new(Mutex::new(std::collections::HashMap::new()))
                        });
                        if let Ok(mut map) = results.lock() {
                            map.insert(self.ctx.instance_id_for_readback, result);
                        }
                    }
                }
            }

            // Generate brush preview thumbnails on first use (one-time, blocking readback).
            if let Ok(mut previews) = self.ctx.brush_preview_pixels.try_lock() {
                if previews.is_empty() {
                    if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                        use lightningbeam_core::brush_engine::{BrushEngine, StrokeState};
                        use lightningbeam_core::raster_layer::{StrokeRecord, StrokePoint, RasterBlendMode};
                        use lightningbeam_core::brush_settings::bundled_brushes;

                        const PW: u32 = 120;
                        const PH: u32 = 56;

                        for preset in bundled_brushes() {
                            let preview_radius = (PH as f32 * 0.22).max(2.5);
                            let mut scaled = preset.settings.clone();
                            scaled.radius_log = preview_radius.ln();
                            scaled.slow_tracking = 0.0;
                            scaled.slow_tracking_per_dab = 0.0;

                            let y_lo  = PH as f32 * 0.72;
                            let y_hi  = PH as f32 * 0.28;
                            let x0    = PW as f32 * 0.10;
                            let x1    = PW as f32 * 0.90;
                            let mid_x = (x0 + x1) * 0.5;
                            let mid_y = (y_lo + y_hi) * 0.5;
                            let stroke = StrokeRecord {
                                brush_settings: scaled,
                                color: [0.85f32, 0.88, 1.0, 1.0],
                                blend_mode: RasterBlendMode::Normal,
                                tool_params: [0.0; 4],
                                points: vec![
                                    StrokePoint { x: x0,    y: y_lo,  pressure: 1.0, tilt_x: 0.0, tilt_y: 0.0, timestamp: 0.0 },
                                    StrokePoint { x: mid_x, y: mid_y, pressure: 1.0, tilt_x: 0.0, tilt_y: 0.0, timestamp: 0.0 },
                                    StrokePoint { x: x1,    y: y_hi,  pressure: 1.0, tilt_x: 0.0, tilt_y: 0.0, timestamp: 0.0 },
                                ],
                            };
                            let mut state = StrokeState::new();
                            let (dabs, _) = BrushEngine::compute_dabs(&stroke, &mut state, 0.0);
                            let pixels = gpu_brush.render_to_image(device, queue, &dabs, PW, PH);
                            previews.push((PW, PH, pixels));
                        }
                    }
                }
            }

            let _t_after_gpu_dispatches = std::time::Instant::now();

            let mut image_cache = shared.image_cache.lock().unwrap();
            // Let the cache page image bytes from the project container on a decode miss.
            image_cache.set_container_path(self.ctx.container_path.clone());

            // Preview composites on the shared device, so it can consume hardware-decoded GPU
            // frames — but only the GPU renderer; the CPU fallback needs software frames.
            if let Ok(mut vm) = shared.video_manager.lock() {
                vm.set_render_hardware_ok(!shared.is_cpu_renderer);
                vm.set_preview(true);
            }

            let mut composite_result = if shared.is_cpu_renderer {
                lightningbeam_core::renderer::render_document_for_compositing_cpu(
                    &self.ctx.document,
                    camera_transform,
                    width,
                    height,
                    &mut image_cache,
                    &shared.video_manager,
                    self.ctx.webcam_frame.as_ref(),
                    self.ctx.selection.raster_floating.as_ref(),
                    true,
                )
            } else {
                lightningbeam_core::renderer::render_document_for_compositing(
                    &self.ctx.document,
                    camera_transform,
                    &mut image_cache,
                    &shared.video_manager,
                    self.ctx.webcam_frame.as_ref(),
                    self.ctx.selection.raster_floating.as_ref(),
                    true, // Draw checkerboard for transparent backgrounds in the UI
                )
            };
            // With nothing that could be drawn on, there's no canvas, only its outline (drawn over the top)
            if !self.ctx.document.has_visual_layers() {
                composite_result.background = vello::Scene::new();
                if let Some(pixmap) = &mut composite_result.background_cpu {
                    pixmap.fill(tiny_skia::Color::TRANSPARENT);
                }
            }

            // Onion-skin ghost scenes for the active VECTOR layer (raster ghosts are
            // handled in the render loop). Built at each neighbouring keyframe's time
            // via the isolated-layer renderer; rendered + tinted before the active
            // scene below. `ctx.onion.enabled` is already gated off during playback.
            let mut onion_vector_ghosts: Vec<(vello::Scene, [f32; 3], f32)> = Vec::new();
            if self.ctx.onion.enabled && !shared.is_cpu_renderer {
                if let Some(active_id) = self.ctx.active_layer_id {
                    // Ghosts must be drawn with the same accumulated transform the compositor gave
                    // the active layer's real entry, or a layer inside a transformed group would
                    // have misplaced ghosts. Falls back to the camera transform for top-level.
                    let ghost_base = composite_result.layers.iter()
                        .find(|l| l.layer_id == active_id)
                        .map(|l| l.base_transform)
                        .unwrap_or(camera_transform);
                    if let Some(layer) = self.ctx.document.get_layer(&active_id) {
                        if let lightningbeam_core::layer::AnyLayer::Vector(vl) = layer {
                            let onion = self.ctx.onion;
                            let after = vl.keyframes.partition_point(|kf| kf.time <= self.ctx.playback_time);
                            if after > 0 {
                                let cur = after - 1;
                                let mut want: Vec<(usize, [f32; 3], f32)> = Vec::new();
                                for d in 1..=onion.frames_before {
                                    if cur >= d {
                                        want.push((cur - d, crate::panes::OnionSkinSettings::PAST_TINT,
                                            onion.ghost_opacity(d, onion.frames_before)));
                                    }
                                }
                                for d in 1..=onion.frames_after {
                                    if cur + d < vl.keyframes.len() {
                                        want.push((cur + d, crate::panes::OnionSkinSettings::FUTURE_TINT,
                                            onion.ghost_opacity(d, onion.frames_after)));
                                    }
                                }
                                for (idx, tint, op) in want {
                                    let kf_time = vl.keyframes[idx].time;
                                    let rl = lightningbeam_core::renderer::render_layer_isolated(
                                        &self.ctx.document, kf_time, layer, ghost_base, 1.0,
                                        &mut image_cache, &shared.video_manager,
                                        self.ctx.webcam_frame.as_ref(),
                                    );
                                    if rl.has_content {
                                        onion_vector_ghosts.push((rl.scene, tint, op));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Prefetch: during playback, decode images the upcoming frames will need
            // (a short lookahead) into the bounded cache, so a keyframe that swaps image
            // fills doesn't hitch when the playhead reaches it.
            if self.ctx.is_playing {
                const PREFETCH_LOOKAHEAD: f64 = 0.5;
                let ahead = lightningbeam_core::renderer::assets_needed_at(
                    &self.ctx.document,
                    self.ctx.playback_time + PREFETCH_LOOKAHEAD,
                );
                for id in ahead {
                    if let Some(asset) = self.ctx.document.get_image_asset(&id) {
                        let _ = image_cache.get_or_decode(asset);
                    }
                }
            }

            drop(image_cache);
            let _t_after_scene_build = std::time::Instant::now();

            // Get buffer pool for layer rendering
            let mut buffer_pool = shared.buffer_pool.lock().unwrap();

            // Buffer spec for layer rendering (Vello outputs Rgba8)
            let layer_spec = lightningbeam_core::gpu::BufferSpec::new(
                width,
                height,
                lightningbeam_core::gpu::BufferFormat::Rgba8Srgb,
            );

            // Render parameters for Vello (transparent background for layers)
            let layer_render_params = vello::RenderParams {
                base_color: vello::peniko::Color::TRANSPARENT,
                width,
                height,
                antialiasing_method: aa_method,
            };

            // HDR buffer spec for linear buffers
            let hdr_spec = BufferSpec::new(width, height, BufferFormat::Rgba16Float);

            // F3: bracket the composite section with a GPU timestamp (lazily create the
            // timer; no-op when the adapter lacks timestamp support).
            let ts_supported = device
                .features()
                .contains(crate::gpu_timer::FrameGpuTimer::required_features());
            {
                let mut tg = shared.gpu_timer.lock().unwrap();
                if tg.is_none() && ts_supported {
                    *tg = crate::gpu_timer::FrameGpuTimer::new(device, queue);
                }
                if let Some(t) = tg.as_ref() {
                    t.start(device, queue);
                }
            }
            shared.video_frame_cache.lock().unwrap().begin_frame();

            // F3: CPU breakdown of the composite (the GPU idles waiting on these).
            let mut cput = crate::debug_overlay::CompositeCpuBreakdown::default();

            // First, render background and composite it
            // The background scene contains only a rectangle at document bounds,
            // so we use TRANSPARENT base_color to not fill the whole viewport
            let _bg_timer = crate::frame_log::Timer::new("background");
            // An unchanged background composites its last render
            let bg_fingerprint = if composite_result.background_cpu.is_none() {
                scene_fingerprint(&composite_result.background, width, height, aa_method)
            } else {
                None
            };
            let bg_cached = match (bg_fingerprint, instance_resources.background_cache) {
                (Some(f), Some((cached, handle))) if f == cached && buffer_pool.is_in_use(handle) => Some(handle),
                _ => None,
            };
            if bg_cached.is_none() {
                if let Some((_, old)) = instance_resources.background_cache.take() {
                    buffer_pool.release(old);
                }
            }
            let bg_srgb_handle = bg_cached.unwrap_or_else(|| buffer_pool.acquire(device, layer_spec));
            let bg_hdr_handle = buffer_pool.acquire(device, hdr_spec);
            if let (Some(bg_srgb_view), Some(bg_hdr_view), Some(hdr_view)) = (
                buffer_pool.get_view(bg_srgb_handle),
                buffer_pool.get_view(bg_hdr_handle),
                &instance_resources.hdr_texture_view,
            ) {
              if bg_cached.is_none() {
                // Render background scene with transparent base (scene has the bg rect)
                let bg_render_params = vello::RenderParams {
                    base_color: vello::peniko::Color::TRANSPARENT,
                    width,
                    height,
                    antialiasing_method: aa_method,
                };

                let _t = std::time::Instant::now();
                if let Some(pixmap) = &composite_result.background_cpu {
                    if let Some(tex) = buffer_pool.get_texture(bg_srgb_handle) {
                        upload_pixmap_to_texture(queue, tex, pixmap);
                    }
                } else if let Ok(mut renderer) = shared.renderer.lock() {
                    renderer.render_to_texture(device, queue, &composite_result.background, bg_srgb_view, &bg_render_params).ok();
                }
                cput.vello_ms += _t.elapsed().as_secs_f64() * 1000.0;
              }

                // Convert sRGB to linear HDR
                let mut convert_encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("bg_srgb_to_linear_encoder"),
                });
                let _t = std::time::Instant::now();
                shared.srgb_to_linear.convert(device, &mut convert_encoder, bg_srgb_view, bg_hdr_view);
                cput.convert_ms += _t.elapsed().as_secs_f64() * 1000.0;

                // Composite background onto HDR texture (first layer, clears to dark gray for stage
                // area), in the same submission: each costs a phone's GL driver a few ms
                let bg_compositor_layer = lightningbeam_core::gpu::CompositorLayer::normal(bg_hdr_handle, 1.0);
                let mut encoder = convert_encoder;
                // Clear to dark gray (stage background outside document bounds)
                // Note: stage_bg values are already in linear space for HDR compositing
                let stage_bg = [45.0 / 255.0, 45.0 / 255.0, 48.0 / 255.0, 1.0];
                let _t = std::time::Instant::now();
                shared.compositor.composite(
                    device,
                    queue,
                    &mut encoder,
                    &[bg_compositor_layer],
                    &buffer_pool,
                    hdr_view,
                    Some(stage_bg),
                );
                cput.composite_ms += _t.elapsed().as_secs_f64() * 1000.0;
                let _t = std::time::Instant::now();
                queue.submit(Some(encoder.finish()));
                cput.submit_ms += _t.elapsed().as_secs_f64() * 1000.0;
            }
            buffer_pool.release(bg_hdr_handle);
            match bg_fingerprint {
                Some(f) => instance_resources.background_cache = Some((f, bg_srgb_handle)),
                None => buffer_pool.release(bg_srgb_handle),
            }
            crate::frame_log::parts(&[("bg-cached", if bg_cached.is_some() { 1.0 } else { 0.0 })]);
            drop(_bg_timer);
            let _setup_timer = crate::frame_log::Timer::new("layer-setup");

            // Selection mask for the float canvas blit, if the selection hides any of the float.
            let float_mask_view = shared.float_mask.lock().unwrap().view_for(
                device, queue,
                self.ctx.selection.raster_floating.as_ref(),
                self.ctx.selection.raster_selection.as_ref(),
            );

            // Lock effect processor
            let mut effect_processor = shared.effect_processor.lock().unwrap();

            drop(_setup_timer);
            crate::frame_log::parts(&[("layers", composite_result.layers.len() as f64)]);
            // Now render and composite each layer incrementally
            for rendered_layer in &composite_result.layers {
                let _layer_timer = crate::frame_log::Timer::new(match &rendered_layer.layer_type {
                    RenderedLayerType::Vector => "L-vector",
                    RenderedLayerType::Raster { .. } => "L-raster",
                    RenderedLayerType::Video { .. } => "L-video",
                    RenderedLayerType::Float { .. } => "L-float",
                    RenderedLayerType::Effect { .. } => "L-effect",
                    #[allow(unreachable_patterns)]
                    _ => "L-other",
                });
                // Determine which GPU canvas (if any) to blit for this layer.
                //
                // Priority order:
                // 1. Active tool B canvas (new unified tool render).
                // 2. Legacy painting_canvas (old per-tool render path, kept during migration).
                // 3. Warp/Liquify display canvas.
                // 4. Raster layer texture cache (idle raster layers — bypasses Vello).
                // 5. None → fall through to Vello scene rendering.
                //
                // When painting_float is true, the active tool is working on the float,
                // so the layer itself should still render normally (via Vello or cache).
                let gpu_canvas_kf: Option<uuid::Uuid> = {
                    // 1. New unified tool render: B canvas replaces this layer.
                    let from_tool = self.ctx.active_tool_render.as_ref()
                        .filter(|tr| tr.layer_id == Some(rendered_layer.layer_id))
                        .map(|tr| tr.b_canvas_id);

                    // 2. Legacy painting_canvas (old stroke path).
                    let from_legacy = if self.ctx.painting_float {
                        None
                    } else {
                        self.ctx.painting_canvas
                            .filter(|(layer_id, _)| *layer_id == rendered_layer.layer_id)
                            .map(|(_, kf_id)| kf_id)
                    };

                    // 3. Warp/Liquify display canvas.
                    let from_warp = self.ctx.warp_display
                        .filter(|(layer_id, _)| *layer_id == rendered_layer.layer_id)
                        .map(|(_, display_id)| display_id);

                    // 3b. Skeletal skinning (phase 2c): a raster layer inside a posed armature with
                    // painted weights deforms via GPU skinning → its skinned display canvas.
                    let from_skin = if from_tool.is_none() && from_legacy.is_none() && from_warp.is_none() {
                        if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                            skin_display_for_layer(
                                &self.ctx.document,
                                self.ctx.playback_time,
                                &mut gpu_brush,
                                device,
                                queue,
                                rendered_layer.layer_id,
                                self.ctx.bone_pose_preview.as_ref(),
                            )
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    from_tool.or(from_legacy).or(from_warp).or(from_skin)
                };

                // 4. Raster layer texture cache: for idle raster layers (no active tool canvas).
                // Upload raw_pixels to the cache if texture_dirty; then use the cache entry.
                // If the full pixels aren't resident, fall back to the low-res proxy:
                // (kf_id, logical_w, logical_h) so the blit upscales it to full size.
                let mut raster_proxy_blit: Option<(uuid::Uuid, u32, u32)> = None;
                let _cache_timer = crate::frame_log::Timer::new("raster-cache");
                let raster_cache_kf: Option<uuid::Uuid> = if gpu_canvas_kf.is_none() {
                    // Find the active keyframe for this raster layer.
                    let doc = &self.ctx.document;
                    let raster_kf_id = doc.get_layer(&rendered_layer.layer_id)
                        .and_then(|l| match l {
                            lightningbeam_core::layer::AnyLayer::Raster(rl) => {
                                rl.keyframe_at(self.ctx.playback_time)
                            }
                            _ => None,
                        })
                        .map(|kf| kf.id);

                    if let Some(kf_id) = raster_kf_id {
                        if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                            // Check if we have pixels to upload.
                            let kf_data = doc.get_layer(&rendered_layer.layer_id)
                                .and_then(|l| match l {
                                    lightningbeam_core::layer::AnyLayer::Raster(rl) => {
                                        rl.keyframe_at(self.ctx.playback_time)
                                    }
                                    _ => None,
                                });
                            if let Some(kf) = kf_data {
                                if !kf.raw_pixels.is_empty() {
                                    // Pass dirty=false: the cache entry was already removed
                                    // above via pending_layer_cache_removals when raw_pixels
                                    // changed (undo/redo, stroke commit, etc.).  A cache miss
                                    // triggers upload; a cache hit skips the expensive sRGB
                                    // conversion + GPU write that was firing every frame.
                                    gpu_brush.ensure_layer_texture(
                                        device, queue, kf_id,
                                        &kf.raw_pixels,
                                        kf.width, kf.height,
                                        false,
                                    );
                                    Some(kf_id)
                                } else {
                                    // Empty pixels: if the frame is paged out (lives in the
                                    // container), record a fault-in request so the App pages it
                                    // in at the top of the next frame. A new blank keyframe
                                    // (needs_fault_in == false) has nothing to load — skip it.
                                    if kf.needs_fault_in {
                                        if let Ok(mut reqs) = self.ctx.raster_fault_requests.lock() {
                                            reqs.insert(kf_id);
                                        }
                                    }
                                    // Show the low-res proxy (if decoded) while the full
                                    // pages in, so the cold scrub doesn't flash blank.
                                    if let Some(proxy) = &kf.proxy {
                                        gpu_brush.ensure_proxy_texture(
                                            device, queue, kf_id,
                                            &proxy.pixels, proxy.width, proxy.height,
                                        );
                                        raster_proxy_blit = Some((kf_id, kf.width, kf.height));
                                    }
                                    None
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };

                drop(_cache_timer);
                // Flattening groups multiplies the entry count, so skip entries with nothing to
                // draw rather than burning a full-viewport HDR buffer + Vello pass + composite on
                // them. But keep an empty entry when it still has work: a tool is painting into
                // its GPU canvas, it's the active layer (onion ghosts render in its arm), or it's
                // a float (composited from CPU pixels, has_content aside).
                if !rendered_layer.has_content
                    && gpu_canvas_kf.is_none()
                    && Some(rendered_layer.layer_id) != self.ctx.active_layer_id
                    && !matches!(rendered_layer.layer_type, RenderedLayerType::Float { .. })
                {
                    continue;
                }

                match &rendered_layer.layer_type {
                    RenderedLayerType::Vector => {
                        // Onion-skin ghosts for the active vector layer: each neighbour
                        // scene → sRGB → linear → composite with a screen tint + falloff,
                        // behind the current frame.
                        if Some(rendered_layer.layer_id) == self.ctx.active_layer_id {
                            for (ghost_scene, tint, opacity) in &onion_vector_ghosts {
                                let gsrgb = buffer_pool.acquire(device, layer_spec);
                                let ghdr = buffer_pool.acquire(device, hdr_spec);
                                if let (Some(gsrgb_view), Some(ghdr_view), Some(hdr_view)) = (
                                    buffer_pool.get_view(gsrgb),
                                    buffer_pool.get_view(ghdr),
                                    &instance_resources.hdr_texture_view,
                                ) {
                                    if let Ok(mut renderer) = shared.renderer.lock() {
                                        renderer.render_to_texture(device, queue, ghost_scene, gsrgb_view, &layer_render_params).ok();
                                    }
                                    let mut conv = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                        label: Some("onion_vec_ghost_convert"),
                                    });
                                    shared.srgb_to_linear.convert(device, &mut conv, gsrgb_view, ghdr_view);
                                    queue.submit(Some(conv.finish()));
                                    let cl = lightningbeam_core::gpu::CompositorLayer::new(
                                        ghdr, rendered_layer.opacity * opacity, rendered_layer.blend_mode,
                                    ).with_tint(tint[0], tint[1], tint[2]);
                                    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                        label: Some("onion_vec_ghost_composite"),
                                    });
                                    shared.compositor.composite(device, queue, &mut enc, &[cl], &buffer_pool, hdr_view, None);
                                    queue.submit(Some(enc.finish()));
                                }
                                buffer_pool.release(gsrgb);
                                buffer_pool.release(ghdr);
                            }
                        }

                        // Vector/group layer — render Vello scene → sRGB → linear → composite.
                        let srgb_handle = buffer_pool.acquire(device, layer_spec);
                        let hdr_layer_handle = buffer_pool.acquire(device, hdr_spec);

                        if let (Some(srgb_view), Some(hdr_layer_view), Some(hdr_view)) = (
                            buffer_pool.get_view(srgb_handle),
                            buffer_pool.get_view(hdr_layer_handle),
                            &instance_resources.hdr_texture_view,
                        ) {
                            let _t_vello = std::time::Instant::now();
                            if let Some(pixmap) = &rendered_layer.cpu_pixmap {
                                if let Some(tex) = buffer_pool.get_texture(srgb_handle) {
                                    upload_pixmap_to_texture(queue, tex, pixmap);
                                }
                            } else if let Ok(mut renderer) = shared.renderer.lock() {
                                renderer.render_to_texture(device, queue, &rendered_layer.scene, srgb_view, &layer_render_params).ok();
                            }
                            cput.vello_ms += _t_vello.elapsed().as_secs_f64() * 1000.0;
                            let mut convert_encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("layer_srgb_to_linear_encoder"),
                            });
                            shared.srgb_to_linear.convert(device, &mut convert_encoder, srgb_view, hdr_layer_view);
                            queue.submit(Some(convert_encoder.finish()));

                            let compositor_layer = lightningbeam_core::gpu::CompositorLayer::new(
                                hdr_layer_handle,
                                rendered_layer.opacity,
                                rendered_layer.blend_mode,
                            );
                            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                label: Some("layer_composite_encoder"),
                            });
                            shared.compositor.composite(
                                device, queue, &mut encoder, &[compositor_layer], &buffer_pool, hdr_view, None,
                            );
                            queue.submit(Some(encoder.finish()));
                        }

                        buffer_pool.release(srgb_handle);
                        buffer_pool.release(hdr_layer_handle);
                    }
                    RenderedLayerType::Raster { transform: layer_transform, .. } => {
                        // --- Onion-skin ghosts: the active layer's neighbouring keyframes,
                        // warm-tinted for past / cool for future, faint and behind the
                        // current frame. `ctx.onion.enabled` is already gated off during
                        // playback. Ghosts use the full texture if resident, else the proxy.
                        if self.ctx.onion.enabled
                            && Some(rendered_layer.layer_id) == self.ctx.active_layer_id
                        {
                            let onion = self.ctx.onion;
                            let ghosts: Vec<(uuid::Uuid, u32, u32, [f32; 3], f32)> = {
                                let doc = &self.ctx.document;
                                match doc.get_layer(&rendered_layer.layer_id) {
                                    Some(lightningbeam_core::layer::AnyLayer::Raster(rl)) => {
                                        let after = rl.keyframes.partition_point(|kf| kf.time <= self.ctx.playback_time);
                                        let mut v = Vec::new();
                                        if after > 0 {
                                            let cur = after - 1;
                                            for d in 1..=onion.frames_before {
                                                if cur >= d {
                                                    let kf = &rl.keyframes[cur - d];
                                                    v.push((kf.id, kf.width, kf.height,
                                                        crate::panes::OnionSkinSettings::PAST_TINT,
                                                        onion.ghost_opacity(d, onion.frames_before)));
                                                }
                                            }
                                            for d in 1..=onion.frames_after {
                                                if cur + d < rl.keyframes.len() {
                                                    let kf = &rl.keyframes[cur + d];
                                                    v.push((kf.id, kf.width, kf.height,
                                                        crate::panes::OnionSkinSettings::FUTURE_TINT,
                                                        onion.ghost_opacity(d, onion.frames_after)));
                                                }
                                            }
                                        }
                                        v
                                    }
                                    _ => Vec::new(),
                                }
                            };
                            for (kf_id, lw, lh, tint, opacity) in ghosts {
                                let gh = buffer_pool.acquire(device, hdr_spec);
                                if let (Some(gv), Some(hdr_view)) = (
                                    buffer_pool.get_view(gh),
                                    &instance_resources.hdr_texture_view,
                                ) {
                                    let mut drew = false;
                                    let mut need_fault = false;
                                    if let Ok(mut gpu_brush) = shared.gpu_brush.lock() {
                                        // Resolve a texture, in priority order:
                                        //  1) cached full texture
                                        //  2) resident raw_pixels → upload full (e.g. an
                                        //     unsaved neighbour whose GPU texture evicted)
                                        //  3) in-memory proxy → upload proxy
                                        //  4) none → request a fault-in (seek to a paged-out frame)
                                        let resolved: Option<(u32, u32, bool)> =
                                            if gpu_brush.raster_layer_cache.contains_key(&kf_id) {
                                                gpu_brush.raster_layer_cache.get(&kf_id).map(|c| (c.width, c.height, false))
                                            } else {
                                                let kf = match self.ctx.document.get_layer(&rendered_layer.layer_id) {
                                                    Some(lightningbeam_core::layer::AnyLayer::Raster(rl)) =>
                                                        rl.keyframes.iter().find(|k| k.id == kf_id),
                                                    _ => None,
                                                };
                                                match kf {
                                                    Some(kf) if kf.raw_pixels.len() == (kf.width * kf.height * 4) as usize => {
                                                        gpu_brush.ensure_layer_texture(device, queue, kf_id, &kf.raw_pixels, kf.width, kf.height, false);
                                                        Some((kf.width, kf.height, false))
                                                    }
                                                    Some(kf) if kf.proxy.is_some() => {
                                                        let p = kf.proxy.as_ref().unwrap();
                                                        gpu_brush.ensure_proxy_texture(device, queue, kf_id, &p.pixels, p.width, p.height);
                                                        Some((lw, lh, true))
                                                    }
                                                    Some(kf) if kf.needs_fault_in => { need_fault = true; None }
                                                    _ => None,
                                                }
                                            };
                                        if let Some((sw, sh, is_proxy)) = resolved {
                                            let tex = if is_proxy {
                                                gpu_brush.get_proxy_texture(&kf_id)
                                            } else {
                                                gpu_brush.raster_layer_cache.get(&kf_id)
                                            };
                                            if let Some(canvas) = tex {
                                                let bt = crate::gpu_brush::BlitTransform::new(*layer_transform, sw, sh, width, height)
                                                    .with_tint(tint[0], tint[1], tint[2]);
                                                if is_proxy {
                                                    shared.canvas_blit.blit_smooth(device, queue, canvas.src_view(), gv, &bt, None);
                                                } else {
                                                    shared.canvas_blit.blit(device, queue, canvas.src_view(), gv, &bt, None);
                                                }
                                                drew = true;
                                            }
                                        }
                                    }
                                    if need_fault {
                                        if let Ok(mut reqs) = self.ctx.raster_fault_requests.lock() {
                                            reqs.insert(kf_id);
                                        }
                                    }
                                    if drew {
                                        let cl = lightningbeam_core::gpu::CompositorLayer::new(
                                            gh, rendered_layer.opacity * opacity, rendered_layer.blend_mode,
                                        );
                                        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                            label: Some("onion_ghost_encoder"),
                                        });
                                        shared.compositor.composite(device, queue, &mut enc, &[cl], &buffer_pool, hdr_view, None);
                                        queue.submit(Some(enc.finish()));
                                    }
                                }
                                buffer_pool.release(gh);
                            }
                        }

                        // Raster layer — GPU canvas blit directly to HDR (bypasses Vello).
                        // Tool override canvas (gpu_canvas_kf) takes priority over cached
                        // texture; if neither full-res source is present, the low-res proxy.
                        let full_kf = gpu_canvas_kf.or(raster_cache_kf);
                        if full_kf.is_some() || raster_proxy_blit.is_some() {
                            // An ordinary layer blends straight onto the stage, as compositing it
                            // would, without a full-screen layer buffer and a pass to composite it
                            let direct = rendered_layer.opacity >= 1.0
                                && rendered_layer.blend_mode == lightningbeam_core::gpu::BlendMode::Normal;
                            let hdr_layer_handle = buffer_pool.acquire(device, hdr_spec);
                            if let (Some(hdr_layer_view), Some(hdr_view)) = (
                                buffer_pool.get_view(hdr_layer_handle),
                                &instance_resources.hdr_texture_view,
                            ) {
                                let target = if direct { hdr_view } else { hdr_layer_view };
                                if let Ok(gpu_brush) = shared.gpu_brush.lock() {
                                    // Pick the source texture and the LOGICAL dims the blit
                                    // should map it to. A full texture uses its own dims; a
                                    // proxy uses the keyframe's full dims so it upscales.
                                    // Without a tool, only the cache is up to date: a tool
                                    // may have left a canvas for the keyframe.
                                    let blit = if let Some(use_kf_id) = full_kf {
                                        gpu_canvas_kf.and_then(|id| gpu_brush.canvases.get(&id))
                                            .or_else(|| gpu_brush.raster_layer_cache.get(&use_kf_id))
                                            .map(|c| (c, c.width, c.height, false))
                                    } else if let Some((pkf, lw, lh)) = raster_proxy_blit {
                                        gpu_brush.get_proxy_texture(&pkf).map(|c| (c, lw, lh, true))
                                    } else {
                                        None
                                    };
                                    if let Some((canvas, logical_w, logical_h, is_proxy)) = blit {
                                        let bt = crate::gpu_brush::BlitTransform::new(
                                            *layer_transform,
                                            logical_w, logical_h,
                                            width, height,
                                        );
                                        // Proxies are upscaled, so sample them bilinearly;
                                        // the real canvas stays nearest (crisp pixels).
                                        match (is_proxy, direct) {
                                            (true, false) => shared.canvas_blit.blit_smooth(device, queue, canvas.src_view(), target, &bt, None),
                                            (false, false) => shared.canvas_blit.blit(device, queue, canvas.src_view(), target, &bt, None),
                                            (true, true) => shared.canvas_blit.blit_smooth_over(device, queue, canvas.src_view(), target, &bt),
                                            (false, true) => shared.canvas_blit.blit_over(device, queue, canvas.src_view(), target, &bt),
                                        }
                                    }
                                }
                              if !direct {
                                let compositor_layer = lightningbeam_core::gpu::CompositorLayer::new(
                                    hdr_layer_handle,
                                    rendered_layer.opacity,
                                    rendered_layer.blend_mode,
                                );
                                let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                    label: Some("raster_composite_encoder"),
                                });
                                shared.compositor.composite(
                                    device, queue, &mut encoder, &[compositor_layer], &buffer_pool, hdr_view, None,
                                );
                                queue.submit(Some(encoder.finish()));
                              }
                            }
                            buffer_pool.release(hdr_layer_handle);
                        }
                    }
                    RenderedLayerType::Video { instances } => {
                        // Video layer — per-instance: (cached) frame texture → blit → composite.
                        for inst in instances {
                            if inst.gpu.is_none() && inst.rgba_data.is_empty() { continue; }
                            let hdr_layer_handle = buffer_pool.acquire(device, hdr_spec);
                            if let (Some(hdr_layer_view), Some(hdr_view)) = (
                                buffer_pool.get_view(hdr_layer_handle),
                                &instance_resources.hdr_texture_view,
                            ) {
                                let _t = std::time::Instant::now();
                                let bt = crate::gpu_brush::BlitTransform::new(
                                    inst.transform, inst.width, inst.height, width, height,
                                );
                                if let Some(gpu) = &inst.gpu {
                                    // Hardware-decoded NV12 plane textures → linear RGB, no CPU upload.
                                    let y_view = gpu.y.create_view(&Default::default());
                                    let uv_view = gpu.uv.create_view(&Default::default());
                                    shared.nv12_blit.blit(
                                        device, queue, &y_view, &uv_view, hdr_layer_view, &bt,
                                        gpu.full_range, gpu.coeffs, gpu.transfer, gpu.primaries,
                                    );
                                } else {
                                    // Reuse the GPU texture for this frame if it's unchanged (a
                                    // static/paused video → no CPU conversion, alloc, or upload).
                                    let tex_view = shared
                                        .video_frame_cache
                                        .lock()
                                        .unwrap()
                                        .texture_view(device, queue, &inst.rgba_data, inst.width, inst.height);
                                    shared.canvas_blit.blit_straight(device, queue, &tex_view, hdr_layer_view, &bt, None);
                                }
                                cput.blit_ms += _t.elapsed().as_secs_f64() * 1000.0;

                                let compositor_layer = lightningbeam_core::gpu::CompositorLayer::new(
                                    hdr_layer_handle,
                                    inst.opacity,
                                    lightningbeam_core::gpu::BlendMode::Normal,
                                );
                                let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                    label: Some("video_composite_encoder"),
                                });
                                let _t = std::time::Instant::now();
                                shared.compositor.composite(
                                    device, queue, &mut encoder, &[compositor_layer], &buffer_pool, hdr_view, None,
                                );
                                cput.composite_ms += _t.elapsed().as_secs_f64() * 1000.0;
                                let _t = std::time::Instant::now();
                                queue.submit(Some(encoder.finish()));
                                cput.submit_ms += _t.elapsed().as_secs_f64() * 1000.0;
                            }
                            buffer_pool.release(hdr_layer_handle);
                        }
                    }
                    RenderedLayerType::Float { canvas_id: float_canvas_id, x: float_x, y: float_y, width: fw, height: fh, transform: layer_transform, pixels: _ } => {
                        // Floating raster selection — now composited at the correct z-position
                        // (immediately above its parent layer) rather than on top of everything.
                        //
                        // Override priority:
                        //   1. transform_display: transform tool is active on the float.
                        //   2. active_tool_render (layer_id=None): unified tool on the float.
                        //   3. float_canvas_id from this entry: normal float display.
                        let blit_params: Option<(uuid::Uuid, i32, i32, u32, u32)> =
                            if let Some(ref td) = self.ctx.transform_display {
                                Some((td.display_canvas_id, td.x, td.y, td.w, td.h))
                            } else if let Some(ref tr) = self.ctx.active_tool_render.as_ref().filter(|tr| tr.layer_id.is_none()) {
                                Some((tr.b_canvas_id, tr.x, tr.y, tr.width, tr.height))
                            } else {
                                Some((*float_canvas_id, *float_x, *float_y, *fw, *fh))
                            };

                        if let Some((blit_canvas_id, blit_x, blit_y, blit_w, blit_h)) = blit_params {
                            if let Ok(gpu_brush) = shared.gpu_brush.lock() {
                                if let Some(canvas) = gpu_brush.canvases.get(&blit_canvas_id) {
                                    let float_hdr_handle = buffer_pool.acquire(device, hdr_spec);
                                    if let (Some(fhdr_view), Some(hdr_view)) = (
                                        buffer_pool.get_view(float_hdr_handle),
                                        &instance_resources.hdr_texture_view,
                                    ) {
                                        // float_canvas_px → viewport_px:
                                        //   layer_transform maps doc_px → viewport_px
                                        //   translate(blit_x, blit_y) maps float_canvas_px → doc_px
                                        let float_to_vp = *layer_transform
                                            * Affine::translate((blit_x as f64, blit_y as f64));
                                        let bt = crate::gpu_brush::BlitTransform::new(
                                            float_to_vp, blit_w, blit_h, width, height,
                                        );
                                        shared.canvas_blit.blit(
                                            device, queue, canvas.src_view(), fhdr_view, &bt,
                                            float_mask_view.as_ref(),
                                        );
                                        let float_layer = lightningbeam_core::gpu::CompositorLayer::normal(float_hdr_handle, 1.0);
                                        let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                            label: Some("float_canvas_composite"),
                                        });
                                        shared.compositor.composite(device, queue, &mut enc, &[float_layer], &buffer_pool, hdr_view, None);
                                        queue.submit(Some(enc.finish()));
                                    }
                                    buffer_pool.release(float_hdr_handle);
                                }
                            }
                        }
                    }
                    RenderedLayerType::Effect { effect_instances } => {
                        // Effect layer - apply effects to the current HDR accumulator
                        let current_time = self.ctx.document.current_time;

                        for effect_instance in effect_instances {
                            // Get effect definition from document
                            let Some(effect_def) = self.ctx.document.get_effect_definition(&effect_instance.clip_id) else {
                                println!("Effect definition not found for clip_id: {:?}", effect_instance.clip_id);
                                continue;
                            };

                            // Compile effect if needed
                            if !effect_processor.is_compiled(&effect_def.id) {
                                let success = effect_processor.compile_effect(device, effect_def);
                                if !success {
                                    eprintln!("Failed to compile effect: {}", effect_def.name);
                                    continue;
                                }
                                println!("Compiled effect: {}", effect_def.name);
                            }

                            // Create EffectInstance from ClipInstance for the processor
                            // For now, create a simple effect instance with default parameters
                            let tempo_map = self.ctx.document.tempo_map();
                            let effect_end_beats = effect_instance.timeline_start
                                + effect_instance.effective_duration(
            ClipDuration::Seconds(Seconds(lightningbeam_core::effect::EFFECT_DURATION)),
            tempo_map,
        );
                            let effect_inst = lightningbeam_core::effect::EffectInstance::new(
                                effect_def,
                                tempo_map.beats_to_seconds(effect_instance.timeline_start).seconds_to_f64(),
                                tempo_map.beats_to_seconds(effect_end_beats).seconds_to_f64(),
                            );

                            // Acquire temp buffer for effect output (HDR format)
                            let effect_output_handle = buffer_pool.acquire(device, hdr_spec);

                            if let (Some(hdr_view), Some(effect_output_view)) = (
                                &instance_resources.hdr_texture_view,
                                buffer_pool.get_view(effect_output_handle),
                            ) {
                                let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                    label: Some("effect_encoder"),
                                });

                                // Apply effect: HDR accumulator → effect output buffer
                                let applied = effect_processor.apply_effect(
                                    device,
                                    queue,
                                    &mut encoder,
                                    effect_def,
                                    &effect_inst,
                                    hdr_view,
                                    effect_output_view,
                                    width,
                                    height,
                                    current_time,
                                );

                                if applied {
                                    queue.submit(Some(encoder.finish()));

                                    // Copy effect output back to HDR accumulator
                                    // We need to blit the effect result back to the HDR texture
                                    let mut copy_encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                                        label: Some("effect_copy_encoder"),
                                    });

                                    // Use compositor to copy (with opacity 1.0, replacing content)
                                    let effect_layer = lightningbeam_core::gpu::CompositorLayer::normal(
                                        effect_output_handle,
                                        rendered_layer.opacity, // Apply effect layer opacity
                                    );
                                    shared.compositor.composite(
                                        device,
                                        queue,
                                        &mut copy_encoder,
                                        &[effect_layer],
                                        &buffer_pool,
                                        hdr_view,
                                        Some([0.0, 0.0, 0.0, 0.0]), // Clear with transparent (we're replacing)
                                    );
                                    queue.submit(Some(copy_encoder.finish()));
                                } else {
                                    eprintln!("Effect {} failed to apply", effect_def.name);
                                }
                            }

                            buffer_pool.release(effect_output_handle);
                        }
                    }
                }
            }

            drop(effect_processor);

            // When editing inside a clip: dim overlay + re-render the clip at full opacity
            if let (Some(parent_layer_id), Some(instance_id)) = (self.ctx.editing_parent_layer_id, self.ctx.editing_instance_id) {
                // 1. Render dim overlay scene
                let mut dim_scene = vello::Scene::new();
                let doc_rect = vello::kurbo::Rect::new(0.0, 0.0, self.ctx.document.width, self.ctx.document.height);
                dim_scene.fill(
                    vello::peniko::Fill::NonZero,
                    camera_transform,
                    vello::peniko::Color::new([0.0, 0.0, 0.0, 0.5]),
                    None,
                    &doc_rect,
                );

                // Composite dim overlay onto HDR texture
                let dim_srgb_handle = buffer_pool.acquire(device, lightningbeam_core::gpu::BufferSpec::new(width, height, lightningbeam_core::gpu::BufferFormat::Rgba8Srgb));
                let dim_hdr_handle = buffer_pool.acquire(device, lightningbeam_core::gpu::BufferSpec::new(width, height, BufferFormat::Rgba16Float));
                if let (Some(dim_srgb_view), Some(dim_hdr_view), Some(hdr_view)) = (
                    buffer_pool.get_view(dim_srgb_handle),
                    buffer_pool.get_view(dim_hdr_handle),
                    &instance_resources.hdr_texture_view,
                ) {
                    let dim_params = vello::RenderParams {
                        base_color: vello::peniko::Color::TRANSPARENT,
                        width, height,
                        antialiasing_method: aa_method,
                    };
                    if let Ok(mut renderer) = shared.renderer.lock() {
                        renderer.render_to_texture(device, queue, &dim_scene, dim_srgb_view, &dim_params).ok();
                    }
                    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("dim_srgb_to_linear") });
                    shared.srgb_to_linear.convert(device, &mut enc, dim_srgb_view, dim_hdr_view);
                    queue.submit(Some(enc.finish()));

                    let dim_layer = lightningbeam_core::gpu::CompositorLayer::normal(dim_hdr_handle, 1.0);
                    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("dim_composite") });
                    shared.compositor.composite(device, queue, &mut enc, &[dim_layer], &buffer_pool, hdr_view, None);
                    queue.submit(Some(enc.finish()));
                }
                buffer_pool.release(dim_srgb_handle);
                buffer_pool.release(dim_hdr_handle);

                // 2. Re-render the clip instance at full opacity
                let mut clip_scene = vello::Scene::new();
                let mut image_cache = shared.image_cache.lock().unwrap();
                lightningbeam_core::renderer::render_single_clip_instance(
                    &self.ctx.document,
                    &mut clip_scene,
                    camera_transform,
                    &parent_layer_id,
                    &instance_id,
                    &mut image_cache,
                    &shared.video_manager,
                );
                drop(image_cache);

                let clip_srgb_handle = buffer_pool.acquire(device, lightningbeam_core::gpu::BufferSpec::new(width, height, lightningbeam_core::gpu::BufferFormat::Rgba8Srgb));
                let clip_hdr_handle = buffer_pool.acquire(device, lightningbeam_core::gpu::BufferSpec::new(width, height, BufferFormat::Rgba16Float));
                if let (Some(clip_srgb_view), Some(clip_hdr_view), Some(hdr_view)) = (
                    buffer_pool.get_view(clip_srgb_handle),
                    buffer_pool.get_view(clip_hdr_handle),
                    &instance_resources.hdr_texture_view,
                ) {
                    let clip_params = vello::RenderParams {
                        base_color: vello::peniko::Color::TRANSPARENT,
                        width, height,
                        antialiasing_method: aa_method,
                    };
                    if let Ok(mut renderer) = shared.renderer.lock() {
                        renderer.render_to_texture(device, queue, &clip_scene, clip_srgb_view, &clip_params).ok();
                    }
                    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("clip_srgb_to_linear") });
                    shared.srgb_to_linear.convert(device, &mut enc, clip_srgb_view, clip_hdr_view);
                    queue.submit(Some(enc.finish()));

                    let clip_layer = lightningbeam_core::gpu::CompositorLayer::normal(clip_hdr_handle, 1.0);
                    let mut enc = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("clip_composite") });
                    shared.compositor.composite(device, queue, &mut enc, &[clip_layer], &buffer_pool, hdr_view, None);
                    queue.submit(Some(enc.finish()));
                }
                buffer_pool.release(clip_srgb_handle);
                buffer_pool.release(clip_hdr_handle);
            }

            // Advance frame counter for buffer cleanup
            buffer_pool.next_frame();
            drop(buffer_pool);

            // F3: close the GPU timestamp bracket + publish the composite measurement.
            {
                let layers = composite_result.layers.len() as u32;
                // Submits aren't counted per-site; estimate from the per-layer pattern
                // (bg ~3 + ~2 per layer). Drops toward ~1 once the passes are batched.
                let submits_est = 3 + 2 * layers;
                let mut tg = shared.gpu_timer.lock().unwrap();
                if let Some(t) = tg.as_mut() {
                    t.end(device, queue);
                    crate::debug_overlay::update_gpu_composite(true, t.last_ms(), layers, submits_est);
                } else {
                    crate::debug_overlay::update_gpu_composite(false, 0.0, layers, submits_est);
                }
            }
            crate::debug_overlay::update_composite_cpu(cput);
            shared.video_frame_cache.lock().unwrap().evict_stale();

            // --- Frame timing report ---
            let _t_end = std::time::Instant::now();
            let total_ms = (_t_end - _t_prepare_start).as_secs_f64() * 1000.0;
            let removals_ms = (_t_after_removals - _t_prepare_start).as_secs_f64() * 1000.0;
            let gpu_dispatches_ms = (_t_after_gpu_dispatches - _t_after_removals).as_secs_f64() * 1000.0;
            let scene_build_ms = (_t_after_scene_build - _t_after_gpu_dispatches).as_secs_f64() * 1000.0;
            let composite_ms = (_t_end - _t_after_scene_build).as_secs_f64() * 1000.0;
            crate::debug_overlay::update_prepare_timing(
                total_ms, removals_ms, gpu_dispatches_ms, scene_build_ms, composite_ms,
            );

            // For drag preview and other overlays, we still need a scene
            // Create an empty scene - the composited result is already in hdr_texture
            vello::Scene::new()
        } else {
            // Legacy single-scene rendering
            let mut scene = vello::Scene::new();
            let mut image_cache = shared.image_cache.lock().unwrap();

            lightningbeam_core::renderer::render_document_with_transform(
                &self.ctx.document,
                &mut scene,
                camera_transform,
                &mut image_cache,
                &shared.video_manager,
            );

            // When editing inside a clip: dim overlay + re-render the clip at full opacity
            if let (Some(parent_layer_id), Some(instance_id)) = (self.ctx.editing_parent_layer_id, self.ctx.editing_instance_id) {
                // Semi-transparent dim overlay
                let doc_rect = vello::kurbo::Rect::new(0.0, 0.0, self.ctx.document.width, self.ctx.document.height);
                scene.fill(
                    vello::peniko::Fill::NonZero,
                    camera_transform,
                    vello::peniko::Color::new([0.0, 0.0, 0.0, 0.5]),
                    None,
                    &doc_rect,
                );
                // Re-render the clip instance on top
                lightningbeam_core::renderer::render_single_clip_instance(
                    &self.ctx.document,
                    &mut scene,
                    camera_transform,
                    &parent_layer_id,
                    &instance_id,
                    &mut image_cache,
                    &shared.video_manager,
                );
            }

            drop(image_cache);
            scene
        };

        let _t_overlay_build = std::time::Instant::now();
        // Active raster-layer border: a black+yellow dashed outline of the layer's canvas bounds (in
        // document space) so its size is visible — especially when it differs from the document (e.g.
        // after a doc resize). Two strokes sharing one dash pattern, offset by a dash so the yellow
        // fills the black's gaps → interlocking black/yellow marching-ants.
        if let Some(active_id) = self.ctx.active_layer_id {
            if let Some(lightningbeam_core::layer::AnyLayer::Raster(rl)) = self.ctx.document.get_layer(&active_id) {
                // Use playback_time (clip-local when editing a movie clip) like every other
                // keyframe lookup in prepare(), and overlay_transform so the outline tracks the
                // layer's pixels through any clip-instance affine (it equals camera_transform
                // outside clip-edit mode).
                if let Some(kf) = rl.keyframe_at(self.ctx.playback_time) {
                    let rect = vello::kurbo::Rect::new(0.0, 0.0, kf.width as f64, kf.height as f64);
                    // Sizes are in document space; divide by zoom so they're ~constant on screen.
                    let inv_zoom = 1.0 / (self.ctx.zoom as f64).max(1e-3);
                    let stroke_w = 1.5 * inv_zoom;
                    let dash = 6.0 * inv_zoom;
                    let pattern = [dash, dash];
                    scene.stroke(
                        &vello::kurbo::Stroke::new(stroke_w).with_dashes(0.0, pattern),
                        overlay_transform,
                        vello::peniko::Color::new([0.0, 0.0, 0.0, 1.0]),
                        None,
                        &rect,
                    );
                    scene.stroke(
                        &vello::kurbo::Stroke::new(stroke_w).with_dashes(dash, pattern),
                        overlay_transform,
                        vello::peniko::Color::new([1.0, 0.85, 0.0, 1.0]),
                        None,
                        &rect,
                    );
                }
            }
        }

        // Active text-layer border: the same black/yellow marching-ants outline as
        // raster, around the text box bounds (so its size is visible while selected).
        if let Some(active_id) = self.ctx.active_layer_id {
            if let Some(lightningbeam_core::layer::AnyLayer::Text(tl)) = self.ctx.document.get_layer(&active_id) {
                let rect = vello::kurbo::Rect::from_origin_size(
                    tl.box_origin,
                    (tl.box_width, tl.box_height),
                );
                let inv_zoom = 1.0 / (self.ctx.zoom as f64).max(1e-3);
                let stroke_w = 1.5 * inv_zoom;
                let dash = 6.0 * inv_zoom;
                let pattern = [dash, dash];
                scene.stroke(
                    &vello::kurbo::Stroke::new(stroke_w).with_dashes(0.0, pattern),
                    overlay_transform,
                    vello::peniko::Color::new([0.0, 0.0, 0.0, 1.0]),
                    None,
                    &rect,
                );
                scene.stroke(
                    &vello::kurbo::Stroke::new(stroke_w).with_dashes(dash, pattern),
                    overlay_transform,
                    vello::peniko::Color::new([1.0, 0.85, 0.0, 1.0]),
                    None,
                    &rect,
                );

                // 8 resize handles (corners + edge midpoints), constant screen size.
                let (ox, oy, bw, bh) = (tl.box_origin.x, tl.box_origin.y, tl.box_width, tl.box_height);
                let hs = 4.0 * inv_zoom;
                let handle_pts = [
                    (ox, oy), (ox + bw, oy), (ox + bw, oy + bh), (ox, oy + bh),
                    (ox + bw * 0.5, oy), (ox + bw, oy + bh * 0.5),
                    (ox + bw * 0.5, oy + bh), (ox, oy + bh * 0.5),
                ];
                for (hx, hy) in handle_pts {
                    let hr = vello::kurbo::Rect::new(hx - hs, hy - hs, hx + hs, hy + hs);
                    scene.fill(vello::peniko::Fill::NonZero, overlay_transform,
                        vello::peniko::Color::new([1.0, 1.0, 1.0, 1.0]), None, &hr);
                    scene.stroke(&vello::kurbo::Stroke::new(stroke_w), overlay_transform,
                        vello::peniko::Color::new([0.0, 0.0, 0.0, 1.0]), None, &hr);
                }
            }
        }

        // In-place text editing: Vello-drawn selection highlight + caret for the layer
        // being edited (egui drives the input; we render the caret ourselves so it tracks
        // any clip-instance transform). Byte offsets come from the egui field's cursor.
        if let Some((edit_id, sel_start, sel_end)) = self.ctx.text_edit {
            if let Some(lightningbeam_core::layer::AnyLayer::Text(tl)) = self.ctx.document.get_layer(&edit_id) {
                use vello::peniko::{Color, Fill};
                let box_xf = overlay_transform * vello::kurbo::Affine::translate((tl.box_origin.x, tl.box_origin.y));
                let content = tl.content_at(self.ctx.playback_time);
                let max_w = tl.box_width as f32;
                // Selection highlight (behind would be ideal; semi-transparent so glyphs show through).
                let (lo, hi) = (sel_start.min(sel_end), sel_start.max(sel_end));
                for (x0, y0, x1, y1) in lightningbeam_core::fonts::selection_geometry(content, max_w, lo, hi) {
                    let r = vello::kurbo::Rect::new(x0, y0, x1, y1);
                    scene.fill(Fill::NonZero, box_xf, Color::new([0.30, 0.55, 1.0, 0.35]), None, &r);
                }
                // Caret at the primary cursor (sel_end).
                if let Some((x0, y0, x1, y1)) = lightningbeam_core::fonts::caret_geometry(content, max_w, sel_end) {
                    let r = vello::kurbo::Rect::new(x0, y0, x1.max(x0 + 1.0), y1);
                    scene.fill(Fill::NonZero, box_xf, Color::new([0.05, 0.05, 0.05, 1.0]), None, &r);
                }
            }
        }

        // Render drag preview objects with transparency
        if let (Some(delta), Some(active_layer_id)) = (self.ctx.drag_delta, self.ctx.active_layer_id) {
            if let Some(layer) = self.ctx.document.get_layer(&active_layer_id) {
                if let lightningbeam_core::layer::AnyLayer::Vector(vector_layer) = layer {
                    if let lightningbeam_core::tool::ToolState::DraggingSelection { ref original_positions, .. } = self.ctx.tool_state {
                        use vello::peniko::Color;

                        // Render each object at its preview position (original + delta)
                        for (object_id, original_pos) in original_positions {
                            // TODO: DCEL - shape drag preview disabled during migration
                            // (was: get_shape_in_keyframe for drag preview rendering)

                            // Try clip instance
                            if let Some(clip_inst) = vector_layer.clip_instances.iter().find(|ci| ci.id == *object_id) {
                                // Render clip at preview position
                                // For now, just render the bounding box outline in semi-transparent blue
                                let new_x = original_pos.x + delta.x;
                                let new_y = original_pos.y + delta.y;

                                use vello::kurbo::Stroke;
                                let clip_transform = Affine::translate((new_x, new_y));
                                let combined_transform = overlay_transform * clip_transform;

                                // Calculate clip bounds for preview
                                let start_secs = self.ctx.document.tempo_map().beats_to_seconds(clip_inst.timeline_start).seconds_to_f64();
                                let clip_time = ((self.ctx.playback_time - start_secs) * clip_inst.playback_speed) + clip_inst.trim_start.raw();
                                let content_bounds = if let Some(vector_clip) = self.ctx.document.get_vector_clip(&clip_inst.clip_id) {
                                    vector_clip.calculate_content_bounds(&self.ctx.document, clip_time)
                                } else if let Some(video_clip) = self.ctx.document.get_video_clip(&clip_inst.clip_id) {
                                    use vello::kurbo::Rect as KurboRect;
                                    KurboRect::new(0.0, 0.0, video_clip.width, video_clip.height)
                                } else {
                                    continue;
                                };

                                // Draw preview outline
                                let alpha_color = Color::from_rgba8(255, 150, 100, 150); // Orange, semi-transparent
                                let stroke_width = 2.0 / self.ctx.zoom.max(0.5) as f64;
                                scene.stroke(
                                    &Stroke::new(stroke_width),
                                    combined_transform,
                                    alpha_color,
                                    None,
                                    &content_bounds,
                                );
                            }
                        }
                    }
                }
            }
        }

        // Render selection overlays (outlines, handles, marquee)
        if let Some(active_layer_id) = self.ctx.active_layer_id {
            if let Some(layer) = self.ctx.document.get_layer(&active_layer_id) {
                if let lightningbeam_core::layer::AnyLayer::Vector(vector_layer) = layer {
                    use vello::peniko::{Color, Fill};
                    use vello::kurbo::{Circle, Rect as KurboRect, Stroke};

                    let selection_color = Color::from_rgb8(0, 120, 255); // Blue
                    let stroke_width = 2.0 / self.ctx.zoom.max(0.5) as f64;

                    // 1. Draw selection stipple overlay on selected DCEL elements + clip outlines
                    // NOTE: Skip this if Transform tool is active (it has its own handles)
                    if !self.ctx.selection.is_empty() && !matches!(self.ctx.selected_tool, Tool::Transform) {
                        // Draw Flash-style stipple pattern on selected edges and faces
                        if self.ctx.selection.has_geometry_selection() {
                            if let Some(graph) = vector_layer.graph_at_time(self.ctx.playback_time) {
                                let stipple_brush = selection_stipple_brush();
                                // brush_transform scales the stipple so 1 pattern pixel = 1 screen pixel.
                                // The shape is in document space, transformed to screen by overlay_transform
                                // (which includes zoom). The brush tiles in document space by default,
                                // so we scale it by 1/zoom to make each 2x2 tile = 2x2 screen pixels.
                                let inv_zoom = 1.0 / self.ctx.zoom as f64;
                                let brush_xform = Some(Affine::scale(inv_zoom));

                                // Stipple selected fills
                                for &fill_id in self.ctx.selection.selected_fills() {
                                    let fill = graph.fill(fill_id);
                                    if fill.deleted { continue; }
                                    let path = graph.fill_to_bezpath(fill_id);
                                    scene.fill(
                                        Fill::NonZero,
                                        overlay_transform,
                                        stipple_brush,
                                        brush_xform,
                                        &path,
                                    );
                                }

                                // Stipple selected edges
                                for &edge_id in self.ctx.selection.selected_edges() {
                                    let edge = graph.edge(edge_id);
                                    if edge.deleted { continue; }
                                    let width = edge.stroke_style.as_ref()
                                        .map(|s| s.width)
                                        .unwrap_or(2.0);
                                    let mut path = vello::kurbo::BezPath::new();
                                    path.move_to(edge.curve.p0);
                                    path.curve_to(edge.curve.p1, edge.curve.p2, edge.curve.p3);
                                    scene.stroke(
                                        &Stroke::new(width),
                                        overlay_transform,
                                        stipple_brush,
                                        brush_xform,
                                        &path,
                                    );
                                }
                            }
                        }

                        // Also draw selection outlines for clip instances
                        for &clip_id in self.ctx.selection.clip_instances() {
                            if let Some(clip_instance) = vector_layer.clip_instances.iter().find(|ci| ci.id == clip_id) {
                                // Skip clip instances not active at current time (compare in seconds).
                                let clip_dur = ClipDuration::Seconds(
                                    self.ctx.document.get_clip_duration(&clip_instance.clip_id).unwrap_or(Seconds::ZERO),
                                );
                                let tempo_map = self.ctx.document.tempo_map();
                                let start_secs = tempo_map.beats_to_seconds(clip_instance.timeline_start).seconds_to_f64();
                                let instance_end = tempo_map.beats_to_seconds(
                                    clip_instance.timeline_start + clip_instance.effective_duration(clip_dur, tempo_map)
                                ).seconds_to_f64();
                                if self.ctx.playback_time < start_secs || self.ctx.playback_time >= instance_end {
                                    continue;
                                }

                                // Calculate clip-local time
                                let clip_time = ((self.ctx.playback_time - start_secs) * clip_instance.playback_speed) + clip_instance.trim_start.raw();

                                // Get dynamic clip bounds from content at current time
                                let bbox = if let Some(vector_clip) = self.ctx.document.get_vector_clip(&clip_instance.clip_id) {
                                    vector_clip.calculate_content_bounds(&self.ctx.document, clip_time)
                                } else if let Some(video_clip) = self.ctx.document.get_video_clip(&clip_instance.clip_id) {
                                    KurboRect::new(0.0, 0.0, video_clip.width, video_clip.height)
                                } else {
                                    continue; // Clip not found or is audio
                                };


                                // Apply clip instance transform and camera transform
                                let clip_transform = clip_instance.transform.to_affine();
                                let combined_transform = overlay_transform * clip_transform;

                                // Draw selection outline with different color for clip instances
                                let clip_selection_color = Color::from_rgb8(255, 120, 0); // Orange
                                scene.stroke(
                                    &Stroke::new(stroke_width),
                                    combined_transform,
                                    clip_selection_color,
                                    None,
                                    &bbox,
                                );

                                // Draw corner handles (4 circles at corners)
                                let handle_radius = (6.0 / self.ctx.zoom.max(0.5) as f64).max(4.0);
                                let corners = [
                                    (bbox.x0, bbox.y0),
                                    (bbox.x1, bbox.y0),
                                    (bbox.x1, bbox.y1),
                                    (bbox.x0, bbox.y1),
                                ];

                                for (x, y) in corners {
                                    let corner_circle = Circle::new((x, y), handle_radius);
                                    // Fill with orange
                                    scene.fill(
                                        Fill::NonZero,
                                        combined_transform,
                                        clip_selection_color,
                                        None,
                                        &corner_circle,
                                    );
                                    // White outline
                                    scene.stroke(
                                        &Stroke::new(1.0),
                                        combined_transform,
                                        Color::from_rgb8(255, 255, 255),
                                        None,
                                        &corner_circle,
                                    );
                                }
                            }
                        }
                    }

                    // 1b. Draw stipple hover highlight on the curve under the mouse
                    // During active curve editing, lock highlight to the edited curve
                    if matches!(self.ctx.selected_tool, Tool::Select | Tool::BezierEdit) {
                        use lightningbeam_core::tool::ToolState;

                        // Determine which edge to highlight: active edit takes priority over hover
                        let highlight_edge = match &self.ctx.tool_state {
                            ToolState::EditingCurve { edge_id, .. }
                            | ToolState::PendingCurveInteraction { edge_id, .. } => {
                                Some(*edge_id)
                            }
                            _ => {
                                // Fall back to hover hit test
                                self.ctx.mouse_world_pos.and_then(|mouse_pos| {
                                    use lightningbeam_core::hit_test::{hit_test_vector_editing, EditingHitTolerance, VectorEditHit};
                                    let is_bezier = matches!(self.ctx.selected_tool, Tool::BezierEdit);
                                    let tolerance = EditingHitTolerance::scaled_by_zoom(self.ctx.zoom as f64);
                                    let hit = hit_test_vector_editing(
                                        vector_layer,
                                        self.ctx.playback_time,
                                        mouse_pos,
                                        &tolerance,
                                        Affine::IDENTITY,
                                        is_bezier,
                                    );
                                    match hit {
                                        Some(VectorEditHit::Curve { edge_id, .. }) => Some(edge_id),
                                        _ => None,
                                    }
                                })
                            }
                        };

                        if let Some(edge_id) = highlight_edge {
                            if let Some(graph) = vector_layer.graph_at_time(self.ctx.playback_time) {
                                let edge = graph.edge(edge_id);
                                if !edge.deleted {
                                    let stipple_brush = selection_stipple_brush();
                                    let inv_zoom = 1.0 / self.ctx.zoom as f64;
                                    let brush_xform = Some(Affine::scale(inv_zoom));
                                    let width = edge.stroke_style.as_ref()
                                        .map(|s| s.width + 4.0)
                                        .unwrap_or(3.0)
                                        .max(3.0);
                                    let mut path = vello::kurbo::BezPath::new();
                                    path.move_to(edge.curve.p0);
                                    path.curve_to(edge.curve.p1, edge.curve.p2, edge.curve.p3);
                                    scene.stroke(
                                        &Stroke::new(width),
                                        overlay_transform,
                                        stipple_brush,
                                        brush_xform,
                                        &path,
                                    );
                                }
                            }
                        }
                    }

                    // 2. Draw marquee selection rectangle
                    if let lightningbeam_core::tool::ToolState::MarqueeSelecting { ref start, ref current } = self.ctx.tool_state {
                        let marquee_rect = KurboRect::new(
                            start.x.min(current.x),
                            start.y.min(current.y),
                            start.x.max(current.x),
                            start.y.max(current.y),
                        );

                        // Semi-transparent fill
                        let marquee_fill = Color::from_rgba8(0, 120, 255, 100);
                        scene.fill(
                            Fill::NonZero,
                            overlay_transform,
                            marquee_fill,
                            None,
                            &marquee_rect,
                        );

                        // Border stroke
                        scene.stroke(
                            &Stroke::new(1.0),
                            overlay_transform,
                            selection_color,
                            None,
                            &marquee_rect,
                        );
                    }

                    // 2b. Draw region selection overlay (rect or lasso)
                    match &self.ctx.tool_state {
                        lightningbeam_core::tool::ToolState::RegionSelectingRect { start, current } => {
                            let region_rect = KurboRect::new(
                                start.x.min(current.x),
                                start.y.min(current.y),
                                start.x.max(current.x),
                                start.y.max(current.y),
                            );
                            // Semi-transparent orange fill
                            let region_fill = Color::from_rgba8(255, 150, 0, 60);
                            scene.fill(
                                Fill::NonZero,
                                overlay_transform,
                                region_fill,
                                None,
                                &region_rect,
                            );
                            // Dashed-like border (solid for now)
                            let region_stroke_color = Color::from_rgba8(255, 150, 0, 200);
                            scene.stroke(
                                &Stroke::new(1.5),
                                overlay_transform,
                                region_stroke_color,
                                None,
                                &region_rect,
                            );
                        }
                        lightningbeam_core::tool::ToolState::RegionSelectingLasso { points } => {
                            if points.len() >= 2 {
                                // Build polyline path
                                let mut lasso_path = vello::kurbo::BezPath::new();
                                lasso_path.move_to(points[0]);
                                for &p in &points[1..] {
                                    lasso_path.line_to(p);
                                }
                                // Close back to start
                                lasso_path.close_path();

                                // Semi-transparent orange fill
                                let region_fill = Color::from_rgba8(255, 150, 0, 60);
                                scene.fill(
                                    Fill::NonZero,
                                    overlay_transform,
                                    region_fill,
                                    None,
                                    &lasso_path,
                                );
                                // Border
                                let region_stroke_color = Color::from_rgba8(255, 150, 0, 200);
                                scene.stroke(
                                    &Stroke::new(1.5),
                                    overlay_transform,
                                    region_stroke_color,
                                    None,
                                    &lasso_path,
                                );
                            }
                        }
                        _ => {}
                    }


                    // 8. Vector editing preview: DCEL edits are applied live to the document,
                    // so the normal DCEL render path draws the current state. No separate
                    // preview rendering is needed.

                    // 6. Draw transform tool handles (when Transform tool is active)
                    use lightningbeam_core::tool::Tool;
                    let should_draw_transform_handles = matches!(self.ctx.selected_tool, Tool::Transform) && !self.ctx.selection.is_empty();
                    if should_draw_transform_handles {
                        // For single object: use object-aligned (rotated) bounding box
                        // For multiple objects: use axis-aligned bounding box (simpler for now)

                        let total_selected = self.ctx.selection.clip_instances().len();
                        if self.ctx.selection.has_geometry_selection() {
                            // DCEL selection: compute bbox from selected vertices
                            if let Some(graph) = vector_layer.graph_at_time(self.ctx.playback_time) {
                                let mut min_x = f64::INFINITY;
                                let mut min_y = f64::INFINITY;
                                let mut max_x = f64::NEG_INFINITY;
                                let mut max_y = f64::NEG_INFINITY;
                                let mut found_any = false;

                                for &vid in self.ctx.selection.selected_vertices() {
                                    let v = graph.vertex(vid);
                                    if v.deleted { continue; }
                                    min_x = min_x.min(v.position.x);
                                    min_y = min_y.min(v.position.y);
                                    max_x = max_x.max(v.position.x);
                                    max_y = max_y.max(v.position.y);
                                    found_any = true;
                                }

                                if found_any {
                                    let bbox = KurboRect::new(min_x, min_y, max_x, max_y);
                                    let handle_size = (8.0 / self.ctx.zoom.max(0.5) as f64).max(6.0);
                                    let handle_color = Color::from_rgb8(0, 120, 255);
                                    let rotation_handle_offset = 20.0 / self.ctx.zoom.max(0.5) as f64;

                                    scene.stroke(&Stroke::new(stroke_width), overlay_transform, handle_color, None, &bbox);

                                    let corners = [
                                        vello::kurbo::Point::new(bbox.x0, bbox.y0),
                                        vello::kurbo::Point::new(bbox.x1, bbox.y0),
                                        vello::kurbo::Point::new(bbox.x1, bbox.y1),
                                        vello::kurbo::Point::new(bbox.x0, bbox.y1),
                                    ];

                                    for corner in &corners {
                                        let handle_rect = KurboRect::new(
                                            corner.x - handle_size / 2.0, corner.y - handle_size / 2.0,
                                            corner.x + handle_size / 2.0, corner.y + handle_size / 2.0,
                                        );
                                        scene.fill(Fill::NonZero, overlay_transform, handle_color, None, &handle_rect);
                                        scene.stroke(&Stroke::new(1.0), overlay_transform, Color::from_rgb8(255, 255, 255), None, &handle_rect);
                                    }

                                    let edges = [
                                        vello::kurbo::Point::new(bbox.center().x, bbox.y0),
                                        vello::kurbo::Point::new(bbox.x1, bbox.center().y),
                                        vello::kurbo::Point::new(bbox.center().x, bbox.y1),
                                        vello::kurbo::Point::new(bbox.x0, bbox.center().y),
                                    ];

                                    for edge in &edges {
                                        let edge_circle = Circle::new(*edge, handle_size / 2.0);
                                        scene.fill(Fill::NonZero, overlay_transform, handle_color, None, &edge_circle);
                                        scene.stroke(&Stroke::new(1.0), overlay_transform, Color::from_rgb8(255, 255, 255), None, &edge_circle);
                                    }

                                    let rotation_handle_pos = vello::kurbo::Point::new(bbox.center().x, bbox.y0 - rotation_handle_offset);
                                    let rotation_circle = Circle::new(rotation_handle_pos, handle_size / 2.0);
                                    scene.fill(Fill::NonZero, overlay_transform, Color::from_rgb8(50, 200, 50), None, &rotation_circle);
                                    scene.stroke(&Stroke::new(1.0), overlay_transform, Color::from_rgb8(255, 255, 255), None, &rotation_circle);

                                    let line_path = {
                                        let mut path = vello::kurbo::BezPath::new();
                                        path.move_to(rotation_handle_pos);
                                        path.line_to(vello::kurbo::Point::new(bbox.center().x, bbox.y0));
                                        path
                                    };
                                    scene.stroke(&Stroke::new(1.0), overlay_transform, Color::from_rgb8(50, 200, 50), None, &line_path);
                                }
                            }
                        } else if total_selected == 1 {
                            // Single clip instance - draw rotated bounding box
                            let object_id = *self.ctx.selection.clip_instances().iter().next().unwrap();

                            // TODO: DCEL - single-object transform handles disabled during migration
                            // (was: get_shape_in_keyframe for rotated bbox + handle drawing)
                            let _ = object_id;
                        } else {
                            // Multiple objects - use axis-aligned bbox (existing code)
                            let combined_bbox: Option<KurboRect> = None;

                            // TODO: DCEL - multi-object shape bbox calculation disabled during migration
                            // (was: iterate shape_instances, get_shape_in_keyframe, compute combined bbox)

                            if let Some(bbox) = combined_bbox {
                                let handle_size = (8.0 / self.ctx.zoom.max(0.5) as f64).max(6.0);
                                let handle_color = Color::from_rgb8(0, 120, 255);
                                let rotation_handle_offset = 20.0 / self.ctx.zoom.max(0.5) as f64;

                                scene.stroke(&Stroke::new(stroke_width), overlay_transform, handle_color, None, &bbox);

                                let corners = [
                                    vello::kurbo::Point::new(bbox.x0, bbox.y0),
                                    vello::kurbo::Point::new(bbox.x1, bbox.y0),
                                    vello::kurbo::Point::new(bbox.x1, bbox.y1),
                                    vello::kurbo::Point::new(bbox.x0, bbox.y1),
                                ];

                                for corner in &corners {
                                    let handle_rect = KurboRect::new(
                                        corner.x - handle_size / 2.0, corner.y - handle_size / 2.0,
                                        corner.x + handle_size / 2.0, corner.y + handle_size / 2.0,
                                    );
                                    scene.fill(Fill::NonZero, overlay_transform, handle_color, None, &handle_rect);
                                    scene.stroke(&Stroke::new(1.0), overlay_transform, Color::from_rgb8(255, 255, 255), None, &handle_rect);
                                }

                                let edges = [
                                    vello::kurbo::Point::new(bbox.center().x, bbox.y0),
                                    vello::kurbo::Point::new(bbox.x1, bbox.center().y),
                                    vello::kurbo::Point::new(bbox.center().x, bbox.y1),
                                    vello::kurbo::Point::new(bbox.x0, bbox.center().y),
                                ];

                                for edge in &edges {
                                    let edge_circle = Circle::new(*edge, handle_size / 2.0);
                                    scene.fill(Fill::NonZero, overlay_transform, handle_color, None, &edge_circle);
                                    scene.stroke(&Stroke::new(1.0), overlay_transform, Color::from_rgb8(255, 255, 255), None, &edge_circle);
                                }

                                let rotation_handle_pos = vello::kurbo::Point::new(bbox.center().x, bbox.y0 - rotation_handle_offset);
                                let rotation_circle = Circle::new(rotation_handle_pos, handle_size / 2.0);
                                scene.fill(Fill::NonZero, overlay_transform, Color::from_rgb8(50, 200, 50), None, &rotation_circle);
                                scene.stroke(&Stroke::new(1.0), overlay_transform, Color::from_rgb8(255, 255, 255), None, &rotation_circle);

                                let line_path = {
                                    let mut path = vello::kurbo::BezPath::new();
                                    path.move_to(rotation_handle_pos);
                                    path.line_to(vello::kurbo::Point::new(bbox.center().x, bbox.y0));
                                    path
                                };
                                scene.stroke(&Stroke::new(1.0), overlay_transform, Color::from_rgb8(50, 200, 50), None, &line_path);
                            }
                        }
                    }
                } else if let lightningbeam_core::layer::AnyLayer::Video(video_layer) = layer {
                    // Draw transform handles for video layers when Transform tool is active
                    use lightningbeam_core::tool::Tool;
                    if matches!(self.ctx.selected_tool, Tool::Transform) {
                        use vello::peniko::{Color, Fill};
                        use vello::kurbo::{Circle, Rect as KurboRect, Stroke};

                        let stroke_width = 2.0 / self.ctx.zoom.max(0.5) as f64;

                        // Find visible clip instance at current playback time
                        let playback_time = self.ctx.playback_time;

                        // Find clip instance visible at playback time
                        let visible_clip = video_layer.clip_instances.iter().find(|inst| {
                            let clip_duration = ClipDuration::Seconds(
                                self.ctx.document.get_clip_duration(&inst.clip_id).unwrap_or(Seconds::ZERO),
                            );
                            let tempo_map = self.ctx.document.tempo_map();
                            let start_secs = tempo_map.beats_to_seconds(inst.timeline_start).seconds_to_f64();
                            let end_secs = tempo_map.beats_to_seconds(inst.timeline_start + inst.effective_duration(clip_duration, tempo_map)).seconds_to_f64();
                            playback_time >= start_secs && playback_time < end_secs
                        });

                    if let Some(clip_inst) = visible_clip {
                        // Get video clip dimensions
                        if let Some(video_clip) = self.ctx.document.get_video_clip(&clip_inst.clip_id) {
                            let handle_size = (8.0 / self.ctx.zoom.max(0.5) as f64).max(6.0);
                            let handle_color = Color::from_rgb8(0, 120, 255); // Blue
                            let rotation_handle_offset = 20.0 / self.ctx.zoom.max(0.5) as f64;

                            // Video clip local bounding box (0,0 to width,height)
                            let local_bbox = KurboRect::new(0.0, 0.0, video_clip.width, video_clip.height);

                            // Calculate the 4 corners in local space
                            let local_corners = [
                                vello::kurbo::Point::new(local_bbox.x0, local_bbox.y0), // Top-left
                                vello::kurbo::Point::new(local_bbox.x1, local_bbox.y0), // Top-right
                                vello::kurbo::Point::new(local_bbox.x1, local_bbox.y1), // Bottom-right
                                vello::kurbo::Point::new(local_bbox.x0, local_bbox.y1), // Bottom-left
                            ];

                            // Build skew transforms around center
                            let center_x = (local_bbox.x0 + local_bbox.x1) / 2.0;
                            let center_y = (local_bbox.y0 + local_bbox.y1) / 2.0;

                            let skew_transform = if clip_inst.transform.skew_x != 0.0 || clip_inst.transform.skew_y != 0.0 {
                                let skew_x_affine = if clip_inst.transform.skew_x != 0.0 {
                                    let tan_skew = clip_inst.transform.skew_x.to_radians().tan();
                                    Affine::new([1.0, 0.0, tan_skew, 1.0, 0.0, 0.0])
                                } else {
                                    Affine::IDENTITY
                                };

                                let skew_y_affine = if clip_inst.transform.skew_y != 0.0 {
                                    let tan_skew = clip_inst.transform.skew_y.to_radians().tan();
                                    Affine::new([1.0, tan_skew, 0.0, 1.0, 0.0, 0.0])
                                } else {
                                    Affine::IDENTITY
                                };

                                Affine::translate((center_x, center_y))
                                    * skew_x_affine
                                    * skew_y_affine
                                    * Affine::translate((-center_x, -center_y))
                            } else {
                                Affine::IDENTITY
                            };

                            // Transform to world space
                            let obj_transform = Affine::translate((clip_inst.transform.x, clip_inst.transform.y))
                                * Affine::rotate(clip_inst.transform.rotation.to_radians())
                                * Affine::scale_non_uniform(clip_inst.transform.scale_x, clip_inst.transform.scale_y)
                                * skew_transform;

                            let world_corners: Vec<vello::kurbo::Point> = local_corners
                                .iter()
                                .map(|&p| obj_transform * p)
                                .collect();

                            // Draw rotated bounding box outline
                            let bbox_path = {
                                let mut path = vello::kurbo::BezPath::new();
                                path.move_to(world_corners[0]);
                                path.line_to(world_corners[1]);
                                path.line_to(world_corners[2]);
                                path.line_to(world_corners[3]);
                                path.close_path();
                                path
                            };

                            scene.stroke(
                                &Stroke::new(stroke_width),
                                overlay_transform,
                                handle_color,
                                None,
                                &bbox_path,
                            );

                            // Draw 4 corner handles (squares)
                            for corner in &world_corners {
                                let handle_rect = KurboRect::new(
                                    corner.x - handle_size / 2.0,
                                    corner.y - handle_size / 2.0,
                                    corner.x + handle_size / 2.0,
                                    corner.y + handle_size / 2.0,
                                );

                                // Fill
                                scene.fill(
                                    Fill::NonZero,
                                    overlay_transform,
                                    handle_color,
                                    None,
                                    &handle_rect,
                                );

                                // White outline
                                scene.stroke(
                                    &Stroke::new(1.0),
                                    overlay_transform,
                                    Color::from_rgb8(255, 255, 255),
                                    None,
                                    &handle_rect,
                                );
                            }

                            // Draw 4 edge handles (circles at midpoints)
                            let edge_midpoints = [
                                vello::kurbo::Point::new((world_corners[0].x + world_corners[1].x) / 2.0, (world_corners[0].y + world_corners[1].y) / 2.0), // Top
                                vello::kurbo::Point::new((world_corners[1].x + world_corners[2].x) / 2.0, (world_corners[1].y + world_corners[2].y) / 2.0), // Right
                                vello::kurbo::Point::new((world_corners[2].x + world_corners[3].x) / 2.0, (world_corners[2].y + world_corners[3].y) / 2.0), // Bottom
                                vello::kurbo::Point::new((world_corners[3].x + world_corners[0].x) / 2.0, (world_corners[3].y + world_corners[0].y) / 2.0), // Left
                            ];

                            for edge in &edge_midpoints {
                                let edge_circle = Circle::new(*edge, handle_size / 2.0);

                                // Fill
                                scene.fill(
                                    Fill::NonZero,
                                    overlay_transform,
                                    handle_color,
                                    None,
                                    &edge_circle,
                                );

                                // White outline
                                scene.stroke(
                                    &Stroke::new(1.0),
                                    overlay_transform,
                                    Color::from_rgb8(255, 255, 255),
                                    None,
                                    &edge_circle,
                                );
                            }

                            // Draw rotation handle (circle above top edge center)
                            let top_center = edge_midpoints[0];
                            let rotation_rad = clip_inst.transform.rotation.to_radians();
                            let cos_r = rotation_rad.cos();
                            let sin_r = rotation_rad.sin();
                            let offset_x = -(-rotation_handle_offset) * sin_r;
                            let offset_y = -rotation_handle_offset * cos_r;
                            let rotation_handle_pos = vello::kurbo::Point::new(
                                top_center.x + offset_x,
                                top_center.y + offset_y,
                            );
                            let rotation_circle = Circle::new(rotation_handle_pos, handle_size / 2.0);

                            // Fill with different color (green)
                            scene.fill(
                                Fill::NonZero,
                                overlay_transform,
                                Color::from_rgb8(50, 200, 50),
                                None,
                                &rotation_circle,
                            );

                            // White outline
                            scene.stroke(
                                &Stroke::new(1.0),
                                overlay_transform,
                                Color::from_rgb8(255, 255, 255),
                                None,
                                &rotation_circle,
                            );

                            // Draw line connecting rotation handle to bbox
                            let line_path = {
                                let mut path = vello::kurbo::BezPath::new();
                                path.move_to(rotation_handle_pos);
                                path.line_to(top_center);
                                path
                            };

                            scene.stroke(
                                &Stroke::new(1.0),
                                overlay_transform,
                                Color::from_rgb8(50, 200, 50),
                                None,
                                &line_path,
                            );
                        }
                    }
                    }
                }
            }
        }

        // Shape / path creation previews — drawn regardless of layer type so raster layers
        // also see the live outline during drag.
        {
            use vello::peniko::{Color, Fill};
            use vello::kurbo::{Rect as KurboRect, Stroke};

            // Rectangle preview
            if let lightningbeam_core::tool::ToolState::CreatingRectangle { ref start_point, ref current_point, centered, constrain_square, .. } = self.ctx.tool_state {
                use vello::kurbo::Point;
                let (width, height, position) = if centered {
                    let dx = current_point.x - start_point.x;
                    let dy = current_point.y - start_point.y;
                    let (w, h) = if constrain_square {
                        let size = dx.abs().max(dy.abs()) * 2.0;
                        (size, size)
                    } else {
                        (dx.abs() * 2.0, dy.abs() * 2.0)
                    };
                    let pos = Point::new(start_point.x - w / 2.0, start_point.y - h / 2.0);
                    (w, h, pos)
                } else {
                    let mut min_x = start_point.x.min(current_point.x);
                    let mut min_y = start_point.y.min(current_point.y);
                    let mut max_x = start_point.x.max(current_point.x);
                    let mut max_y = start_point.y.max(current_point.y);
                    if constrain_square {
                        let size = (max_x - min_x).max(max_y - min_y);
                        if current_point.x > start_point.x { max_x = min_x + size; } else { min_x = max_x - size; }
                        if current_point.y > start_point.y { max_y = min_y + size; } else { min_y = max_y - size; }
                    }
                    (max_x - min_x, max_y - min_y, Point::new(min_x, min_y))
                };
                if width > 0.0 && height > 0.0 {
                    let rect = KurboRect::new(0.0, 0.0, width, height);
                    let preview_transform = overlay_transform * Affine::translate((position.x, position.y));
                    if self.ctx.fill_enabled {
                        let fc = self.ctx.fill_color;
                        scene.fill(Fill::NonZero, preview_transform, Color::from_rgba8(fc.r(), fc.g(), fc.b(), fc.a()), None, &rect);
                    }
                    let sc = self.ctx.stroke_color;
                    scene.stroke(&Stroke::new(self.ctx.stroke_width), preview_transform, Color::from_rgba8(sc.r(), sc.g(), sc.b(), sc.a()), None, &rect);
                }
            }

            // Ellipse preview
            if let lightningbeam_core::tool::ToolState::CreatingEllipse { ref start_point, ref current_point, corner_mode, constrain_circle, .. } = self.ctx.tool_state {
                use vello::kurbo::{Point, Circle as KurboCircle, Ellipse};
                let (rx, ry, position) = if corner_mode {
                    let min_x = start_point.x.min(current_point.x);
                    let min_y = start_point.y.min(current_point.y);
                    let max_x = start_point.x.max(current_point.x);
                    let max_y = start_point.y.max(current_point.y);
                    let (rx, ry) = if constrain_circle {
                        let r = (max_x - min_x).max(max_y - min_y) / 2.0;
                        (r, r)
                    } else { ((max_x - min_x) / 2.0, (max_y - min_y) / 2.0) };
                    (rx, ry, Point::new(min_x + rx, min_y + ry))
                } else {
                    let dx = (current_point.x - start_point.x).abs();
                    let dy = (current_point.y - start_point.y).abs();
                    let (rx, ry) = if constrain_circle {
                        let r = (dx * dx + dy * dy).sqrt(); (r, r)
                    } else { (dx, dy) };
                    (rx, ry, *start_point)
                };
                if rx > 0.0 && ry > 0.0 {
                    let preview_transform = overlay_transform * Affine::translate((position.x, position.y));
                    let fc = self.ctx.fill_color;
                    let fill_color = Color::from_rgba8(fc.r(), fc.g(), fc.b(), fc.a());
                    let sc = self.ctx.stroke_color;
                    let stroke_color = Color::from_rgba8(sc.r(), sc.g(), sc.b(), sc.a());
                    if rx == ry {
                        let circle = KurboCircle::new((0.0, 0.0), rx);
                        if self.ctx.fill_enabled { scene.fill(Fill::NonZero, preview_transform, fill_color, None, &circle); }
                        scene.stroke(&Stroke::new(self.ctx.stroke_width), preview_transform, stroke_color, None, &circle);
                    } else {
                        let ellipse = Ellipse::new((0.0, 0.0), (rx, ry), 0.0);
                        if self.ctx.fill_enabled { scene.fill(Fill::NonZero, preview_transform, fill_color, None, &ellipse); }
                        scene.stroke(&Stroke::new(self.ctx.stroke_width), preview_transform, stroke_color, None, &ellipse);
                    }
                }
            }

            // Line preview
            if let lightningbeam_core::tool::ToolState::CreatingLine { ref start_point, ref current_point, .. } = self.ctx.tool_state {
                use vello::kurbo::Line;
                let dx = current_point.x - start_point.x;
                let dy = current_point.y - start_point.y;
                if (dx * dx + dy * dy).sqrt() > 0.0 {
                    let sc = self.ctx.stroke_color;
                    let line = Line::new(*start_point, *current_point);
                    scene.stroke(&Stroke::new(2.0), overlay_transform, Color::from_rgba8(sc.r(), sc.g(), sc.b(), sc.a()), None, &line);
                }
            }

            // Polygon preview
            if let lightningbeam_core::tool::ToolState::CreatingPolygon { ref center, ref current_point, num_sides, .. } = self.ctx.tool_state {
                use vello::kurbo::{BezPath, Point};
                use std::f64::consts::PI;
                let dx = current_point.x - center.x;
                let dy = current_point.y - center.y;
                let radius = (dx * dx + dy * dy).sqrt();
                if radius > 5.0 && num_sides >= 3 {
                    let preview_transform = overlay_transform * Affine::translate((center.x, center.y));
                    let angle_step = 2.0 * PI / num_sides as f64;
                    let start_angle = -PI / 2.0;
                    let mut path = BezPath::new();
                    path.move_to(Point::new(radius * start_angle.cos(), radius * start_angle.sin()));
                    for i in 1..num_sides {
                        let angle = start_angle + angle_step * i as f64;
                        path.line_to(Point::new(radius * angle.cos(), radius * angle.sin()));
                    }
                    path.close_path();
                    if self.ctx.fill_enabled {
                        let fc = self.ctx.fill_color;
                        scene.fill(Fill::NonZero, preview_transform, Color::from_rgba8(fc.r(), fc.g(), fc.b(), fc.a()), None, &path);
                    }
                    let sc = self.ctx.stroke_color;
                    scene.stroke(&Stroke::new(self.ctx.stroke_width), preview_transform, Color::from_rgba8(sc.r(), sc.g(), sc.b(), sc.a()), None, &path);
                }
            }

            // Freehand path preview
            if let lightningbeam_core::tool::ToolState::DrawingPath { ref points, .. } = self.ctx.tool_state {
                use vello::kurbo::BezPath;
                if points.len() >= 2 {
                    let mut preview_path = BezPath::new();
                    preview_path.move_to(points[0]);
                    for point in &points[1..] { preview_path.line_to(*point); }
                    if self.ctx.fill_enabled {
                        let fc = self.ctx.fill_color;
                        scene.fill(Fill::NonZero, overlay_transform, Color::from_rgba8(fc.r(), fc.g(), fc.b(), fc.a()), None, &preview_path);
                    }
                    let sc = self.ctx.stroke_color;
                    scene.stroke(&Stroke::new(self.ctx.stroke_width), overlay_transform, Color::from_rgba8(sc.r(), sc.g(), sc.b(), sc.a()), None, &preview_path);
                }
            }
        }

        // Render scene to texture using shared renderer
        if let Some(texture_view) = &instance_resources.texture_view {
            if USE_HDR_COMPOSITING {
                // HDR mode: First render overlays to HDR texture, then blit to output

                // Step 1: Render overlay scene (selection handles, drag previews, etc.); the output
                // pass draws it over the stage
                let mut overlay_bind_group: Option<wgpu::BindGroup> = None;
                // The overlay scene was built above with all the UI elements. Most frames have none,
                // and a Vello render, conversion and composite cost a phone's GL driver ~10 ms.
                let _t_overlay = std::time::Instant::now();
                crate::frame_log::parts(&[
                    ("overlay-build", (_t_overlay - _t_overlay_build).as_secs_f64() * 1000.0),
                    ("overlay-empty", if scene.encoding().is_empty() { 1.0 } else { 0.0 }),
                ]);
                if !scene.encoding().is_empty() && instance_resources.hdr_texture_view.is_some() {
                    let mut buffer_pool = shared.buffer_pool.lock().unwrap();
                    let overlay_srgb_spec = lightningbeam_core::gpu::BufferSpec::new(
                        width,
                        height,
                        lightningbeam_core::gpu::BufferFormat::Rgba8Srgb,
                    );
                    // An unchanged overlay is drawn from its last render
                    let overlay_fingerprint = scene_fingerprint(&scene, width, height, aa_method);
                    let overlay_cached = match (overlay_fingerprint, instance_resources.overlay_cache) {
                        (Some(f), Some((cached, handle))) if f == cached && buffer_pool.is_in_use(handle) => Some(handle),
                        _ => None,
                    };
                    if overlay_cached.is_none() {
                        if let Some((_, old)) = instance_resources.overlay_cache.take() {
                            buffer_pool.release(old);
                        }
                    }
                    let overlay_srgb_handle = overlay_cached.unwrap_or_else(|| buffer_pool.acquire(device, overlay_srgb_spec));

                    if let Some(overlay_srgb_view) = buffer_pool.get_view(overlay_srgb_handle) {
                      if overlay_cached.is_none() {
                        // Render overlay scene to sRGB buffer
                        let overlay_params = vello::RenderParams {
                            base_color: vello::peniko::Color::TRANSPARENT,
                            width,
                            height,
                            antialiasing_method: aa_method,
                        };

                        if let Ok(mut renderer) = shared.renderer.lock() {
                            renderer.render_to_texture(device, queue, &scene, overlay_srgb_view, &overlay_params).ok();
                        }
                      }

                        // Blending it in the output's pass in sRGB, not converting and compositing it
                        // in linear light, saves two full-screen passes; the overlay is lines and
                        // handles, where the difference is a shade at antialiased edges
                        overlay_bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some("overlay_blit_bind_group"),
                            layout: &shared.blit_bind_group_layout,
                            entries: &[
                                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(overlay_srgb_view) },
                                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&shared.sampler) },
                            ],
                        }));
                    }

                    match overlay_fingerprint {
                        Some(f) => instance_resources.overlay_cache = Some((f, overlay_srgb_handle)),
                        None => buffer_pool.release(overlay_srgb_handle),
                    }
                    crate::frame_log::parts(&[("overlay-cached", if overlay_cached.is_some() { 1.0 } else { 0.0 })]);
                    drop(buffer_pool);
                }

                let _t_output = std::time::Instant::now();
                crate::frame_log::parts(&[("overlay", (_t_output - _t_overlay).as_secs_f64() * 1000.0)]);
                // Step 2: Blit HDR texture to output with linear→sRGB conversion
                if let Some(hdr_bind_group) = &instance_resources.hdr_blit_bind_group {
                    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("hdr_to_srgb_encoder"),
                    });

                    {
                        let mut render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("hdr_to_srgb_pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: texture_view,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                                    store: wgpu::StoreOp::Store,
                                },
                                depth_slice: None,
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                        });

                        let hdr_pipeline = match self.ctx.document.hdr_output_mode {
                            lightningbeam_core::document::HdrOutputMode::HighlightRolloff => &shared.hdr_blit_pipeline_rolloff,
                            lightningbeam_core::document::HdrOutputMode::Clip => &shared.hdr_blit_pipeline,
                        };
                        render_pass.set_pipeline(hdr_pipeline);
                        render_pass.set_bind_group(0, hdr_bind_group, &[]);
                        render_pass.draw(0..3, 0..1); // Full-screen triangle (3 vertices)
                        if let Some(overlay) = &overlay_bind_group {
                            render_pass.set_pipeline(&shared.overlay_blit_pipeline);
                            render_pass.set_bind_group(0, overlay, &[]);
                            render_pass.draw(0..3, 0..1);
                        }
                    }

                    queue.submit(Some(encoder.finish()));
                }
                crate::frame_log::parts(&[("output", _t_output.elapsed().as_secs_f64() * 1000.0)]);
            } else {
                // Legacy mode: Direct single-scene rendering
                let render_params = vello::RenderParams {
                    base_color: vello::peniko::Color::from_rgb8(45, 45, 48), // Dark background
                    width,
                    height,
                    antialiasing_method: aa_method,
                };

                if let Ok(mut renderer) = shared.renderer.lock() {
                    renderer
                        .render_to_texture(device, queue, &scene, texture_view, &render_params)
                        .ok();
                }
            }
        }

        // Handle eyedropper pixel sampling if requested
        if let Some((screen_pos, color_mode)) = self.ctx.eyedropper_request {
            if let Some(texture) = &instance_resources.texture {
                // Convert screen position to texture coordinates
                let tex_x = ((screen_pos.x - self.ctx.rect.min.x).max(0.0).min(self.ctx.rect.width())) as u32;
                let tex_y = ((screen_pos.y - self.ctx.rect.min.y).max(0.0).min(self.ctx.rect.height())) as u32;

                // Clamp to texture bounds
                if tex_x < width && tex_y < height {
                    // Create a staging buffer to read back the pixel
                    let _bytes_per_pixel = 4; // RGBA8
                    // Align bytes_per_row to 256 (wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                    let bytes_per_row_alignment = 256u32;
                    let bytes_per_row = bytes_per_row_alignment; // Single pixel, use minimum alignment
                    let buffer_size = bytes_per_row as u64;

                    let staging_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("eyedropper_staging_buffer"),
                        size: buffer_size,
                        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });

                    // Create a command encoder for the copy operation
                    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("eyedropper_copy_encoder"),
                    });

                    // Copy the pixel from texture to staging buffer
                    encoder.copy_texture_to_buffer(
                        wgpu::TexelCopyTextureInfo {
                            texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d { x: tex_x, y: tex_y, z: 0 },
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyBufferInfo {
                            buffer: &staging_buffer,
                            layout: wgpu::TexelCopyBufferLayout {
                                offset: 0,
                                bytes_per_row: Some(bytes_per_row),
                                rows_per_image: Some(1),
                            },
                        },
                        wgpu::Extent3d { width: 1, height: 1, depth_or_array_layers: 1 },
                    );

                    // Submit the copy command
                    queue.submit(Some(encoder.finish()));

                    // Map the buffer and read the pixel (synchronous for simplicity)
                    let buffer_slice = staging_buffer.slice(..);
                    let (sender, receiver) = std::sync::mpsc::channel();
                    buffer_slice.map_async(wgpu::MapMode::Read, move |result| {
                        sender.send(result).ok();
                    });

                    // Poll the device to complete the mapping
                    let _ = device.poll(wgpu::PollType::wait_indefinitely());

                    // Read the pixel data
                    if receiver.recv().is_ok() {
                        let data = buffer_slice.get_mapped_range();
                        if data.len() >= 4 {
                            let r = data[0];
                            let g = data[1];
                            let b = data[2];
                            let a = data[3];

                            let sampled_color = egui::Color32::from_rgba_unmultiplied(r, g, b, a);

                            // Store the result in the global eyedropper results
                            if let Ok(mut results) = EYEDROPPER_RESULTS
                                .get_or_init(|| Arc::new(Mutex::new(std::collections::HashMap::new())))
                                .lock() {
                                results.insert(self.ctx.instance_id, (sampled_color, color_mode));
                            }
                        }
                    }

                    // Unmap the buffer
                    let _ = buffer_slice;
                    staging_buffer.unmap();
                }
            }
        }

        Vec::new()
        })();
        // The frame log's stage timing: this step's CPU time, then how long the GPU takes to
        // finish what it submitted (waiting for it, so only while logging)
        if crate::frame_log::enabled() {
            let cpu = started.elapsed();
            let waited = std::time::Instant::now();
            let _ = device.poll(wgpu::PollType::wait_indefinitely());
            crate::frame_log::stage(cpu, waited.elapsed());
            crate::frame_log::stage_ended();
        }
        out
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        resources: &egui_wgpu::CallbackResources,
    ) {
        // Get Vello resources map
        let map: &VelloResourcesMap = match resources.get() {
            Some(m) => m,
            None => return, // Resources not initialized yet
        };

        // Get shared resources
        let Some(Ok(shared)) = map.shared.get() else {
            return; // Shared resources not initialized yet
        };

        // Get instance resources
        let instance_resources = match map.instances.get(&self.ctx.instance_id) {
            Some(r) => r,
            None => return, // Instance not initialized yet
        };

        // Check if we have a bind group (texture ready)
        let bind_group = match &instance_resources.blit_bind_group {
            Some(bg) => bg,
            None => return, // Texture not ready yet
        };

        // Render fullscreen quad with our texture (using shared pipeline)
        render_pass.set_pipeline(&shared.blit_pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        render_pass.draw(0..4, 0..1); // Triangle strip: 4 vertices
    }
}

pub struct StagePane {
    // Camera state
    pan_offset: egui::Vec2,
    zoom: f32,
    zoom_limit: crate::system::LimitBump,
    /// A second finger has turned the touch into a pinch: tools are off until every finger lifts,
    /// and whatever the first finger had started is then undone
    pinching: bool,
    /// The frame the pinch began, when the first finger's stroke is told it ended
    pinch_stop: bool,
    /// The action count when the touch began, to tell whether its stroke left anything to undo
    press_epoch: u64,
    /// When the pinch's fingers all lifted
    pinch_lifted: Option<f64>,
    // Whether the initial view has been centered (on first render with a known rect)
    needs_initial_center: bool,
    // Interaction state
    is_panning: bool,
    last_pan_pos: Option<egui::Pos2>,
    // Gesture state (P5): double-tap-drag marquee. `last_tap` = (time, canvas pos) of the last
    // primary press for double-tap detection; `marquee_gesture_armed` = a double-tap landed on empty
    // space and a drag will start a transient marquee regardless of the active tool.
    last_tap: Option<(f64, egui::Pos2)>,
    marquee_gesture_armed: bool,
    /// True once an armed double-tap has actually begun dragging (so we suppress the active tool for
    /// the duration of the marquee but NOT for a plain double-tap, which still zooms-to-fit).
    marquee_gesture_active: bool,
    /// The current press opened a menu, so the selected tool must ignore the rest of it
    menu_took_press: bool,
    // Unique ID for this stage instance (for Vello resources)
    instance_id: u64,
    // Eyedropper state
    pending_eyedropper_sample: Option<(egui::Pos2, super::ColorMode)>,
    // Last known viewport rect (for zoom-to-fit calculation)
    last_viewport_rect: Option<egui::Rect>,
    // Vector editing cache
    graph_editing_cache: Option<GraphEditingCache>,
    // Current snap result (for visual feedback rendering)
    current_snap: Option<lightningbeam_core::snap::SnapResult>,
    // Raster stroke in progress: (layer_id, time, brush_state, buffer_before)
    raster_stroke_state: Option<(uuid::Uuid, f64, lightningbeam_core::brush_engine::StrokeState, Vec<u8>)>,
    // Last raster stroke point (for incremental segment painting)
    raster_last_point: Option<lightningbeam_core::raster_layer::StrokePoint>,
    /// GPU dabs computed during this frame's drag event — consumed by prepare().
    pending_raster_dabs: Option<PendingRasterDabs>,
    /// In-progress whole-layer transform drag (Transform tool on a layer with no selection).
    layer_transform_drag: Option<LayerTransformDrag>,
    /// In-progress bone-tool drag (create / pose).
    bone_drag: Option<BoneDrag>,
    /// The selected bone (armature group id, bone id), for posing + highlight.
    selected_bone: Option<(uuid::Uuid, uuid::Uuid)>,
    /// Per-frame modifier/action hints shown in the stage's bottom-left corner (GIMP-style). Any
    /// tool can push lines during input handling; cleared each frame and rendered by the stage.
    stage_hints: Vec<String>,
    /// In-progress weight-paint stroke (weight-paint mode).
    weight_paint_stroke: Option<WeightPaintStroke>,
    /// Cached heatmap texture for the weight-paint overlay, plus the (layer, bone, cel) it was
    /// built for so it's only rebuilt when the target changes or a stroke is editing it.
    weight_overlay_tex: Option<egui::TextureHandle>,
    weight_overlay_key: Option<(uuid::Uuid, uuid::Uuid, uuid::Uuid)>,
    /// Undo snapshot info captured at mouse-down; claimed when readback completes.
    /// (layer_id, time, canvas_w, canvas_h, buffer_before)
    pending_undo_before: Option<(uuid::Uuid, f64, u32, u32, Vec<u8>)>,
    /// The (layer_id, keyframe_id) of the raster layer whose GPU canvas is live.
    /// Set on mouse-down, cleared when the readback result is consumed.
    /// Used every frame to blit the GPU canvas instead of the stale Vello scene.
    painting_canvas: Option<(uuid::Uuid, uuid::Uuid)>,
    /// Keyframe UUID whose GPU canvas should be removed at the start of the next
    /// prepare() call.  Set by render_content after consuming the readback result
    /// and updating raw_pixels, so the canvas lives one extra composite frame to
    /// avoid a flash of the stale Vello scene.
    pending_canvas_removal: Option<uuid::Uuid>,
    /// Selection outline saved at stroke mouse-down for post-readback pixel masking.
    /// Pixels outside the selection are restored from `buffer_before` so strokes
    /// only affect the area inside the selection outline.
    stroke_clip_selection: Option<lightningbeam_core::selection::RasterSelection>,
    /// True while the current stroke is being painted onto the float buffer (B)
    /// rather than the layer canvas (A).
    painting_float: bool,
    /// Timestamp (ui time in seconds) of the last `compute_dabs` call for this stroke.
    /// Used to compute `dt` for the unified distance+time dab accumulator.
    raster_last_compute_time: f64,
    /// Clone stamp: (source_world - drag_start_world) computed at stroke start.
    /// Constant for the entire stroke; cleared when the stroke ends.
    clone_stroke_offset: Option<(f32, f32)>,
    /// Live state for the raster transform tool (scale/rotate/move float).
    raster_transform_state: Option<RasterTransformState>,
    /// GPU transform work to dispatch in prepare().
    pending_transform_dispatch: Option<PendingTransformDispatch>,
    /// Accumulated state for the quick-select brush tool.
    quick_select_state: Option<QuickSelectState>,
    /// Live state for the Warp tool.
    warp_state: Option<WarpState>,
    /// Live state for the Liquify tool.
    liquify_state: Option<LiquifyState>,
    /// Live state for the Gradient fill tool (raster layers).
    gradient_state: Option<GradientState>,
    /// Live state for the Gradient fill tool (vector layers).
    vector_gradient_state: Option<VectorGradientState>,
    /// GPU gradient fill dispatch to run next prepare() frame.
    pending_gradient_op: Option<PendingGradientOp>,
    /// GPU ops for Warp/Liquify to dispatch in prepare().
    pending_warp_ops: Vec<PendingWarpOp>,

    // ── New unified raster tool state ─────────────────────────────────────────
    /// The active `RasterTool` implementation plus its GPU workspace.
    /// Set on mousedown; cleared (and workspace queued for removal) on commit/cancel.
    active_raster_tool: Option<(Box<dyn crate::raster_tool::RasterTool>, crate::raster_tool::RasterWorkspace)>,
    /// Canvas UUIDs to remove from `GpuBrushEngine` at the top of the next `prepare()`.
    /// Drains into `VelloRenderContext::pending_canvas_removals` each frame.
    pending_canvas_removals: Vec<uuid::Uuid>,
    /// First-frame canvas init packet for the active raster tool.  Forwarded to
    /// `VelloRenderContext` on the mousedown frame; cleared after one forwarding.
    pending_workspace_init: Option<crate::raster_tool::WorkspaceInitPacket>,
    /// Keyframe UUIDs whose `raster_layer_cache` entry must be removed so fresh
    /// `raw_pixels` are re-uploaded.  Drained into `VelloRenderContext` each frame.
    pending_layer_cache_removals: Vec<uuid::Uuid>,
    /// True when the unified raster tool has finished (mouseup) and is waiting for
    /// the GPU readback result.  Cleared in render_content() after the result arrives.
    active_tool_awaiting_readback: bool,
    /// B-canvas UUID to readback into RASTER_READBACK_RESULTS on the next prepare().
    /// Set on mouseup when `tool.finish()` returns true; forwarded to VelloRenderContext.
    pending_tool_readback_b: Option<uuid::Uuid>,
    /// See the render context's field of this name
    pending_layer_texture_adoption: Option<(uuid::Uuid, uuid::Uuid)>,

    /// Synthetic drag/click override for test mode replay (debug builds only)
    #[cfg(debug_assertions)]
    replay_override: Option<ReplayDragState>,

    // --- Text layer in-place editing ---
    /// The text layer currently being edited in place (None = not editing).
    text_edit_layer: Option<uuid::Uuid>,
    /// Working buffer mirrored to/from the hidden egui TextEdit while editing.
    text_edit_buffer: String,
    /// Set the frame editing begins so the egui field grabs focus exactly once.
    text_edit_request_focus: bool,
    /// Caret + selection as BYTE offsets into the text (anchor, focus), for the Vello caret.
    text_edit_cursor: Option<(usize, usize)>,
    /// The text content captured when editing began, for a single clean undo step.
    text_edit_original: Option<lightningbeam_core::text_layer::TextContent>,
    /// True when the current edit is of a freshly-created layer whose creation is still the
    /// top undo entry — so committing it empty can remove it by rolling that creation back.
    /// Cleared if another action (e.g. a resize) is pushed during the edit.
    text_edit_is_new: bool,
    /// If the current edit created a new clip (vector branch), its id — so an empty commit
    /// also exits that clip after removing it.
    text_edit_created_clip: Option<uuid::Uuid>,
    /// Active drag of a text box resize handle:
    /// (layer_id, handle_index, start_origin_x, start_origin_y, start_w, start_h).
    text_box_drag: Option<(uuid::Uuid, usize, f64, f64, f64, f64)>,
}

/// Synthetic drag/click state injected during test mode replay
#[cfg(debug_assertions)]
#[derive(Clone, Copy)]
pub struct ReplayDragState {
    pub drag_started: bool,
    pub dragged: bool,
    pub drag_stopped: bool,
}

/// Accumulated state for the Quick Select brush-based selection tool.
struct QuickSelectState {
    /// Per-pixel OR'd selection mask (width × height).
    mask: Vec<bool>,
    /// RGBA snapshot of the canvas at drag start (read-only for all fills).
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    /// Last canvas-pixel position where a fill was run (for debouncing).
    last_pos: (i32, i32),
}

/// Live state for an ongoing raster Warp operation.
struct WarpState {
    layer_id: uuid::Uuid,
    time: f64,
    /// Anchor canvas: existing keyframe GPU canvas (kf.id), read-only during warp.
    anchor_canvas_id: uuid::Uuid,
    /// Display canvas: warp-shader output shown in place of the layer.
    display_canvas_id: uuid::Uuid,
    /// Displacement map buffer (zero = no deformation).
    disp_buf_id: uuid::Uuid,
    anchor_w: u32,
    anchor_h: u32,
    grid_cols: u32,
    grid_rows: u32,
    /// Per-control-point state: [home_x, home_y, displaced_x, displaced_y].
    /// Coordinates are in world space (canvas pixels, offset by float_offset if float warp).
    control_points: Vec<[f32; 4]>,
    /// Index of the control point being dragged (if any).
    active_point: Option<usize>,
    /// Index of the control point the cursor is currently over.
    hovered_point: Option<usize>,
    /// True when control points changed and a GPU re-apply is needed.
    dirty: bool,
    /// True once the first warp dispatch has been sent (display canvas has content).
    warp_applied: bool,
    /// True after Enter: waiting for final readback.
    wants_commit: bool,
    /// When warping a floating selection: its world-space top-left offset.
    /// None = warping the full layer canvas.
    float_offset: Option<(i32, i32)>,
}

/// Live state for an ongoing raster Liquify operation.
struct LiquifyState {
    layer_id: uuid::Uuid,
    time: f64,
    /// Anchor canvas: existing keyframe GPU canvas (kf.id), read-only during liquify.
    anchor_canvas_id: uuid::Uuid,
    display_canvas_id: uuid::Uuid,
    disp_buf_id: uuid::Uuid,
    anchor_w: u32,
    anchor_h: u32,
    /// Last brush position (canvas pixels) for debouncing.
    last_brush_pos: Option<(f32, f32)>,
    /// True once the first brush step has been applied.
    liquify_applied: bool,
    /// True after Enter: waiting for final readback.
    wants_commit: bool,
    /// When liquifying a floating selection: its world-space top-left offset. None = full layer.
    float_offset: Option<(i32, i32)>,
}

/// Live state for an ongoing raster Gradient fill drag.
struct GradientState {
    layer_id: uuid::Uuid,
    time: f64,
    start: egui::Vec2,
    end: egui::Vec2,
    /// Snapshot of canvas pixels at drag start (used for CPU commit path).
    before_pixels: Vec<u8>,
    canvas_w: u32,
    canvas_h: u32,
    /// Anchor canvas: holds before_pixels (read-only by gradient shader each frame).
    anchor_canvas_id: uuid::Uuid,
    /// Display canvas: gradient shader writes here each frame; shown via painting_canvas or float path.
    display_canvas_id: uuid::Uuid,
    /// True when painting onto a floating selection instead of the layer canvas.
    is_float: bool,
    /// World-space top-left of the float in canvas pixels (None for non-float).
    float_offset: Option<(f32, f32)>,
}

/// Live state for an ongoing vector-layer Gradient fill drag.
struct VectorGradientState {
    layer_id: uuid::Uuid,
    time: f64,
    fill_ids: Vec<lightningbeam_core::vector_graph::FillId>,
    start: egui::Vec2,  // World-space drag start
    end:   egui::Vec2,  // World-space drag end
}

/// GPU ops queued by the Warp/Liquify handlers for `prepare()`.
enum PendingWarpOp {
    /// Upload control-point grid displacements and run warp-apply shader.
    /// disp_data: one vec2 per control point (grid_cols * grid_rows entries).
    /// None = reuse existing buffer (e.g. for final-commit re-apply).
    WarpApply {
        anchor_canvas_id: uuid::Uuid,
        disp_buf_id: uuid::Uuid,
        display_canvas_id: uuid::Uuid,
        disp_data: Option<Vec<[f32; 2]>>,
        grid_cols: u32,
        grid_rows: u32,
        final_commit: bool,
        layer_id: uuid::Uuid,
        time: f64,
        /// True when warping a floating selection.
        is_float_warp: bool,
    },
    /// Update the displacement map from one brush step (Liquify tool).
    LiquifyBrushStep {
        disp_buf_id: uuid::Uuid,
        params: crate::gpu_brush::LiquifyBrushParams,
    },
    /// Run warp-apply shader (Liquify tool — displacement already updated).
    LiquifyApply {
        anchor_canvas_id: uuid::Uuid,
        disp_buf_id: uuid::Uuid,
        display_canvas_id: uuid::Uuid,
        final_commit: bool,
        layer_id: uuid::Uuid,
        time: f64,
        /// True when liquifying a floating selection.
        is_float_warp: bool,
    },
    /// Initialise GPU resources for a new warp/liquify operation.
    /// anchor_canvas_id = kf.id (reuses existing GPU canvas; ensure_canvas is a no-op if present).
    /// anchor_pixels: uploaded to anchor canvas only if it was missing (e.g. after stroke commit).
    /// is_liquify: if true, displacement buffer is full w×h (per-pixel); otherwise 1×1 (grid mode init).
    Init {
        anchor_canvas_id: uuid::Uuid,
        display_canvas_id: uuid::Uuid,
        disp_buf_id: uuid::Uuid,
        w: u32, h: u32,
        anchor_pixels: Vec<u8>,
        is_liquify: bool,
    },
}

/// Result stored by `prepare()` after a warp/liquify commit readback.
struct WarpReadbackResult {
    layer_id: uuid::Uuid,
    time: f64,
    before_pixels: Vec<u8>,
    after_pixels: Vec<u8>,
    width: u32,
    height: u32,
    display_canvas_id: uuid::Uuid,
    anchor_canvas_id: uuid::Uuid,
    /// True when warping a floating selection (don't write to kf.raw_pixels).
    is_float_warp: bool,
}

static WARP_READBACK_RESULTS: OnceLock<Arc<Mutex<std::collections::HashMap<u64, WarpReadbackResult>>>> = OnceLock::new();

/// Cached DCEL snapshot for undo when editing vertices, curves, or control points
#[derive(Clone)]
struct GraphEditingCache {
    /// The layer ID containing the DCEL being edited
    layer_id: uuid::Uuid,
    /// The time of the keyframe being edited
    time: f64,
    /// Snapshot of the DCEL at edit start (for undo)
    graph_before: lightningbeam_core::vector_graph::VectorGraph,
}

// Global counter for generating unique instance IDs
static INSTANCE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// Global storage for eyedropper results (instance_id -> (color, color_mode))
static EYEDROPPER_RESULTS: OnceLock<Arc<Mutex<std::collections::HashMap<u64, (egui::Color32, super::ColorMode)>>>> = OnceLock::new();

/// Pending GPU dabs for a single drag event.
///
/// Created by the event handler (`handle_raster_stroke_tool`) and consumed once
/// by `VelloCallback::prepare()`.
struct PendingRasterDabs {
    /// Keyframe UUID — indexes the canvas texture pair in `GpuBrushEngine`.
    keyframe_id: uuid::Uuid,
    /// Canvas dimensions (pixels).
    canvas_width: u32,
    canvas_height: u32,
    /// Raw RGBA pixel data to upload to the canvas texture on the very first dab of
    /// a stroke (i.e., when the stroke starts).  `None` on subsequent drag events.
    initial_pixels: Option<Vec<u8>>,
    /// Dab list computed by `BrushEngine::compute_dabs()`.
    dabs: Vec<lightningbeam_core::brush_engine::GpuDab>,
    /// Union bounding box of `dabs` (x0, y0, x1, y1) in canvas pixel coords.
    dab_bbox: (i32, i32, i32, i32),
    /// When `true`, perform a full canvas readback after dispatching and store
    /// the result in `RASTER_READBACK_RESULTS` so the next frame can create
    /// the undo action.
    wants_final_readback: bool,
}

/// Which transform handle the user is interacting with.
#[derive(Clone, Copy, PartialEq)]
enum RasterTransformHandle {
    Move,
    Corner { right: bool, bottom: bool },
    EdgeH  { bottom: bool },
    EdgeV  { right: bool  },
    Rotate,
    Origin,  // the pivot point, draggable
}

/// Which handle a whole-layer transform drag grabbed.
#[derive(Clone, Copy, PartialEq)]
enum LayerTransformHandle {
    Move,
    /// A corner (index 0..4: TL, TR, BR, BL), scaling from the opposite corner.
    Corner(usize),
    Rotate,
}

/// What a bone-tool drag is doing.
enum BoneDragKind {
    /// Creating a root bone: joint fixed at the press point, tip follows the mouse.
    CreateRoot,
    /// Creating a child bone from `parent`'s tip.
    CreateChild { parent_id: uuid::Uuid },
    /// Posing an existing bone: rotate it about its joint.
    Pose {
        bone_id: uuid::Uuid,
        /// The bone's animated local transform at drag start (undo + delta base).
        old_local: lightningbeam_core::object::Transform,
        /// Pointer angle about the joint at drag start (radians).
        start_angle: f64,
    },
}

/// In-progress bone-tool drag. World-space (document == armature) coords, camera removed.
/// Phase 2a assumes the armature group's own transform is identity, so bone space == document
/// space.
struct BoneDrag {
    group_id: uuid::Uuid,
    /// The joint (world) the bone pivots/starts from.
    joint: vello::kurbo::Point,
    kind: BoneDragKind,
}

/// In-progress weight-paint stroke (weight-paint mode reuses the brush tools to paint a bone's
/// per-pixel skinning influence into a raster cel). Coordinates are cel-local pixels.
struct WeightPaintStroke {
    layer_id: uuid::Uuid,
    keyframe_id: uuid::Uuid,
    bone_id: uuid::Uuid,
    /// The bone's weight map before the stroke, for undo (`None` = the cel had no map).
    before: Option<Vec<u8>>,
    /// Last stamped cel-pixel position, to interpolate dabs along fast strokes.
    last_pixel: Option<vello::kurbo::Point>,
}

/// In-progress whole-layer transform drag. World-space (document) coords, camera removed.
struct LayerTransformDrag {
    layer_id: uuid::Uuid,
    /// For a raster layer, the cel being transformed (raster transforms are per-keyframe). `None`
    /// for other layer types, which use the single `Layer::transform`.
    raster_keyframe_id: Option<uuid::Uuid>,
    handle: LayerTransformHandle,
    /// Mouse position (world) where the drag began.
    start_mouse: vello::kurbo::Point,
    /// The transform at drag start (for the commit's undo value and the delta math).
    original: lightningbeam_core::object::Transform,
    /// Rotate pivot / corner-scale origin, in world coords.
    pivot: vello::kurbo::Point,
}

/// Live state for an ongoing raster transform operation.
struct RasterTransformState {
    /// canvas_id of the float when this state was created. If different → stale, reinit.
    float_canvas_id: uuid::Uuid,
    /// Anchor: original pixels, never written during transform.
    anchor_canvas_id: uuid::Uuid,
    /// sRGB-encoded pixel data for the anchor canvas (re-uploaded each dispatch).
    anchor_pixels: Vec<u8>,
    anchor_w: u32,
    anchor_h: u32,
    /// Display canvas: compute shader output, shown in place of float during transform.
    display_canvas_id: uuid::Uuid,
    /// Center of the transformed bounding box in canvas (world) coords.
    cx: f32, cy: f32,
    scale_x: f32, scale_y: f32,
    /// Rotation in radians.
    angle: f32,
    /// Pivot point for rotate/scale (defaults to center).
    origin_x: f32, origin_y: f32,
    /// Which handle is being dragged, if any.
    active_handle: Option<RasterTransformHandle>,
    /// Which handle the cursor is currently over (for visual feedback).
    hovered_handle: Option<RasterTransformHandle>,
    /// World position where the current drag started.
    drag_start_world: egui::Vec2,
    /// Snapped values captured at drag start.
    snap_cx: f32, snap_cy: f32,
    snap_sx: f32, snap_sy: f32,
    snap_angle: f32,
    snap_origin_x: f32, snap_origin_y: f32,
    /// True once at least one GPU transform dispatch has been queued.
    transform_applied: bool,
    /// True after Enter: waiting for the final readback before clearing state.
    wants_apply: bool,
}

/// GPU work queued by `handle_raster_transform_tool` for `prepare()`.
struct PendingTransformDispatch {
    anchor_canvas_id: uuid::Uuid,
    /// Anchor pixels — re-uploaded each dispatch to keep the anchor immutable.
    anchor_pixels: Vec<u8>,
    anchor_w: u32,
    anchor_h: u32,
    /// Display canvas: compute shader output (was float_canvas_id).
    display_canvas_id: uuid::Uuid,
    /// AABB of the transformed output (for readback result positioning).
    new_x: i32, new_y: i32,
    /// Output canvas dimensions (may differ from anchor if scaled/rotated).
    new_w: u32,
    new_h: u32,
    /// Inverse affine coefficients: src_pixel = A * out_pixel + b.
    a00: f32, a01: f32,
    a10: f32, a11: f32,
    b0: f32, b1: f32,
    /// If true, readback the display canvas after dispatch and store in TRANSFORM_READBACK_RESULTS.
    is_final_commit: bool,
}

/// Pending GPU dispatch for the gradient fill tool.
struct PendingGradientOp {
    anchor_canvas_id:  uuid::Uuid,
    display_canvas_id: uuid::Uuid,
    w: u32,
    h: u32,
    /// If Some: upload these sRGB-premultiplied pixels to the anchor canvas first.
    anchor_pixels: Option<Vec<u8>>,
    start_x: f32,
    start_y: f32,
    end_x: f32,
    end_y: f32,
    opacity:     f32,
    extend_mode: u32,
    kind:        u32,  // 0 = Linear, 1 = Radial
    stops: Vec<crate::gpu_brush::GpuGradientStop>,
}

/// Pixels read back from the transformed display canvas, stored per-instance.
struct TransformReadbackResult {
    pixels: Vec<u8>,
    width:  u32,
    height: u32,
    x: i32,
    y: i32,
    display_canvas_id: uuid::Uuid,
}

/// Sent from StagePane to VelloCallback to override float blit with display canvas.
struct TransformDisplayInfo {
    display_canvas_id: uuid::Uuid,
    x: i32, y: i32,
    w: u32, h: u32,
}

static TRANSFORM_READBACK_RESULTS: OnceLock<Arc<Mutex<std::collections::HashMap<u64, TransformReadbackResult>>>> = OnceLock::new();

/// Result stored by `prepare()` after a stroke-end readback.
struct RasterReadbackResult {
    /// Raw RGBA pixels from the completed stroke.
    pixels: Vec<u8>,
}

// Global storage for raster readback results (instance_id -> result)
static RASTER_READBACK_RESULTS: OnceLock<Arc<Mutex<std::collections::HashMap<u64, RasterReadbackResult>>>> = OnceLock::new();

/// Cached 2x2 stipple image brush for selection overlay.
/// Pattern: [[black, transparent], [transparent, white]]
/// Tiled with nearest-neighbor sampling so each pixel stays crisp.
static SELECTION_STIPPLE: OnceLock<vello::peniko::ImageBrush> = OnceLock::new();

fn selection_stipple_brush() -> &'static vello::peniko::ImageBrush {
    SELECTION_STIPPLE.get_or_init(|| {
        use vello::peniko::{Blob, Extend, ImageAlphaType, ImageBrush, ImageData, ImageFormat, ImageQuality};
        // 2x2 RGBA pixels: row-major order
        // [0,0] = black opaque,  [1,0] = transparent
        // [0,1] = transparent,   [1,1] = white opaque
        let pixels: Vec<u8> = vec![
            0,   0,   0,   255, // (0,0) black
            0,   0,   0,   0,   // (1,0) transparent
            0,   0,   0,   0,   // (0,1) transparent
            255, 255, 255, 255, // (1,1) white
        ];
        let image_data = ImageData {
            data: Blob::from(pixels),
            format: ImageFormat::Rgba8,
            alpha_type: ImageAlphaType::Alpha,
            width: 2,
            height: 2,
        };
        ImageBrush::new(image_data)
            .with_extend(Extend::Repeat)
            .with_quality(ImageQuality::Low)
    })
}

/// Convert a character index (egui caret) to a byte offset (parley/`str`).
fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices().nth(char_idx).map(|(b, _)| b).unwrap_or(s.len())
}

/// Is `p` inside the convex quad `quad` (4 points in winding order)? Uses the consistent-sign
/// cross-product test.
/// Stamp one soft circular weight-brush dab into a single-channel weight map at cel-pixel `(cx,cy)`.
/// `alpha` is the per-dab strength (0..1); the value moves toward 255 (add) or 0 (remove) so
/// repeated dabs build up/erode smoothly without overshooting. `hardness` sets the solid-core
/// fraction before the edge falloff begins.
fn stamp_weight_dab(
    map: &mut [u8],
    w: usize,
    h: usize,
    cx: f64,
    cy: f64,
    radius: f64,
    hardness: f64,
    alpha: f64,
    add: bool,
) {
    if radius <= 0.0 {
        return;
    }
    let x0 = (cx - radius).floor().max(0.0) as usize;
    let y0 = (cy - radius).floor().max(0.0) as usize;
    let x1 = ((cx + radius).ceil() as isize).clamp(0, w as isize) as usize;
    let y1 = ((cy + radius).ceil() as isize).clamp(0, h as isize) as usize;
    let core = (hardness * radius).min(radius); // solid up to here, then fade to 0 at `radius`
    for y in y0..y1 {
        for x in x0..x1 {
            let d = ((x as f64 + 0.5 - cx).powi(2) + (y as f64 + 0.5 - cy).powi(2)).sqrt();
            if d > radius {
                continue;
            }
            let fall = if d <= core || radius <= core {
                1.0
            } else {
                1.0 - (d - core) / (radius - core)
            };
            let a = (alpha * fall).clamp(0.0, 1.0);
            if a <= 0.0 {
                continue;
            }
            let idx = y * w + x;
            let v = map[idx] as f64;
            let nv = if add { v + (255.0 - v) * a } else { v * (1.0 - a) };
            map[idx] = nv.round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Whether any descendant of `group` (recursively) is `layer_id`.
fn group_subtree_contains(group: &lightningbeam_core::layer::GroupLayer, layer_id: uuid::Uuid) -> bool {
    use lightningbeam_core::layer::AnyLayer;
    fn contains(layer: &AnyLayer, id: uuid::Uuid) -> bool {
        layer.id() == id || layer.children().iter().any(|ch| contains(ch, id))
    }
    group.children.iter().any(|ch| contains(ch, layer_id))
}

/// Id of the canvas that receives a raster cel's skinned result: an xor sentinel off the cel id, so
/// it can't collide with the cel's own raster/proxy canvases or painting workspace canvases.
fn skin_display_id(kf_id: uuid::Uuid) -> uuid::Uuid {
    uuid::Uuid::from_u128(kf_id.as_u128() ^ 0x534B_4453_534B_4453_534B_4453_534B_4453) // "SKDS"
}

/// If `layer_id` is a raster layer inside a **posed** armature (some bone moved from rest) and its
/// current cel has painted bone weights, deform the cel with its bones on the GPU and return the
/// display-canvas id holding the result (for the compositor to blit). `None` when no skinning applies.
///
/// Forward linear-blend skinning of a mesh over the cel (see `lightningbeam_core::skinning`): the
/// vertices pick up the weights at their rest positions, move with the bones, and the cel's image is
/// drawn on the moved mesh. So art can leave the area it was painted in, soft weights blend smoothly,
/// and nothing is left behind where it came from. The cel's rest texture is the compositor's own
/// cached one, so nothing is re-uploaded per frame.
///
/// Phase 2c: skins in the cel's own space (assumes the armature group's transform is identity,
/// matching 2a/2b) and clips to the cel's canvas.
fn skin_display_for_layer(
    document: &lightningbeam_core::document::Document,
    playback_time: f64,
    gpu_brush: &mut crate::gpu_brush::GpuBrushEngine,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    layer_id: uuid::Uuid,
    pose_preview: Option<&(uuid::Uuid, uuid::Uuid, lightningbeam_core::object::Transform)>,
) -> Option<uuid::Uuid> {
    use lightningbeam_core::layer::AnyLayer;
    use lightningbeam_core::skinning::bone_delta;

    // The cel: needs resident pixels and at least one painted weight map.
    let Some(AnyLayer::Raster(rl)) = document.get_layer(&layer_id) else { return None };
    let kf = rl.keyframe_at(playback_time)?;
    if kf.raw_pixels.is_empty() || kf.bone_weights.is_empty() {
        return None;
    }
    let cel_affine = kf.transform.to_affine_about_center(document.width / 2.0, document.height / 2.0);
    let want = (kf.width as usize) * (kf.height as usize);

    // The governing armature group (an ancestor with a skeleton) and its posed/rest bone worlds.
    let (skel, group) = document.all_layers().into_iter().find_map(|layer| match layer {
        AnyLayer::Group(g) if group_subtree_contains(g, layer_id) => g.skeleton.as_ref().map(|s| (s, g)),
        _ => None,
    })?;
    let mut overrides = std::collections::HashMap::new();
    if let Some((gid, bone_id, local)) = pose_preview {
        if *gid == group.layer.id {
            overrides.insert(*bone_id, local.clone());
        }
    }
    let posed = skel.compute_world_with(playback_time, &group.layer.animation_data, &overrides);
    let rest = skel.compute_rest_world();

    // Per-bone inputs for the bones that have a weight map on this cel.
    let mut bones: Vec<uuid::Uuid> = Vec::new();
    let mut weight_maps: Vec<&[u8]> = Vec::new();
    let mut deltas: Vec<kurbo::Affine> = Vec::new();
    let mut any_deform = false;
    for bone in &skel.bones {
        let Some(map) = kf.bone_weights.get(&bone.id).filter(|m| m.len() == want) else { continue };
        let (Some(pw), Some(rw)) = (posed.get(&bone.id), rest.get(&bone.id)) else { continue };
        // Deform check: does the posed world differ from rest?
        let (pc, rc) = (pw.as_coeffs(), rw.as_coeffs());
        if (0..6).any(|i| (pc[i] - rc[i]).abs() > 1e-4) {
            any_deform = true;
        }
        bones.push(bone.id);
        weight_maps.push(map.as_slice());
        deltas.push(bone_delta(cel_affine, *rw, *pw));
    }
    if weight_maps.is_empty() || !any_deform {
        return None; // nothing painted, or the skeleton is at rest → ordinary rendering
    }

    // The compositor's cached rest texture for this cel (uploads only on a cache miss).
    gpu_brush.ensure_layer_texture(device, queue, kf.id, &kf.raw_pixels, kf.width, kf.height, false);
    let display_id = skin_display_id(kf.id);
    let drawn = gpu_brush.skin_cel(
        device,
        queue,
        &crate::gpu_brush::SkinCelInput {
            kf_id: kf.id,
            display_id,
            width: kf.width,
            height: kf.height,
            weights_rev: kf.bone_weights.revision(),
            bones: &bones,
            weight_maps: &weight_maps,
            deltas: &deltas,
        },
    );
    drawn.then_some(display_id)
}

/// Colour for a bone at hierarchy `depth` (root = 0, then level 1, 2, …). Cycles for deep chains.
pub(crate) fn bone_depth_color(depth: usize) -> egui::Color32 {
    const PALETTE: [egui::Color32; 6] = [
        egui::Color32::from_rgb(255, 170, 60),  // root — amber
        egui::Color32::from_rgb(90, 200, 110),  // level 1 — green
        egui::Color32::from_rgb(70, 190, 230),  // level 2 — cyan
        egui::Color32::from_rgb(120, 150, 255), // level 3 — blue
        egui::Color32::from_rgb(200, 130, 240), // level 4 — purple
        egui::Color32::from_rgb(240, 120, 170), // level 5 — pink
    ];
    PALETTE[depth % PALETTE.len()]
}

/// Shortest distance from point `p` to the segment `a`–`b`.
fn dist_point_segment(
    p: vello::kurbo::Point,
    a: vello::kurbo::Point,
    b: vello::kurbo::Point,
) -> f64 {
    let ab = b - a;
    let len2 = ab.hypot2();
    if len2 < 1e-12 {
        return p.distance(a);
    }
    let t = (((p - a).dot(ab)) / len2).clamp(0.0, 1.0);
    let proj = a + ab * t;
    p.distance(proj)
}

fn point_in_quad(quad: &[vello::kurbo::Point], p: vello::kurbo::Point) -> bool {
    if quad.len() != 4 {
        return false;
    }
    let mut sign = 0.0_f64;
    for i in 0..4 {
        let a = quad[i];
        let b = quad[(i + 1) % 4];
        let cross = (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x);
        if cross.abs() > 1e-9 {
            if sign == 0.0 {
                sign = cross.signum();
            } else if cross.signum() != sign {
                return false;
            }
        }
    }
    true
}

/// Decompose an affine into translate / rotate / scale, preserving the original's skew (this
/// tool doesn't edit skew). `coeffs` are kurbo's `[a, b, c, d, e, f]` for the matrix
/// `[[a, c, e], [b, d, f]]`, so the x-axis image is `(a, b)` and the y-axis image is `(c, d)`.
fn decompose_transform(
    affine: vello::kurbo::Affine,
    orig: &lightningbeam_core::object::Transform,
) -> lightningbeam_core::object::Transform {
    let [a, b, c, d, e, f] = affine.as_coeffs();
    lightningbeam_core::object::Transform {
        x: e,
        y: f,
        rotation: b.atan2(a).to_degrees(),
        scale_x: (a * a + b * b).sqrt(),
        scale_y: (c * c + d * d).sqrt(),
        skew_x: orig.skew_x,
        skew_y: orig.skew_y,
    }
}

/// Diagonal resize cursor for an axis-aligned box corner (0=TL, 1=TR, 2=BR, 3=BL).
fn corner_resize_cursor(corner: usize) -> egui::CursorIcon {
    match corner % 4 {
        0 | 2 => egui::CursorIcon::ResizeNwSe, // TL / BR
        _ => egui::CursorIcon::ResizeNeSw,     // TR / BL
    }
}

/// Axis resize cursor for an axis-aligned box edge (0=Top, 1=Right, 2=Bottom, 3=Left).
fn edge_resize_cursor(edge: usize) -> egui::CursorIcon {
    match edge % 4 {
        0 | 2 => egui::CursorIcon::ResizeVertical,   // Top / Bottom
        _ => egui::CursorIcon::ResizeHorizontal,     // Right / Left
    }
}

impl StagePane {
    pub fn new() -> Self {
        let instance_id = INSTANCE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            pan_offset: egui::Vec2::ZERO,
            zoom: 1.0,
            zoom_limit: Default::default(),
            pinching: false,
            pinch_stop: false,
            press_epoch: 0,
            pinch_lifted: None,
            needs_initial_center: true,
            is_panning: false,
            last_pan_pos: None,
            last_tap: None,
            marquee_gesture_armed: false,
            marquee_gesture_active: false,
            menu_took_press: false,
            instance_id,
            pending_eyedropper_sample: None,
            last_viewport_rect: None,
            graph_editing_cache: None,
            current_snap: None,
            raster_stroke_state: None,
            raster_last_point: None,
            pending_raster_dabs: None,
            layer_transform_drag: None,
            bone_drag: None,
            selected_bone: None,
            stage_hints: Vec::new(),
            weight_paint_stroke: None,
            weight_overlay_tex: None,
            weight_overlay_key: None,
            pending_undo_before: None,
            painting_canvas: None,
            pending_canvas_removal: None,
            stroke_clip_selection: None,
            painting_float: false,
            raster_last_compute_time: 0.0,
            clone_stroke_offset: None,
            raster_transform_state: None,
            pending_transform_dispatch: None,
            quick_select_state: None,
            warp_state: None,
            liquify_state: None,
            gradient_state: None,
            vector_gradient_state: None,
            pending_gradient_op: None,
            pending_warp_ops: Vec::new(),
            active_raster_tool: None,
            pending_canvas_removals: Vec::new(),
            pending_workspace_init: None,
            pending_layer_cache_removals: Vec::new(),
            active_tool_awaiting_readback: false,
            pending_tool_readback_b: None,
            pending_layer_texture_adoption: None,
            #[cfg(debug_assertions)]
            replay_override: None,
            text_edit_layer: None,
            text_edit_buffer: String::new(),
            text_edit_request_focus: false,
            text_edit_cursor: None,
            text_edit_original: None,
            text_edit_is_new: false,
            text_edit_created_clip: None,
            text_box_drag: None,
        }
    }

    /// Check if a drag started, respecting replay override
    fn rsp_drag_started(&self, response: &egui::Response) -> bool {
        if self.pinch_stop { return false; }
        #[cfg(debug_assertions)]
        if let Some(ref o) = self.replay_override { return o.drag_started; }
        response.drag_started()
    }

    /// Check if dragging, respecting replay override
    fn rsp_dragged(&self, response: &egui::Response) -> bool {
        if self.pinch_stop { return false; }
        #[cfg(debug_assertions)]
        if let Some(ref o) = self.replay_override { return o.dragged; }
        response.dragged()
    }

    /// Check if drag stopped, respecting replay override
    fn rsp_drag_stopped(&self, response: &egui::Response) -> bool {
        if self.pinch_stop { return true; }
        #[cfg(debug_assertions)]
        if let Some(ref o) = self.replay_override { return o.drag_stopped; }
        response.drag_stopped()
    }

    /// Check if clicked (a click is a drag_started + drag_stopped in the same spot),
    /// respecting replay override
    fn rsp_clicked(&self, response: &egui::Response) -> bool {
        if self.pinch_stop { return false; }
        #[cfg(debug_assertions)]
        if let Some(ref o) = self.replay_override { return o.drag_started; }
        response.clicked()
    }

    /// Check if primary mouse button was just pressed this frame,
    /// respecting replay override
    fn rsp_primary_pressed(&self, ui: &egui::Ui) -> bool {
        if self.pinch_stop { return false; }
        #[cfg(debug_assertions)]
        if let Some(ref o) = self.replay_override { return o.drag_started; }
        ui.input(|i| i.pointer.primary_pressed())
    }

    /// Check if any pointer button was released this frame,
    /// respecting replay override (returns the synthetic drag_stopped during replay)
    fn rsp_any_released(&self, ui: &egui::Ui) -> bool {
        if self.pinch_stop { return true; }
        #[cfg(debug_assertions)]
        if let Some(ref o) = self.replay_override { return o.drag_stopped; }
        ui.input(|i| i.pointer.any_released())
    }

    /// Check if primary pointer button is currently held down,
    /// respecting replay override
    fn rsp_primary_down(&self, ui: &egui::Ui) -> bool {
        if self.pinch_stop { return false; }
        #[cfg(debug_assertions)]
        if let Some(ref o) = self.replay_override { return o.dragged || o.drag_started; }
        ui.input(|i| i.pointer.primary_down())
    }

    /// Convert a document-space position to clip-local coordinates when editing inside a clip.
    /// Returns the position unchanged when at root level.
    fn doc_to_clip_local(&self, doc_pos: egui::Vec2, shared: &SharedPaneState) -> egui::Vec2 {
        if let (Some(parent_layer_id), Some(instance_id)) = (shared.editing_parent_layer_id, shared.editing_instance_id) {
            let document = shared.action_executor.document();
            let clip_affine = document.get_layer(&parent_layer_id)
                .and_then(|layer| {
                    if let lightningbeam_core::layer::AnyLayer::Vector(vl) = layer {
                        vl.clip_instances.iter().find(|ci| ci.id == instance_id)
                    } else {
                        None
                    }
                })
                .map(|ci| ci.transform.to_affine())
                .unwrap_or(vello::kurbo::Affine::IDENTITY);
            let inv = clip_affine.inverse();
            let p = inv * vello::kurbo::Point::new(doc_pos.x as f64, doc_pos.y as f64);
            egui::vec2(p.x as f32, p.y as f32)
        } else {
            doc_pos
        }
    }

    /// Convert a clip-local position back to document-space coordinates.
    /// Returns the position unchanged when at root level.
    fn clip_local_to_doc(&self, local_pos: vello::kurbo::Point, shared: &SharedPaneState) -> vello::kurbo::Point {
        if let (Some(parent_layer_id), Some(instance_id)) = (shared.editing_parent_layer_id, shared.editing_instance_id) {
            let document = shared.action_executor.document();
            let clip_affine = document.get_layer(&parent_layer_id)
                .and_then(|layer| {
                    if let lightningbeam_core::layer::AnyLayer::Vector(vl) = layer {
                        vl.clip_instances.iter().find(|ci| ci.id == instance_id)
                    } else {
                        None
                    }
                })
                .map(|ci| ci.transform.to_affine())
                .unwrap_or(vello::kurbo::Affine::IDENTITY);
            clip_affine * local_pos
        } else {
            local_pos
        }
    }

    /// Execute a view action with the given parameters
    /// Called from main.rs after determining this is the best handler
    pub fn execute_view_action(&mut self, action: &crate::menu::MenuAction, zoom_center: egui::Vec2) {
        use crate::menu::MenuAction;
        match action {
            MenuAction::ZoomIn => self.zoom_in(zoom_center),
            MenuAction::ZoomOut => self.zoom_out(zoom_center),
            MenuAction::ActualSize => self.actual_size(),
            MenuAction::RecenterView => self.recenter(),
            _ => {} // Not a view action we handle
        }
    }

    /// Zoom in by a fixed increment (to center of viewport)
    pub fn zoom_in(&mut self, center: egui::Vec2) {
        self.apply_zoom_at_point(0.2, center);
    }

    /// Zoom out by a fixed increment (to center of viewport)
    pub fn zoom_out(&mut self, center: egui::Vec2) {
        self.apply_zoom_at_point(-0.2, center);
    }

    /// Reset zoom to 100% (1.0)
    pub fn actual_size(&mut self) {
        self.zoom = 1.0;
    }

    /// Reset pan to center (0,0) and zoom to 100%
    pub fn recenter(&mut self) {
        self.pan_offset = egui::Vec2::ZERO;
        self.zoom = 1.0;
    }

    /// Zoom to fit the canvas (document dimensions) in the available viewport
    pub fn zoom_to_fit(&mut self, shared: &SharedPaneState) {
        let document = shared.action_executor.document();

        // Get document dimensions
        let doc_width = document.width as f32;
        let doc_height = document.height as f32;

        // Get viewport size from last known rect
        let viewport_size = if let Some(rect) = self.last_viewport_rect {
            rect.size()
        } else {
            // Fallback if we don't have a rect yet
            egui::vec2(800.0, 600.0)
        };

        // Calculate zoom to fit both width and height (no padding - use entire space)
        let zoom_x = viewport_size.x / doc_width;
        let zoom_y = viewport_size.y / doc_height;

        // Use the smaller zoom to ensure both dimensions fit
        self.zoom = zoom_x.min(zoom_y).clamp(0.1, 10.0);

        // Center the document in the viewport
        let canvas_center = egui::vec2(doc_width / 2.0, doc_height / 2.0) * self.zoom;
        let viewport_center = viewport_size / 2.0;
        self.pan_offset = viewport_center - canvas_center;
    }

    /// Apply zoom while keeping the point under the mouse cursor stationary
    fn apply_zoom_at_point(&mut self, zoom_delta: f32, mouse_canvas_pos: egui::Vec2) {
        let old_zoom = self.zoom;

        // Calculate world position under mouse before zoom
        let world_pos = (mouse_canvas_pos - self.pan_offset) / old_zoom;

        // Apply zoom
        let new_zoom = (old_zoom * (1.0 + zoom_delta)).clamp(0.1, 10.0);
        self.zoom = new_zoom;

        // Adjust pan so the same world point stays under the mouse
        self.pan_offset = mouse_canvas_pos - (world_pos * new_zoom);
    }

    fn handle_select_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shift_held: bool,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::hit_test::{self, hit_test_vector_editing, EditingHitTolerance, VectorEditHit};
        use vello::kurbo::{Point, Rect as KurboRect, Affine};

        // Check if we have an active vector layer
        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return, // No active layer
        };

        let active_layer = match shared.action_executor.document().get_layer(&active_layer_id) {
            Some(layer) => layer,
            None => return,
        };

        // Only work on VectorLayer
        let vector_layer = match active_layer {
            AnyLayer::Vector(vl) => vl,
            _ => return, // Not a vector layer
        };

        let point = Point::new(world_pos.x as f64, world_pos.y as f64);

        // On a shape-tween in-between frame the displayed geometry is interpolated, not a
        // real keyframe — editing it would silently mutate the left keyframe. Lock out
        // geometry selection/editing there; clip-instance interaction stays available.
        let inbetween = vector_layer.is_tween_inbetween(*shared.playback_time);

        // Double-click: enter/exit movie clip editing (desktop; mobile handles double-tap as a
        // single tool-independent gesture in handle_input).
        if !shared.is_mobile && response.double_clicked() {
            // Hit test clip instances at the click position
            let document = shared.action_executor.document();
            let clip_hit = hit_test::hit_test_clip_instances(
                &vector_layer.clip_instances,
                document,
                point,
                Affine::IDENTITY,
                *shared.playback_time,
            );

            if let Some(instance_id) = clip_hit {
                // Find the clip instance to get its clip_id
                if let Some(clip_instance) = vector_layer.clip_instances.iter().find(|ci| ci.id == instance_id) {
                    // Check if this is a movie clip (not a group)
                    if let Some(vector_clip) = document.get_vector_clip(&clip_instance.clip_id) {
                        if !vector_clip.is_group {
                            // Enter the movie clip
                            *shared.pending_enter_clip = Some((
                                clip_instance.clip_id,
                                instance_id,
                                active_layer_id,
                            ));
                            return;
                        }
                    }
                }
            } else if shared.editing_clip_id.is_some() {
                // Double-click on empty space while inside a clip: exit
                *shared.pending_exit_clip = true;
                return;
            } else {
                // Double-tap / double-click on truly empty space (no clip and no shape under the
                // pointer, at the top level) → zoom to fit the artboard. (Gesture P5-2.)
                let graph_hit = if inbetween {
                    None
                } else {
                    hit_test::hit_test_layer(vector_layer, *shared.playback_time, point, 5.0, Affine::IDENTITY)
                };
                if graph_hit.is_none() {
                    self.zoom_to_fit(shared);
                    return;
                }
            }
        }

        // Mouse down: start interaction (check on initial press, not after drag starts)
        // Scope this section to drop vector_layer borrow before drag handling
        let mouse_pressed = self.rsp_primary_pressed(ui);
        if mouse_pressed {
            // VECTOR EDITING: Check for vertex/curve editing first (higher priority than
            // selection). Skipped on tween in-between frames — geometry isn't editable there.
            let tolerance = EditingHitTolerance::scaled_by_zoom(self.zoom as f64);
            let vector_hit = if inbetween {
                None
            } else {
                hit_test_vector_editing(
                    vector_layer,
                    *shared.playback_time,
                    point,
                    &tolerance,
                    Affine::IDENTITY,
                    false, // Select tool doesn't show control points
                )
            };
            // Priority 1: Vector editing (vertices immediately, curves deferred)
            if let Some(hit) = vector_hit {
                match hit {
                    VectorEditHit::Vertex { vertex_id } => {
                        self.start_vertex_editing(vertex_id, point, active_layer_id, shared);
                        return;
                    }
                    VectorEditHit::Curve { edge_id, parameter_t } => {
                        // Defer: drag → curve editing, click → edge selection
                        *shared.tool_state = ToolState::PendingCurveInteraction {
                            edge_id,
                            parameter_t,
                            start_mouse: point,
                        };
                        return;
                    }
                    _ => {
                        // Fill hit - fall through to normal selection
                    }
                }
            }

            // Priority 2: Normal selection/dragging (no vector element hit)
            // Hit test at click position
            // Test clip instances first (they're on top of shapes)
            let document = shared.action_executor.document();
            let clip_hit = hit_test::hit_test_clip_instances(
                &vector_layer.clip_instances,
                document,
                point,
                Affine::IDENTITY,
                *shared.playback_time,
            );

            let hit_result = if let Some(clip_id) = clip_hit {
                Some(hit_test::HitResult::ClipInstance(clip_id))
            } else if inbetween {
                // Geometry not selectable on an in-between frame.
                None
            } else {
                // No clip hit, test DCEL edges and faces
                hit_test::hit_test_layer(vector_layer, *shared.playback_time, point, 5.0, Affine::IDENTITY)
                    .map(|graph_hit| match graph_hit {
                        hit_test::GraphHitResult::Edge(eid) => hit_test::HitResult::Edge(eid),
                        hit_test::GraphHitResult::Fill(fid) => hit_test::HitResult::Fill(fid),
                    })
            };

            if let Some(hit) = hit_result {
                match hit {
                    hit_test::HitResult::Edge(edge_id) => {
                        if let Some(graph) = vector_layer.graph_at_time(*shared.playback_time) {
                            if shift_held {
                                shared.selection.toggle_edge(edge_id, graph);
                            } else {
                                shared.selection.clear_geometry_selection();
                                shared.selection.select_edge(edge_id, graph);
                            }
                        }
                        if let Some(layer_id) = *shared.active_layer_id {
                            *shared.focus = lightningbeam_core::selection::FocusSelection::Geometry { layer_id, time: *shared.playback_time };
                        }
                    }
                    hit_test::HitResult::Fill(fill_id) => {
                        if let Some(graph) = vector_layer.graph_at_time(*shared.playback_time) {
                            if shift_held {
                                shared.selection.toggle_fill(fill_id, graph);
                            } else {
                                shared.selection.clear_geometry_selection();
                                shared.selection.select_fill(fill_id, graph);
                            }
                        }
                        if let Some(layer_id) = *shared.active_layer_id {
                            *shared.focus = lightningbeam_core::selection::FocusSelection::Geometry { layer_id, time: *shared.playback_time };
                        }
                    }
                    hit_test::HitResult::ClipInstance(clip_id) => {
                        // Clip instance was hit
                        if shift_held {
                            // Shift: toggle selection
                            shared.selection.toggle_clip_instance(clip_id);
                        } else {
                            // No shift: replace selection
                            if !shared.selection.contains_clip_instance(&clip_id) {
                                shared.selection.select_only_clip_instance(clip_id);
                            }
                        }
                        *shared.focus = lightningbeam_core::selection::FocusSelection::ClipInstances(shared.selection.clip_instances().to_vec());

                        // A clip mid motion-tween shows an interpolated position; moving it
                        // there would silently insert a keyframe and disturb the tween. Allow
                        // selecting it, but don't start a drag.
                        let clip_motion_locked = vector_layer
                            .layer
                            .animation_data
                            .is_object_tweened_at(clip_id, *shared.playback_time);

                        // If clip instance is now selected (and editable), prepare for dragging
                        if !clip_motion_locked && shared.selection.contains_clip_instance(&clip_id) {
                            // Store original positions of all selected clip instances
                            let mut original_positions = std::collections::HashMap::new();
                            for &clip_inst_id in shared.selection.clip_instances() {
                                // Find the clip instance in the layer
                                if let Some(clip_inst) = vector_layer.clip_instances.iter()
                                    .find(|ci| ci.id == clip_inst_id) {
                                    original_positions.insert(
                                        clip_inst_id,
                                        Point::new(clip_inst.transform.x, clip_inst.transform.y),
                                    );
                                }
                            }

                            *shared.tool_state = ToolState::DraggingSelection {
                                start_pos: point,
                                start_mouse: point,
                                original_positions,
                            };
                        }
                    }
                }
            } else {
                // Nothing hit - start marquee selection
                if !shift_held {
                    shared.selection.clear();
                    *shared.focus = lightningbeam_core::selection::FocusSelection::None;
                }

                *shared.tool_state = ToolState::MarqueeSelecting {
                    start: point,
                    current: point,
                };
            }
        }

        // Mouse drag: update tool state
        if self.rsp_dragged(response) {
            match shared.tool_state {
                ToolState::PendingCurveInteraction { edge_id, parameter_t, start_mouse } => {
                    // Drag detected — transition to curve editing
                    let edge_id = *edge_id;
                    let parameter_t = *parameter_t;
                    let start_mouse = *start_mouse;
                    self.start_curve_editing(edge_id, parameter_t, start_mouse, active_layer_id, shared);
                    self.update_vector_editing(point, shared);
                }
                ToolState::EditingVertex { .. } | ToolState::EditingCurve { .. } => {
                    // Vector editing - update happens in helper method
                    self.update_vector_editing(point, shared);
                }
                ToolState::DraggingSelection { .. } => {
                    // Update current position (visual feedback only)
                    // Actual move happens on mouse up
                }
                ToolState::MarqueeSelecting { start, .. } => {
                    // Update marquee rectangle
                    *shared.tool_state = ToolState::MarqueeSelecting {
                        start: *start,
                        current: point,
                    };
                }
                _ => {}
            }
        }

        // Mouse up: finish interaction
        let drag_stopped = self.rsp_drag_stopped(response);
        let pointer_released = self.rsp_any_released(ui);
        let is_pending_curve = matches!(shared.tool_state, ToolState::PendingCurveInteraction { .. });
        let is_drag_or_marquee = matches!(shared.tool_state, ToolState::DraggingSelection { .. } | ToolState::MarqueeSelecting { .. });
        let is_vector_editing = matches!(shared.tool_state, ToolState::EditingVertex { .. } | ToolState::EditingCurve { .. } | ToolState::EditingControlPoint { .. });

        if drag_stopped || (pointer_released && (is_drag_or_marquee || is_vector_editing || is_pending_curve)) {
            match shared.tool_state.clone() {
                ToolState::PendingCurveInteraction { edge_id, .. } => {
                    // Mouse released without drag — select the edge
                    let shift_held = ui.input(|i| i.modifiers.shift);
                    let document = shared.action_executor.document();
                    if let Some(layer) = document.get_layer(&active_layer_id) {
                        if let AnyLayer::Vector(vl) = layer {
                            if let Some(graph) = vl.graph_at_time(*shared.playback_time) {
                                if !shift_held {
                                    shared.selection.clear_geometry_selection();
                                }
                                shared.selection.select_edge(edge_id, graph);
                            }
                        }
                    }
                    if let Some(layer_id) = *shared.active_layer_id {
                        *shared.focus = lightningbeam_core::selection::FocusSelection::Geometry { layer_id, time: *shared.playback_time };
                    }
                    *shared.tool_state = ToolState::Idle;
                }
                ToolState::EditingVertex { .. } | ToolState::EditingCurve { .. } | ToolState::EditingControlPoint { .. } => {
                    // Finish vector editing - create action
                    self.finish_vector_editing(active_layer_id, shared);
                }
                ToolState::DraggingSelection { start_mouse, original_positions, .. } => {
                    // Calculate total delta
                    let delta = point - start_mouse;

                    if delta.x.abs() > 0.01 || delta.y.abs() > 0.01 {
                        // Create move actions with new positions
                        use std::collections::HashMap;

                        // Get vector layer again (to avoid holding borrow from earlier)
                        let document = shared.action_executor.document();
                        let layer = match document.get_layer(&active_layer_id) {
                            Some(l) => l,
                            None => return,
                        };
                        let vector_layer = match layer {
                            AnyLayer::Vector(vl) => vl,
                            _ => return,
                        };

                        // Process clip instance drags
                        let mut clip_instance_transforms = HashMap::new();

                        for (id, original_pos) in original_positions {
                            let new_pos = Point::new(
                                original_pos.x + delta.x,
                                original_pos.y + delta.y,
                            );

                            if shared.selection.contains_clip_instance(&id) {
                                if let Some(clip_inst) = vector_layer.clip_instances.iter()
                                    .find(|ci| ci.id == id) {
                                    let mut old_transform = clip_inst.transform.clone();
                                    old_transform.x = original_pos.x;
                                    old_transform.y = original_pos.y;

                                    let mut new_transform = clip_inst.transform.clone();
                                    new_transform.x = new_pos.x;
                                    new_transform.y = new_pos.y;

                                    clip_instance_transforms.insert(id, (old_transform, new_transform));
                                }
                            }
                        }

                        // Create and submit transform action for clip instances
                        if !clip_instance_transforms.is_empty() {
                            use lightningbeam_core::actions::TransformClipInstancesAction;
                            let action = TransformClipInstancesAction::new(active_layer_id, *shared.playback_time, clip_instance_transforms);
                            shared.pending_actions.push(Box::new(action));
                        }
                    }

                    // Reset tool state
                    *shared.tool_state = ToolState::Idle;
                }
                ToolState::MarqueeSelecting { start, current } => {
                    // Create selection rectangle
                    let min_x = start.x.min(current.x);
                    let min_y = start.y.min(current.y);
                    let max_x = start.x.max(current.x);
                    let max_y = start.y.max(current.y);

                    let selection_rect = KurboRect::new(min_x, min_y, max_x, max_y);

                    // Get vector layer again (to avoid holding borrow from earlier)
                    let document = shared.action_executor.document();
                    let layer = match document.get_layer(&active_layer_id) {
                        Some(l) => l,
                        None => return,
                    };
                    let vector_layer = match layer {
                        AnyLayer::Vector(vl) => vl,
                        _ => return,
                    };

                    // Hit test clip instances in rectangle
                    let clip_hits = hit_test::hit_test_clip_instances_in_rect(
                        &vector_layer.clip_instances,
                        document,
                        selection_rect,
                        Affine::IDENTITY,
                        *shared.playback_time,
                    );

                    // Hit test DCEL elements in rectangle
                    let graph_hits = hit_test::hit_test_graph_in_rect(
                        vector_layer,
                        *shared.playback_time,
                        selection_rect,
                        Affine::IDENTITY,
                    );

                    // Add clip instances to selection
                    for clip_id in clip_hits {
                        shared.selection.add_clip_instance(clip_id);
                    }

                    // Add graph elements to selection
                    if let Some(graph) = vector_layer.graph_at_time(*shared.playback_time) {
                        for edge_id in graph_hits.edges {
                            shared.selection.select_edge(edge_id, graph);
                        }
                        for fill_id in graph_hits.fills {
                            shared.selection.select_fill(fill_id, graph);
                        }
                    }

                    // Update focus based on what was selected
                    if shared.selection.has_geometry_selection() {
                        if let Some(layer_id) = *shared.active_layer_id {
                            *shared.focus = lightningbeam_core::selection::FocusSelection::Geometry { layer_id, time: *shared.playback_time };
                        }
                    } else if !shared.selection.clip_instances().is_empty() {
                        *shared.focus = lightningbeam_core::selection::FocusSelection::ClipInstances(shared.selection.clip_instances().to_vec());
                    }

                    // Reset tool state
                    *shared.tool_state = ToolState::Idle;
                }
                _ => {}
            }
        }
    }

    /// Start editing a vertex - called when user clicks on a vertex
    fn start_vertex_editing(
        &mut self,
        vertex_id: lightningbeam_core::vector_graph::VertexId,
        _mouse_pos: vello::kurbo::Point,
        active_layer_id: uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::tool::ToolState;

        let time = *shared.playback_time;
        let document = shared.action_executor.document();
        let layer = match document.get_layer(&active_layer_id) {
            Some(AnyLayer::Vector(vl)) => vl,
            _ => return,
        };
        let graph = match layer.graph_at_time(time) {
            Some(d) => d,
            None => return,
        };

        // Snapshot DCEL for undo
        self.graph_editing_cache = Some(GraphEditingCache {
            layer_id: active_layer_id,
            time,
            graph_before: graph.clone(),
        });

        // Find connected edges
        let connected_edges = graph.edges_at_vertex(vertex_id);

        *shared.tool_state = ToolState::EditingVertex {
            vertex_id,
            connected_edges,
        };
    }

    /// Start editing a curve - called when user clicks on a curve
    fn start_curve_editing(
        &mut self,
        edge_id: lightningbeam_core::vector_graph::EdgeId,
        parameter_t: f64,
        mouse_pos: vello::kurbo::Point,
        active_layer_id: uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::tool::ToolState;

        let time = *shared.playback_time;
        let document = shared.action_executor.document();
        let layer = match document.get_layer(&active_layer_id) {
            Some(AnyLayer::Vector(vl)) => vl,
            _ => return,
        };
        let graph = match layer.graph_at_time(time) {
            Some(d) => d,
            None => return,
        };

        let original_curve = graph.edge(edge_id).curve;

        // Snapshot DCEL for undo
        self.graph_editing_cache = Some(GraphEditingCache {
            layer_id: active_layer_id,
            time,
            graph_before: graph.clone(),
        });

        *shared.tool_state = ToolState::EditingCurve {
            edge_id,
            original_curve,
            start_mouse: mouse_pos,
            parameter_t,
        };
    }

    /// Update vector editing during drag — mutates DCEL directly for live preview
    fn update_vector_editing(
        &mut self,
        mouse_pos: vello::kurbo::Point,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::bezpath_editing::mold_curve;
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::snap::{self, SnapConfig, SnapExclusion, SNAP_SCREEN_RADIUS};
        use lightningbeam_core::tool::ToolState;
        use vello::kurbo::Vec2;

        let cache = match &self.graph_editing_cache {
            Some(c) => c,
            None => return,
        };
        let layer_id = cache.layer_id;
        let time = cache.time;

        // Clone tool state to avoid borrow conflict
        let tool_state = shared.tool_state.clone();
        let snap_enabled = *shared.snap_enabled;

        // Phase 1: Compute snap target with immutable DCEL borrow.
        // Don't snap during curve molding — the mouse is a relative guide for
        // adjusting control points, not an absolute target.
        let skip_snap = matches!(tool_state, ToolState::EditingCurve { .. });
        let snap_result = if snap_enabled && !skip_snap {
            let document = shared.action_executor.document();
            let graph = match document.get_layer(&layer_id) {
                Some(AnyLayer::Vector(vl)) => vl.graph_at_time(time),
                _ => None,
            };
            graph.and_then(|graph| {
                let config = SnapConfig::from_screen_radius(SNAP_SCREEN_RADIUS, self.zoom as f64);
                let exclusion = match &tool_state {
                    ToolState::EditingVertex { vertex_id, connected_edges } => SnapExclusion {
                        vertices: vec![*vertex_id],
                        edges: connected_edges.clone(),
                    },
                    ToolState::EditingControlPoint { edge_id, .. } => SnapExclusion {
                        edges: vec![*edge_id],
                        ..Default::default()
                    },
                    _ => SnapExclusion::default(),
                };
                snap::find_snap_target(graph, mouse_pos, &config, &exclusion)
            })
        } else {
            None
        };

        self.current_snap = snap_result;
        let effective_pos = snap_result.map(|r| r.position).unwrap_or(mouse_pos);

        // Phase 2: Mutate DCEL with the (possibly snapped) position
        let document = shared.action_executor.document_mut();
        let graph = match document.get_layer_mut(&layer_id) {
            Some(AnyLayer::Vector(vl)) => match vl.graph_at_time_mut(time) {
                Some(d) => d,
                None => return,
            },
            _ => return,
        };

        match tool_state {
            ToolState::EditingVertex { vertex_id, connected_edges } => {
                let old_pos = graph.vertex(vertex_id).position;
                let delta = Vec2::new(effective_pos.x - old_pos.x, effective_pos.y - old_pos.y);
                graph.vertex_mut(vertex_id).position = effective_pos;

                // Update connected edges: shift the adjacent control point by the same delta
                for &edge_id in &connected_edges {
                    let [v0, _v1] = graph.edge(edge_id).vertices;
                    let mut curve = graph.edge(edge_id).curve;

                    if v0 == vertex_id {
                        curve.p0 = effective_pos;
                        curve.p1 = curve.p1 + delta;
                    } else {
                        curve.p3 = effective_pos;
                        curve.p2 = curve.p2 + delta;
                    }
                    graph.edge_mut(edge_id).curve = curve;
                }
            }
            ToolState::EditingCurve { edge_id, original_curve, start_mouse, .. } => {
                let molded_curve = mold_curve(&original_curve, &effective_pos, &start_mouse);
                graph.edge_mut(edge_id).curve = molded_curve;
            }
            ToolState::EditingControlPoint { edge_id, point_index, .. } => {
                let curve = &mut graph.edge_mut(edge_id).curve;
                match point_index {
                    1 => curve.p1 = effective_pos,
                    2 => curve.p2 = effective_pos,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Finish vector editing and create action for undo/redo
    fn finish_vector_editing(
        &mut self,
        active_layer_id: uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::actions::ModifyGraphAction;
        use lightningbeam_core::layer::AnyLayer;

        // Consume the cache
        let cache = match self.graph_editing_cache.take() {
            Some(c) => c,
            None => {
                *shared.tool_state = lightningbeam_core::tool::ToolState::Idle;
                return;
            }
        };

        // After editing vertices/curves/control points, rebuild CCW fan ordering
        // at affected vertices and recompute edge intersections before snapshotting.
        // Without this, stale fan ordering causes topology corruption on subsequent
        // stroke insertions (e.g. face/cycle mismatches).
        let editing_info = match &*shared.tool_state {
            lightningbeam_core::tool::ToolState::EditingCurve { edge_id, .. } => {
                Some((vec![*edge_id], vec![]))
            }
            lightningbeam_core::tool::ToolState::EditingVertex { vertex_id, connected_edges } => {
                Some((connected_edges.clone(), vec![*vertex_id]))
            }
            lightningbeam_core::tool::ToolState::EditingControlPoint { edge_id, .. } => {
                Some((vec![*edge_id], vec![]))
            }
            _ => None,
        };

        if let Some((_edge_ids, vertex_ids)) = editing_info {
            let document = shared.action_executor.document_mut();
            if let Some(AnyLayer::Vector(vl)) = document.get_layer_mut(&active_layer_id) {
                if let Some(graph) = vl.graph_at_time_mut(cache.time) {
                    // VectorGraph doesn't need fan rebuilding or face cycle repair.
                    // Just update edge curves for moved vertices.
                    for &vid in &vertex_ids {
                        graph.update_edges_for_vertex(vid);
                    }
                }
            }
        }

        // Get current DCEL state (after edits + intersection splits) as graph_after
        let graph_after = {
            let document = shared.action_executor.document();
            match document.get_layer(&active_layer_id) {
                Some(AnyLayer::Vector(vl)) => match vl.graph_at_time(cache.time) {
                    Some(d) => d.clone(),
                    None => {
                        *shared.tool_state = lightningbeam_core::tool::ToolState::Idle;
                        return;
                    }
                },
                _ => {
                    *shared.tool_state = lightningbeam_core::tool::ToolState::Idle;
                    return;
                }
            }
        };

        // Create the undo action
        let action = ModifyGraphAction::new(
            cache.layer_id,
            cache.time,
            cache.graph_before,
            graph_after,
            "Edit vector path",
        );

        // Execute via action system (this replaces the DCEL with graph_after,
        // which is the same as current state, so it's a no-op — but it registers
        // the action in the undo stack with graph_before for rollback)
        let _ = shared.action_executor.execute(Box::new(action));

        // Reset tool state and clear snap indicator
        *shared.tool_state = lightningbeam_core::tool::ToolState::Idle;
        self.current_snap = None;
    }

    /// Handle BezierEdit tool - similar to Select but with control point editing
    fn handle_bezier_edit_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        _shift_held: bool,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::hit_test::{hit_test_vector_editing, EditingHitTolerance, VectorEditHit};
        use vello::kurbo::{Point, Affine};

        // Check if we have an active vector layer
        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        let active_layer = match shared.action_executor.document().get_layer(&active_layer_id) {
            Some(layer) => layer,
            None => return,
        };

        // Only work on VectorLayer
        let vector_layer = match active_layer {
            AnyLayer::Vector(vl) => vl,
            _ => return,
        };

        let point = Point::new(world_pos.x as f64, world_pos.y as f64);

        // VECTOR EDITING: Check for control points, vertices, and curves (higher priority than selection)
        let tolerance = EditingHitTolerance::scaled_by_zoom(self.zoom as f64);
        let vector_hit = hit_test_vector_editing(
            vector_layer,
            *shared.playback_time,
            point,
            &tolerance,
            Affine::IDENTITY,
            true, // BezierEdit tool shows control points
        );

        // Mouse down: start interaction (check on initial press, not after drag starts)
        let mouse_pressed = self.rsp_primary_pressed(ui);
        if mouse_pressed {
            // Priority 1: Vector editing (control points, vertices, and curves)
            if let Some(hit) = vector_hit {
                match hit {
                    VectorEditHit::ControlPoint { edge_id, point_index } => {
                        self.start_control_point_editing(edge_id, point_index, point, active_layer_id, shared);
                        return;
                    }
                    VectorEditHit::Vertex { vertex_id } => {
                        self.start_vertex_editing(vertex_id, point, active_layer_id, shared);
                        return;
                    }
                    VectorEditHit::Curve { edge_id, parameter_t } => {
                        self.start_curve_editing(edge_id, parameter_t, point, active_layer_id, shared);
                        return;
                    }
                    _ => {
                        // Fill hit - no selection in BezierEdit mode, just ignore
                    }
                }
            }
        }

        // Mouse drag: update tool state
        if self.rsp_dragged(response) {
            match shared.tool_state {
                ToolState::EditingVertex { .. } | ToolState::EditingCurve { .. } | ToolState::EditingControlPoint { .. } => {
                    // Vector editing - update happens in helper method
                    self.update_vector_editing(point, shared);
                }
                _ => {}
            }
        }

        // Mouse up: finish interaction
        let drag_stopped = self.rsp_drag_stopped(response);
        let pointer_released = self.rsp_any_released(ui);
        let is_vector_editing = matches!(shared.tool_state, ToolState::EditingVertex { .. } | ToolState::EditingCurve { .. } | ToolState::EditingControlPoint { .. });

        if drag_stopped || (pointer_released && is_vector_editing) {
            match shared.tool_state.clone() {
                ToolState::EditingVertex { .. } | ToolState::EditingCurve { .. } | ToolState::EditingControlPoint { .. } => {
                    self.finish_vector_editing(active_layer_id, shared);
                }
                _ => {}
            }
        }
    }

    /// Start editing a control point - called when user clicks on a control point
    fn start_control_point_editing(
        &mut self,
        edge_id: lightningbeam_core::vector_graph::EdgeId,
        point_index: u8,
        _mouse_pos: vello::kurbo::Point,
        active_layer_id: uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::tool::ToolState;

        let time = *shared.playback_time;
        let document = shared.action_executor.document();
        let layer = match document.get_layer(&active_layer_id) {
            Some(AnyLayer::Vector(vl)) => vl,
            _ => return,
        };
        let graph = match layer.graph_at_time(time) {
            Some(d) => d,
            None => return,
        };

        let original_curve = graph.edge(edge_id).curve;
        let start_pos = match point_index {
            1 => original_curve.p1,
            2 => original_curve.p2,
            _ => return,
        };

        // Snapshot DCEL for undo
        self.graph_editing_cache = Some(GraphEditingCache {
            layer_id: active_layer_id,
            time,
            graph_before: graph.clone(),
        });

        *shared.tool_state = ToolState::EditingControlPoint {
            edge_id,
            point_index,
            original_curve,
            start_pos,
        };
    }

    /// Compute snap for shape/draw tools (no exclusions).
    /// Derives active layer and time from `shared`. Updates `self.current_snap`
    /// and returns the (possibly snapped) position.
    fn snap_point(
        &mut self,
        point: vello::kurbo::Point,
        shared: &SharedPaneState,
    ) -> vello::kurbo::Point {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::snap::{self, SnapConfig, SnapExclusion, SNAP_SCREEN_RADIUS};

        if !*shared.snap_enabled {
            self.current_snap = None;
            return point;
        }

        let layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => { self.current_snap = None; return point; }
        };
        let time = *shared.playback_time;

        let graph = match shared.action_executor.document().get_layer(&layer_id) {
            Some(AnyLayer::Vector(vl)) => vl.graph_at_time(time),
            _ => None,
        };

        let result = graph.and_then(|graph| {
            let config = SnapConfig::from_screen_radius(SNAP_SCREEN_RADIUS, self.zoom as f64);
            snap::find_snap_target(graph, point, &config, &SnapExclusion::default())
        });

        self.current_snap = result;
        result.map(|r| r.position).unwrap_or(point)
    }

    fn handle_rectangle_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shift_held: bool,
        ctrl_held: bool,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        let is_raster = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Raster(_)));
        let is_vector = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Vector(_)));
        if !is_raster && !is_vector { return; }

        let point = self.snap_point(Point::new(world_pos.x as f64, world_pos.y as f64), shared);

        // Mouse down: start creating rectangle (clears any previous preview)
        if self.rsp_drag_started(response) || self.rsp_clicked(response) {
            *shared.tool_state = ToolState::CreatingRectangle {
                start_point: point,
                current_point: point,
                centered: ctrl_held,
                constrain_square: shift_held,
            };
        }

        // Mouse drag: update rectangle
        if self.rsp_dragged(response) {
            if let ToolState::CreatingRectangle { start_point, .. } = shared.tool_state {
                *shared.tool_state = ToolState::CreatingRectangle {
                    start_point: *start_point,
                    current_point: point,
                    centered: ctrl_held,
                    constrain_square: shift_held,
                };
            }
        }

        // Mouse up: create the rectangle shape
        if self.rsp_drag_stopped(response) || (self.rsp_any_released(ui) && matches!(shared.tool_state, ToolState::CreatingRectangle { .. })) {
            if let ToolState::CreatingRectangle { start_point, current_point, centered, constrain_square } = shared.tool_state.clone() {
                // Calculate rectangle bounds in world space
                let (min_x, min_y, max_x, max_y) = if centered {
                    // Centered mode: start_point is center
                    let dx = current_point.x - start_point.x;
                    let dy = current_point.y - start_point.y;

                    let (half_w, half_h) = if constrain_square {
                        let half = dx.abs().max(dy.abs());
                        (half, half)
                    } else {
                        (dx.abs(), dy.abs())
                    };

                    (start_point.x - half_w, start_point.y - half_h,
                     start_point.x + half_w, start_point.y + half_h)
                } else {
                    // Corner mode: start_point is corner
                    let mut mn_x = start_point.x.min(current_point.x);
                    let mut mn_y = start_point.y.min(current_point.y);
                    let mut mx_x = start_point.x.max(current_point.x);
                    let mut mx_y = start_point.y.max(current_point.y);

                    if constrain_square {
                        let w = mx_x - mn_x;
                        let h = mx_y - mn_y;
                        let size = w.max(h);

                        if current_point.x > start_point.x {
                            mx_x = mn_x + size;
                        } else {
                            mn_x = mx_x - size;
                        }

                        if current_point.y > start_point.y {
                            mx_y = mn_y + size;
                        } else {
                            mn_y = mx_y - size;
                        }
                    }

                    (mn_x, mn_y, mx_x, mx_y)
                };

                let width = max_x - min_x;
                let height = max_y - min_y;

                // Only create shape if rectangle has non-zero size
                if width > 1.0 && height > 1.0 {
                    if is_raster {
                        let sc = *shared.stroke_color;
                        let fc = *shared.fill_color;
                        let fill_en = *shared.fill_enabled;
                        let thickness = *shared.stroke_width as f32;
                        // Subtract 0.5 to align with Vello's pixel-center convention
                        // (ImageBrush displays pixel (px,py) centered at world (px+0.5, py+0.5))
                        let (x0, y0, x1, y1) = (min_x as f32 - 0.5, min_y as f32 - 0.5, max_x as f32 - 0.5, max_y as f32 - 0.5);
                        let stroke_rgba = [sc.r(), sc.g(), sc.b(), sc.a()];
                        let fill_rgba = fill_en.then(|| [fc.r(), fc.g(), fc.b(), fc.a()]);
                        Self::apply_raster_pixel_edit(shared, active_layer_id, "Draw rectangle", |pixels, w, h| {
                            lightningbeam_core::raster_draw::draw_rect(
                                pixels, w, h, x0, y0, x1, y1,
                                Some(stroke_rgba), fill_rgba, thickness,
                            );
                        });
                    } else {
                        use lightningbeam_core::shape::{ShapeColor, StrokeStyle};
                        use lightningbeam_core::actions::AddShapeAction;

                        let path = Self::create_rectangle_path(min_x, min_y, max_x, max_y);
                        let fill_color = if *shared.fill_enabled {
                            Some(ShapeColor::from_egui(*shared.fill_color))
                        } else {
                            None
                        };
                        let action = AddShapeAction::new(
                            active_layer_id,
                            *shared.playback_time,
                            path,
                            Some(StrokeStyle { width: *shared.stroke_width, ..Default::default() }),
                            Some(ShapeColor::from_egui(*shared.stroke_color)),
                            fill_color,
                            true, // closed
                        ).with_description("Add rectangle");
                        let _ = shared.action_executor.execute(Box::new(action));
                    }
                    // Clear tool state to stop preview rendering
                    *shared.tool_state = ToolState::Idle;
                }
            }
        }
    }

    /// Text tool: click the stage to create a text layer.
    /// - Active layer is Vector → create a clip (VectorClip + instance) containing a
    ///   text layer, then enter that clip so the text is directly editable.
    /// - Otherwise (raster/video/none) → create a new top-level text layer.
    fn handle_text_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::text_layer::{TextLayer, TextContent};
        use lightningbeam_core::actions::{AddLayerAction, CreateTextClipAction};
        use vello::kurbo::Point;

        // Allow dragging the active text layer's resize handles with the Text tool too
        // (runs on drag events, so it must precede the click-only guard below).
        if self.handle_text_box_resize(ui, response, world_pos, shared) {
            return;
        }
        // Only act on a click (ignore drags / hovers).
        if !self.rsp_clicked(response) {
            return;
        }

        let point = Point::new(world_pos.x as f64, world_pos.y as f64);

        // Click on an existing text box → edit it (don't spawn a duplicate).
        if let Some(hit_id) = self.text_layer_at(point, shared) {
            if self.text_edit_layer != Some(hit_id) {
                if let Some(cur) = self.text_edit_layer {
                    self.commit_text_edit(shared, cur);
                }
                *shared.active_layer_id = Some(hit_id);
                self.begin_text_edit(hit_id);
            }
            return;
        }

        // Empty space → commit any in-progress edit, then create a new text layer.
        if let Some(cur) = self.text_edit_layer {
            self.commit_text_edit(shared, cur);
        }

        let fc = *shared.fill_color;
        let color = [
            fc.r() as f32 / 255.0,
            fc.g() as f32 / 255.0,
            fc.b() as f32 / 255.0,
            fc.a() as f32 / 255.0,
        ];

        let is_vector = shared
            .active_layer_id
            .and_then(|id| shared.action_executor.document().get_layer(&id))
            .map_or(false, |l| matches!(l, AnyLayer::Vector(_)));

        if is_vector {
            let parent_id = shared.active_layer_id.unwrap();
            // The text layer sits at the clip's origin; the instance is placed at the click.
            let mut tl = TextLayer::new("Text", Point::ZERO);
            tl.content = TextContent { color, ..TextContent::default() };
            let text_layer_id = tl.layer.id;
            let clip_id = uuid::Uuid::new_v4();
            let instance_id = uuid::Uuid::new_v4();
            let action = CreateTextClipAction::new(parent_id, tl, (point.x, point.y))
                .with_ids(clip_id, instance_id);
            if shared.action_executor.execute(Box::new(action)).is_ok() {
                // Enter the new clip; main.rs activates the clip's first layer (the text layer).
                *shared.pending_enter_clip = Some((clip_id, instance_id, parent_id));
                self.begin_text_edit(text_layer_id);
                self.text_edit_is_new = true;
                self.text_edit_created_clip = Some(clip_id);
            }
        } else {
            // Raster / video / group / no layer → new top-level text layer, created in
            // the current editing context (root, or the clip currently being edited).
            let mut tl = TextLayer::new("Text", point);
            tl.content = TextContent { color, ..TextContent::default() };
            let text_layer_id = tl.layer.id;
            let action = AddLayerAction::new(AnyLayer::Text(tl))
                .with_target_clip(shared.editing_clip_id);
            if shared.action_executor.execute(Box::new(action)).is_ok() {
                *shared.active_layer_id = Some(text_layer_id);
                self.begin_text_edit(text_layer_id);
                self.text_edit_is_new = true;
            }
        }
    }

    /// Handle dragging a text box resize handle. Returns true if the interaction was
    /// consumed (so the normal select/create logic should be skipped this frame).
    /// `world_pos` is in the active layer's local space (clip-local when editing a clip),
    /// which matches the box coordinates, so hit-testing is axis-aligned here.
    /// Index (0..8) of the text-box resize handle under `(mx,my)`, if any.
    /// 0=TL 1=TR 2=BR 3=BL (corners), 4=Top 5=Right 6=Bottom 7=Left (edges).
    fn text_handle_at(ox: f64, oy: f64, bw: f64, bh: f64, mx: f64, my: f64, tol: f64) -> Option<usize> {
        let pts = [
            (ox, oy), (ox + bw, oy), (ox + bw, oy + bh), (ox, oy + bh),
            (ox + bw * 0.5, oy), (ox + bw, oy + bh * 0.5),
            (ox + bw * 0.5, oy + bh), (ox, oy + bh * 0.5),
        ];
        pts.iter().position(|(hx, hy)| (hx - mx).abs() <= tol && (hy - my).abs() <= tol)
    }

    /// Resize cursor for a text-box handle index (reuses the shared corner/edge mapping).
    fn text_handle_cursor(idx: usize) -> egui::CursorIcon {
        if idx < 4 { corner_resize_cursor(idx) } else { edge_resize_cursor(idx - 4) }
    }

    fn handle_text_box_resize(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) -> bool {
        use lightningbeam_core::layer::AnyLayer;

        let Some(layer_id) = *shared.active_layer_id else { return false };
        let Some((ox, oy, bw, bh)) = (match shared.action_executor.document().get_layer(&layer_id) {
            Some(AnyLayer::Text(tl)) => Some((tl.box_origin.x, tl.box_origin.y, tl.box_width, tl.box_height)),
            _ => None,
        }) else { return false };

        let (mx, my) = (world_pos.x as f64, world_pos.y as f64);
        let tol = 6.0 / (self.zoom as f64).max(1e-3);

        // Hover feedback: show a resize cursor over a handle when not already dragging.
        if self.text_box_drag.is_none() {
            if let Some(idx) = Self::text_handle_at(ox, oy, bw, bh, mx, my, tol) {
                ui.ctx().set_cursor_icon(Self::text_handle_cursor(idx));
            }
        }

        // Begin a handle drag: hit-test the 8 handles.
        if self.rsp_drag_started(response) && self.text_box_drag.is_none() {
            if let Some(idx) = Self::text_handle_at(ox, oy, bw, bh, mx, my, tol) {
                self.text_box_drag = Some((layer_id, idx, ox, oy, bw, bh));
                return true;
            }
        }

        let Some((drag_id, idx, sox, soy, sbw, sbh)) = self.text_box_drag else { return false };
        if drag_id != layer_id { return false; }

        if self.rsp_dragged(response) {
            let (no, nw, nh) = Self::resize_text_box(idx, sox, soy, sbw, sbh, mx, my);
            // Live preview (no undo entry).
            let doc = shared.action_executor.document_mut();
            if let Some(AnyLayer::Text(tl)) = doc.get_layer_mut(&layer_id) {
                tl.box_origin = no;
                tl.box_width = nw;
                tl.box_height = nh;
            }
            return true;
        }

        if self.rsp_drag_stopped(response) {
            let (no, nw, nh) = Self::resize_text_box(idx, sox, soy, sbw, sbh, mx, my);
            // Restore the start box, then record one undoable resize.
            {
                let doc = shared.action_executor.document_mut();
                if let Some(AnyLayer::Text(tl)) = doc.get_layer_mut(&layer_id) {
                    tl.box_origin = vello::kurbo::Point::new(sox, soy);
                    tl.box_width = sbw;
                    tl.box_height = sbh;
                }
            }
            let action = lightningbeam_core::actions::ResizeTextBoxAction::new(layer_id, no, nw, nh);
            let _ = shared.action_executor.execute(Box::new(action));
            self.text_box_drag = None;
            // A resize is now the top undo entry, so the creation can no longer be
            // rolled back by an empty-commit; keep the layer even if left empty.
            self.text_edit_is_new = false;
            return true;
        }

        true
    }

    /// Compute a new (origin, width, height) for a text box given a dragged handle.
    /// Handles: 0=TL 1=TR 2=BR 3=BL (corners), 4=T 5=R 6=B 7=L (edges).
    fn resize_text_box(idx: usize, ox: f64, oy: f64, w: f64, h: f64, mx: f64, my: f64)
        -> (vello::kurbo::Point, f64, f64)
    {
        const MIN: f64 = 8.0;
        let (mut l, mut r, mut t, mut b) = (ox, ox + w, oy, oy + h);
        match idx {
            0 => { l = mx; t = my; }
            1 => { r = mx; t = my; }
            2 => { r = mx; b = my; }
            3 => { l = mx; b = my; }
            4 => { t = my; }
            5 => { r = mx; }
            6 => { b = my; }
            7 => { l = mx; }
            _ => {}
        }
        if r - l < MIN {
            if matches!(idx, 0 | 3 | 7) { l = r - MIN; } else { r = l + MIN; }
        }
        if b - t < MIN {
            if matches!(idx, 0 | 1 | 4) { t = b - MIN; } else { b = t + MIN; }
        }
        (vello::kurbo::Point::new(l, t), r - l, b - t)
    }

    /// Begin in-place editing of an existing text layer (not a fresh creation).
    fn begin_text_edit(&mut self, layer_id: uuid::Uuid) {
        self.text_edit_layer = Some(layer_id);
        self.text_edit_buffer.clear();
        self.text_edit_request_focus = true;
        self.text_edit_cursor = None;
        self.text_edit_original = None; // captured on the first update frame
        self.text_edit_is_new = false;
        self.text_edit_created_clip = None;
    }

    /// Clear all in-place text editing state.
    fn finish_text_edit_state(&mut self) {
        self.text_edit_layer = None;
        self.text_edit_buffer.clear();
        self.text_edit_cursor = None;
        self.text_edit_original = None;
        self.text_edit_request_focus = false;
        self.text_edit_is_new = false;
        self.text_edit_created_clip = None;
    }

    /// Commit the current in-place edit as a single undoable step.
    fn commit_text_edit(&mut self, shared: &mut SharedPaneState, layer_id: uuid::Uuid) {
        use lightningbeam_core::actions::SetTextContentAction;

        // A freshly-created layer left empty is removed by rolling back its creation
        // (the top undo entry), which cleanly reverses both the root and clip branches.
        if self.text_edit_is_new && self.text_edit_buffer.trim().is_empty() {
            let _ = shared.action_executor.undo();
            if *shared.active_layer_id == Some(layer_id) {
                *shared.active_layer_id = None;
            }
            // If creating it entered a new clip, leave that clip (it no longer exists).
            if self.text_edit_created_clip.is_some() {
                *shared.pending_exit_clip = true;
            }
            self.finish_text_edit_state();
            return;
        }

        if let Some(orig) = self.text_edit_original.take() {
            let mut final_content = orig.clone();
            final_content.text = self.text_edit_buffer.clone();
            if final_content != orig {
                // The document already holds `final_content` (live preview); with_old
                // records the pre-edit value so undo restores it in one step.
                let action = SetTextContentAction::with_old(layer_id, orig, final_content);
                let _ = shared.action_executor.execute(Box::new(action));
            }
        }
        self.finish_text_edit_state();
    }

    /// Find the topmost text layer in the current editing context whose box contains
    /// `point` (in the context's local space, which matches `world_pos`).
    fn text_layer_at(&self, point: vello::kurbo::Point, shared: &SharedPaneState) -> Option<uuid::Uuid> {
        use lightningbeam_core::layer::AnyLayer;
        let doc = shared.action_executor.document();
        let layers = doc.context_layers(shared.editing_clip_id.as_ref());
        for layer in layers.into_iter().rev() {
            if let AnyLayer::Text(tl) = layer {
                let r = vello::kurbo::Rect::from_origin_size(
                    tl.box_origin, (tl.box_width, tl.box_height));
                if r.contains(point) {
                    return Some(tl.layer.id);
                }
            }
        }
        None
    }

    /// Where the caret of the text being edited is, for the system's input method
    fn text_caret_on_screen(&self, rect: egui::Rect, layer_id: uuid::Uuid, shared: &SharedPaneState) -> Option<egui::Rect> {
        use lightningbeam_core::layer::AnyLayer;
        let doc = shared.action_executor.document();
        let Some(AnyLayer::Text(tl)) = doc.get_layer(&layer_id) else { return None };
        let (_, caret) = self.text_edit_cursor?;
        let content = tl.content_at(*shared.playback_time);
        let (x0, y0, x1, y1) = lightningbeam_core::fonts::caret_geometry(content, tl.box_width as f32, caret.min(content.text.len()))?;
        let clip = match (shared.editing_parent_layer_id, shared.editing_instance_id) {
            (Some(parent), Some(instance)) => match doc.get_layer(&parent) {
                Some(AnyLayer::Vector(vl)) => vl.clip_instances.iter().find(|ci| ci.id == instance).map(|ci| ci.transform.to_affine()),
                _ => None,
            },
            _ => None,
        };
        let origin = tl.box_origin.to_vec2();
        let caret = clip.unwrap_or_default().transform_rect_bbox(vello::kurbo::Rect::new(x0, y0, x1, y1) + origin);
        let on_screen = |x: f64, y: f64| rect.min + self.pan_offset + egui::vec2(x as f32, y as f32) * self.zoom;
        Some(egui::Rect::from_min_max(on_screen(caret.x0, caret.y0), on_screen(caret.x1, caret.y1)))
    }

    /// Drive the hybrid in-place text editor: a hidden, focused egui `TextEdit` captures
    /// keystrokes/IME and the caret position; the text + caret are rendered in Vello.
    /// The field is parked far offscreen (`constrain(false)` so egui doesn't clamp it back
    /// on-screen) — invisible and not intercepting pointer events over the text box.
    fn update_text_editing(&mut self, ui: &mut egui::Ui, rect: egui::Rect, shared: &mut SharedPaneState) {
        use lightningbeam_core::layer::AnyLayer;
        let Some(layer_id) = self.text_edit_layer else { return };

        // Current text, or bail (and clear) if the layer is gone / not text anymore.
        let cur_text = {
            let doc = shared.action_executor.document();
            match doc.get_layer(&layer_id) {
                Some(AnyLayer::Text(tl)) => {
                    if self.text_edit_original.is_none() {
                        self.text_edit_original = Some(tl.content.clone());
                        self.text_edit_buffer = tl.content.text.clone();
                    }
                    tl.content.text.clone()
                }
                _ => { self.finish_text_edit_state(); return; }
            }
        };

        // Escape cancels: restore the pre-edit content and exit.
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            if let Some(orig) = self.text_edit_original.take() {
                let doc = shared.action_executor.document_mut();
                if let Some(AnyLayer::Text(tl)) = doc.get_layer_mut(&layer_id) {
                    tl.content = orig;
                }
            }
            self.finish_text_edit_state();
            return;
        }

        // Hidden, focused TextEdit parked offscreen (constrain(false) keeps egui from
        // clamping it back into view). Captures keyboard/IME + caret only.
        let te_id = egui::Id::new(("lb_text_edit", layer_id));
        let output = egui::Area::new(egui::Id::new(("lb_text_edit_area", layer_id)))
            .constrain(false)
            .fixed_pos(egui::pos2(-100_000.0, -100_000.0))
            .show(ui.ctx(), |ui| {
                egui::TextEdit::multiline(&mut self.text_edit_buffer)
                    .id(te_id)
                    .desired_width(1.0)
                    .show(ui)
            })
            .inner;

        // Acquire and hold keyboard focus; once acquired, losing it commits the edit.
        if self.text_edit_request_focus {
            if output.response.has_focus() {
                self.text_edit_request_focus = false;
            } else {
                output.response.request_focus();
            }
        } else if !output.response.has_focus() {
            self.commit_text_edit(shared, layer_id);
            return;
        }

        // Caret/selection → byte offsets for the Vello caret.
        if let Some(cr) = output.cursor_range {
            let anchor = char_to_byte(&self.text_edit_buffer, cr.secondary.index);
            let focus = char_to_byte(&self.text_edit_buffer, cr.primary.index);
            self.text_edit_cursor = Some((anchor, focus));
        }

        // The field is off screen, so egui doesn't ask for a keyboard or input method for it
        if output.response.has_focus() {
            let caret = self.text_caret_on_screen(rect, layer_id, shared).map_or(rect, |r| r.intersect(rect));
            let caret = if caret.is_positive() { caret } else { rect };
            ui.ctx().output_mut(|o| o.ime = Some(egui::output::IMEOutput { rect: caret, cursor_rect: caret }));
        }

        // Live preview: push the buffer into the document text (no undo entry).
        if self.text_edit_buffer != cur_text {
            let doc = shared.action_executor.document_mut();
            if let Some(AnyLayer::Text(tl)) = doc.get_layer_mut(&layer_id) {
                tl.content.text = self.text_edit_buffer.clone();
            }
        }
    }

    fn handle_ellipse_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shift_held: bool,
        ctrl_held: bool,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        let is_raster = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Raster(_)));
        let is_vector = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Vector(_)));
        if !is_raster && !is_vector { return; }

        let point = self.snap_point(Point::new(world_pos.x as f64, world_pos.y as f64), shared);

        // Mouse down: start creating ellipse (clears any previous preview)
        if self.rsp_drag_started(response) || self.rsp_clicked(response) {
            *shared.tool_state = ToolState::CreatingEllipse {
                start_point: point,
                current_point: point,
                corner_mode: !ctrl_held,  // Inverted: Ctrl = centered (like rectangle)
                constrain_circle: shift_held,
            };
        }

        // Mouse drag: update ellipse
        if self.rsp_dragged(response) {
            if let ToolState::CreatingEllipse { start_point, .. } = shared.tool_state {
                *shared.tool_state = ToolState::CreatingEllipse {
                    start_point: *start_point,
                    current_point: point,
                    corner_mode: !ctrl_held,  // Inverted: Ctrl = centered (like rectangle)
                    constrain_circle: shift_held,
                };
            }
        }

        // Mouse up: create the ellipse shape
        if self.rsp_drag_stopped(response) || (self.rsp_any_released(ui) && matches!(shared.tool_state, ToolState::CreatingEllipse { .. })) {
            if let ToolState::CreatingEllipse { start_point, current_point, corner_mode, constrain_circle } = shared.tool_state.clone() {
                // Calculate ellipse parameters based on mode
                // Note: corner_mode is true when Ctrl is NOT held (inverted for consistency with rectangle)
                let (rx, ry, position) = if corner_mode {
                    // Corner mode (default): start_point is corner of bounding box
                    let min_x = start_point.x.min(current_point.x);
                    let min_y = start_point.y.min(current_point.y);
                    let max_x = start_point.x.max(current_point.x);
                    let max_y = start_point.y.max(current_point.y);

                    let width = max_x - min_x;
                    let height = max_y - min_y;

                    let (rx, ry) = if constrain_circle {
                        let radius = width.max(height) / 2.0;
                        (radius, radius)
                    } else {
                        (width / 2.0, height / 2.0)
                    };

                    let position = Point::new(min_x + rx, min_y + ry);

                    (rx, ry, position)
                } else {
                    // Center mode (Ctrl held): start_point is center
                    let dx = (current_point.x - start_point.x).abs();
                    let dy = (current_point.y - start_point.y).abs();

                    let (rx, ry) = if constrain_circle {
                        let radius = (dx * dx + dy * dy).sqrt();
                        (radius, radius)
                    } else {
                        (dx, dy)
                    };

                    (rx, ry, start_point)
                };

                // Only create shape if ellipse has non-zero size
                if rx > 1.0 && ry > 1.0 {
                    if is_raster {
                        let sc = *shared.stroke_color;
                        let fc = *shared.fill_color;
                        let fill_en = *shared.fill_enabled;
                        let thickness = *shared.stroke_width as f32;
                        let (cx, cy) = (position.x as f32 - 0.5, position.y as f32 - 0.5);
                        let (erx, ery) = (rx as f32, ry as f32);
                        let stroke_rgba = [sc.r(), sc.g(), sc.b(), sc.a()];
                        let fill_rgba = fill_en.then(|| [fc.r(), fc.g(), fc.b(), fc.a()]);
                        Self::apply_raster_pixel_edit(shared, active_layer_id, "Draw ellipse", |pixels, w, h| {
                            lightningbeam_core::raster_draw::draw_ellipse(
                                pixels, w, h, cx, cy, erx, ery,
                                Some(stroke_rgba), fill_rgba, thickness,
                            );
                        });
                    } else {
                        use lightningbeam_core::shape::{ShapeColor, StrokeStyle};
                        use lightningbeam_core::actions::AddShapeAction;

                        let path = Self::create_ellipse_path(position.x, position.y, rx, ry);
                        let fill_color = if *shared.fill_enabled {
                            Some(ShapeColor::from_egui(*shared.fill_color))
                        } else {
                            None
                        };
                        let action = AddShapeAction::new(
                            active_layer_id,
                            *shared.playback_time,
                            path,
                            Some(StrokeStyle { width: *shared.stroke_width, ..Default::default() }),
                            Some(ShapeColor::from_egui(*shared.stroke_color)),
                            fill_color,
                            true, // closed
                        ).with_description("Add ellipse");
                        let _ = shared.action_executor.execute(Box::new(action));
                    }
                    // Clear tool state to stop preview rendering
                    *shared.tool_state = ToolState::Idle;
                }
            }
        }
    }

    fn handle_line_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shift_held: bool,
        _ctrl_held: bool,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        let is_raster = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Raster(_)));
        let is_vector = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Vector(_)));
        if !is_raster && !is_vector { return; }

        let mut point = self.snap_point(Point::new(world_pos.x as f64, world_pos.y as f64), shared);

        // Shift: snap to 45° angle increments (raster; also applied to vector for consistency).
        if shift_held {
            if let ToolState::CreatingLine { start_point, .. } = shared.tool_state {
                let dx = point.x - start_point.x;
                let dy = point.y - start_point.y;
                let len = (dx * dx + dy * dy).sqrt();
                let angle = (dy as f32).atan2(dx as f32);
                let snapped = (angle / (std::f32::consts::PI / 4.0)).round()
                    * (std::f32::consts::PI / 4.0);
                point = Point::new(
                    start_point.x + len * snapped.cos() as f64,
                    start_point.y + len * snapped.sin() as f64,
                );
            }
        }

        // Mouse down: start creating line
        if self.rsp_drag_started(response) || self.rsp_clicked(response) {
            *shared.tool_state = ToolState::CreatingLine {
                start_point: point,
                current_point: point,
            };
        }

        // Mouse drag: update line
        if self.rsp_dragged(response) {
            if let ToolState::CreatingLine { start_point, .. } = shared.tool_state {
                *shared.tool_state = ToolState::CreatingLine {
                    start_point: *start_point,
                    current_point: point,
                };
            }
        }

        // Mouse up: create the line shape
        if self.rsp_drag_stopped(response) || (self.rsp_any_released(ui) && matches!(shared.tool_state, ToolState::CreatingLine { .. })) {
            if let ToolState::CreatingLine { start_point, current_point } = shared.tool_state.clone() {
                let dx = current_point.x - start_point.x;
                let dy = current_point.y - start_point.y;
                let length = (dx * dx + dy * dy).sqrt();

                if length > 1.0 {
                    if is_raster {
                        let sc = *shared.stroke_color;
                        let thickness = *shared.stroke_width as f32;
                        let (ax, ay) = (start_point.x as f32 - 0.5, start_point.y as f32 - 0.5);
                        let (bx, by) = (current_point.x as f32 - 0.5, current_point.y as f32 - 0.5);
                        let stroke_rgba = [sc.r(), sc.g(), sc.b(), sc.a()];
                        Self::apply_raster_pixel_edit(shared, active_layer_id, "Draw line", |pixels, w, h| {
                            lightningbeam_core::raster_draw::draw_line(
                                pixels, w, h, ax, ay, bx, by, stroke_rgba, thickness,
                            );
                        });
                    } else {
                        use lightningbeam_core::shape::{ShapeColor, StrokeStyle};
                        use lightningbeam_core::actions::AddShapeAction;

                        let path = Self::create_line_path(start_point, current_point);
                        let action = AddShapeAction::new(
                            active_layer_id,
                            *shared.playback_time,
                            path,
                            Some(StrokeStyle { width: *shared.stroke_width, ..Default::default() }),
                            Some(ShapeColor::from_egui(*shared.stroke_color)),
                            None, // no fill for lines
                            false, // not closed
                        ).with_description("Add line");
                        let _ = shared.action_executor.execute(Box::new(action));
                    }
                    *shared.tool_state = ToolState::Idle;
                }
            }
        }
    }

    fn handle_polygon_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        _shift_held: bool,
        _ctrl_held: bool,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        let active_layer = match shared.action_executor.document().get_layer(&active_layer_id) {
            Some(layer) => layer,
            None => return,
        };

        let is_raster = matches!(active_layer, AnyLayer::Raster(_));
        let is_vector = matches!(active_layer, AnyLayer::Vector(_));
        if !is_raster && !is_vector {
            return;
        }

        let num_sides = *shared.polygon_sides;
        let point = self.snap_point(Point::new(world_pos.x as f64, world_pos.y as f64), shared);

        // Mouse down: start creating polygon (center point)
        if self.rsp_drag_started(response) || self.rsp_clicked(response) {
            *shared.tool_state = ToolState::CreatingPolygon {
                center: point,
                current_point: point,
                num_sides,
            };
        }

        // Mouse drag: update polygon radius
        if self.rsp_dragged(response) {
            if let ToolState::CreatingPolygon { center, num_sides, .. } = shared.tool_state {
                *shared.tool_state = ToolState::CreatingPolygon {
                    center: *center,
                    current_point: point,
                    num_sides: *num_sides,
                };
            }
        }

        // Mouse up: create the polygon shape
        if self.rsp_drag_stopped(response) || (self.rsp_any_released(ui) && matches!(shared.tool_state, ToolState::CreatingPolygon { .. })) {
            if let ToolState::CreatingPolygon { center, current_point, num_sides } = shared.tool_state.clone() {
                // Calculate radius
                let dx = current_point.x - center.x;
                let dy = current_point.y - center.y;
                let radius = (dx * dx + dy * dy).sqrt();

                // Only create shape if polygon has reasonable size
                if radius > 5.0 {
                    if is_raster {
                        use lightningbeam_core::raster_draw;
                        use std::f64::consts::TAU;

                        let cx = center.x as f32 - 0.5;
                        let cy = center.y as f32 - 0.5;
                        let r = radius as f32;
                        let n = num_sides as usize;
                        let vertices: Vec<(f32, f32)> = (0..n).map(|i| {
                            let angle = (i as f64 / n as f64) * TAU - std::f64::consts::FRAC_PI_2;
                            (cx + r * angle.cos() as f32, cy + r * angle.sin() as f32)
                        }).collect();

                        let stroke_color = shared.stroke_color.to_array();
                        let stroke_rgba = [stroke_color[0], stroke_color[1], stroke_color[2], stroke_color[3]];
                        let fill_rgba = if *shared.fill_enabled {
                            let fc = shared.fill_color.to_array();
                            Some([fc[0], fc[1], fc[2], fc[3]])
                        } else {
                            None
                        };
                        let thickness = *shared.stroke_width as f32;

                        let _ = Self::apply_raster_pixel_edit(shared, active_layer_id, "Add polygon", |pixels, w, h| {
                            raster_draw::draw_polygon(pixels, w, h, &vertices, Some(stroke_rgba), fill_rgba, thickness);
                        });
                    } else {
                        use lightningbeam_core::shape::{ShapeColor, StrokeStyle};
                        use lightningbeam_core::actions::AddShapeAction;

                        let path = Self::create_polygon_path(center, num_sides, radius);

                        let fill_color = if *shared.fill_enabled {
                            Some(ShapeColor::from_egui(*shared.fill_color))
                        } else {
                            None
                        };

                        let action = AddShapeAction::new(
                            active_layer_id,
                            *shared.playback_time,
                            path,
                            Some(StrokeStyle { width: *shared.stroke_width, ..Default::default() }),
                            Some(ShapeColor::from_egui(*shared.stroke_color)),
                            fill_color,
                            true, // closed
                        ).with_description("Add polygon");
                        let _ = shared.action_executor.execute(Box::new(action));
                    }

                    // Clear tool state to stop preview rendering
                    *shared.tool_state = ToolState::Idle;
                }
            }
        }
    }

    fn handle_eyedropper_tool(
        &mut self,
        _ui: &mut egui::Ui,
        response: &egui::Response,
        screen_pos: egui::Pos2,
        shared: &mut SharedPaneState,
    ) {
        // On click, store the screen position and which swatch the sample lands in.
        if self.rsp_clicked(response) {
            let mode = if shared.raster_settings.eyedropper_use_fg {
                super::ColorMode::Stroke
            } else {
                super::ColorMode::Fill
            };
            self.pending_eyedropper_sample = Some((screen_pos, mode));
        }
    }

    fn handle_region_select_tool(
        &mut self,
        _ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shift_held: bool,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::{ToolState, RegionSelectMode};
        use lightningbeam_core::region_select;
        use vello::kurbo::{Point, Rect as KurboRect};

        let point = Point::new(world_pos.x as f64, world_pos.y as f64);

        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        // Mouse down: start region selection. Clear the existing selection unless shift
        // is held (additive), mirroring the marquee. Region select populates the same
        // `Selection` ID sets as every other tool.
        if self.rsp_drag_started(response) {
            if !shift_held {
                shared.selection.clear();
            }

            match *shared.region_select_mode {
                RegionSelectMode::Rectangle => {
                    *shared.tool_state = ToolState::RegionSelectingRect {
                        start: point,
                        current: point,
                    };
                }
                RegionSelectMode::Lasso => {
                    *shared.tool_state = ToolState::RegionSelectingLasso {
                        points: vec![point],
                    };
                }
            }
        }

        // Mouse drag: update region
        if self.rsp_dragged(response) {
            match shared.tool_state {
                ToolState::RegionSelectingRect { ref start, .. } => {
                    let start = *start;
                    *shared.tool_state = ToolState::RegionSelectingRect {
                        start,
                        current: point,
                    };
                }
                ToolState::RegionSelectingLasso { ref mut points } => {
                    if let Some(last) = points.last() {
                        if (point.x - last.x).hypot(point.y - last.y) > 3.0 {
                            points.push(point);
                        }
                    }
                }
                _ => {}
            }
        }

        // Mouse up: execute region selection
        if self.rsp_drag_stopped(response) {
            let region_path = match &*shared.tool_state {
                ToolState::RegionSelectingRect { start, current } => {
                    let min_x = start.x.min(current.x);
                    let min_y = start.y.min(current.y);
                    let max_x = start.x.max(current.x);
                    let max_y = start.y.max(current.y);
                    // Ignore tiny drags
                    if (max_x - min_x) < 2.0 || (max_y - min_y) < 2.0 {
                        *shared.tool_state = ToolState::Idle;
                        return;
                    }
                    Some(region_select::rect_to_path(KurboRect::new(min_x, min_y, max_x, max_y)))
                }
                ToolState::RegionSelectingLasso { points } => {
                    if points.len() >= 3 {
                        Some(region_select::lasso_to_path(points))
                    } else {
                        None
                    }
                }
                _ => None,
            };

            *shared.tool_state = ToolState::Idle;

            if let Some(region_path) = region_path {
                Self::execute_region_select(shared, region_path, active_layer_id);
            }
        }
    }

    /// Execute region selection (rect or lasso): cut the geometry along the region
    /// outline (an undoable edit) and select the resulting inside sub-pieces into the
    /// normal `Selection`. This is the single, unified selection path — there is no
    /// separate floating "region selection" anymore.
    fn execute_region_select(
        shared: &mut SharedPaneState,
        region_path: vello::kurbo::BezPath,
        layer_id: uuid::Uuid,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::region_select::line_to_cubic;
        use vello::kurbo::Line;

        let time = *shared.playback_time;

        use lightningbeam_core::vector_graph::{EdgeId, FillId};
        use std::collections::HashSet;
        use vello::kurbo::{ParamCurve, Shape as _};

        // Convert region path line segments to CubicBez for insert_stroke
        let segments: Vec<_> = {
            let mut segs = Vec::new();
            let mut current = vello::kurbo::Point::ZERO;
            let mut subpath_start = vello::kurbo::Point::ZERO;
            for el in region_path.elements() {
                match *el {
                    vello::kurbo::PathEl::MoveTo(p) => {
                        current = p;
                        subpath_start = p;
                    }
                    vello::kurbo::PathEl::LineTo(p) => {
                        segs.push(line_to_cubic(&Line::new(current, p)));
                        current = p;
                    }
                    vello::kurbo::PathEl::ClosePath => {
                        if current.distance(subpath_start) > 1e-10 {
                            segs.push(line_to_cubic(&Line::new(current, subpath_start)));
                        }
                        current = subpath_start;
                    }
                    vello::kurbo::PathEl::CurveTo(p1, p2, p3) => {
                        segs.push(vello::kurbo::CubicBez::new(current, p1, p2, p3));
                        current = p3;
                    }
                    vello::kurbo::PathEl::QuadTo(_p1, p2) => {
                        segs.push(line_to_cubic(&Line::new(current, p2)));
                        current = p2;
                    }
                }
            }
            segs
        };

        if segments.is_empty() {
            return;
        }

        // Cut a copy of the graph along the region outline, then classify which resulting
        // pieces lie inside. We work on a clone so the cut can be committed as a single
        // undoable action (or discarded entirely if the region caught nothing).
        let (graph_before, graph_after, inside_edges, inside_fills) = {
            let document = shared.action_executor.document();
            let graph = match document.get_layer(&layer_id) {
                Some(AnyLayer::Vector(vl)) => match vl.graph_at_time(time) {
                    Some(d) => d,
                    None => return,
                },
                _ => return,
            };

            let graph_before = graph.clone();
            let mut graph_after = graph_before.clone();

            // Debug capture (set LIGHTNINGBEAM_DUMP_REGION=1): write the exact pre-cut graph
            // + lasso segments to a numbered JSON file under the temp dir, so a misbehaving
            // region select can be replayed deterministically as a regression test.
            if std::env::var_os("LIGHTNINGBEAM_DUMP_REGION").is_some() {
                use std::sync::atomic::{AtomicUsize, Ordering};
                static DUMP_N: AtomicUsize = AtomicUsize::new(0);
                let n = DUMP_N.fetch_add(1, Ordering::Relaxed);
                let seg_pts: Vec<[[f64; 2]; 4]> = segments
                    .iter()
                    .map(|c| [[c.p0.x, c.p0.y], [c.p1.x, c.p1.y], [c.p2.x, c.p2.y], [c.p3.x, c.p3.y]])
                    .collect();
                if let Ok(graph_json) = serde_json::to_value(&graph_before) {
                    let dump = serde_json::json!({ "graph": graph_json, "segments": seg_pts });
                    let path = std::env::temp_dir().join(format!("lightningbeam_region_dump_{n}.json"));
                    match serde_json::to_string_pretty(&dump).map(|s| std::fs::write(&path, s)) {
                        Ok(Ok(())) => eprintln!("[region dump] wrote {}", path.display()),
                        e => eprintln!("[region dump] failed: {e:?}"),
                    }
                }
            }

            // Insert the region boundary as invisible edges (no stroke style/color) so any
            // shape the region crosses is split into inside/outside sub-fills.
            let region_edge_ids = graph_after.insert_stroke(&segments, None, None, 1.0);
            let region_edge_set: HashSet<EdgeId> = region_edge_ids.iter().copied().collect();

            // The lasso outline portions that DON'T cross geometry leave dangling invisible
            // edges (no stroke, not part of any fill). Drop them so they can't be selected
            // or edited later; the cut edges (now part of a fill boundary) are kept.
            graph_after.gc_invisible_edges();

            // Classify edges: inside by midpoint winding (excluding the cut edges themselves).
            let mut inside_edges: Vec<EdgeId> = Vec::new();
            for (i, edge) in graph_after.edges.iter().enumerate() {
                let eid = EdgeId(i as u32);
                if edge.deleted || region_edge_set.contains(&eid) {
                    continue;
                }
                let mid = edge.curve.eval(0.5);
                if region_path.winding(mid) != 0 {
                    inside_edges.push(eid);
                }
            }

            // Classify fills: inside if a guaranteed-interior point of the fill is inside
            // the lasso. (A non-convex sub-fill's edge-midpoint average can fall inside the
            // lasso even when the shape is mostly outside, so use fill_interior_point.)
            let mut inside_fills: Vec<FillId> = Vec::new();
            for (i, fill) in graph_after.fills.iter().enumerate() {
                let fid = FillId(i as u32);
                if fill.deleted {
                    continue;
                }
                let probe = graph_after.fill_interior_point(fid);
                if region_path.winding(probe) != 0 {
                    inside_fills.push(fid);
                }
            }

            (graph_before, graph_after, inside_edges, inside_fills)
        };

        // Nothing inside: don't mutate the graph (avoid littering it with stray cut
        // edges), leaving the selection as cleared/extended on drag-start.
        if inside_edges.is_empty() && inside_fills.is_empty() {
            #[cfg(debug_assertions)]
            shared.test_mode.clear_pending_geometry();
            return;
        }

        // Record the undo depth before the first cut of this selection session, so a
        // later deselect can heal (undo) the cut(s) if nothing was changed in between.
        // A shift-additive series of cuts keeps the same base (it accumulates).
        if shared.pending_region_cut_base.is_none() {
            *shared.pending_region_cut_base = Some(shared.action_executor.undo_depth());
        }

        // Commit the cut as one undoable edit.
        let action = lightningbeam_core::actions::ModifyGraphAction::new(
            layer_id,
            time,
            graph_before,
            graph_after,
            "Region select",
        );
        if let Err(e) = shared.action_executor.execute(Box::new(action)) {
            eprintln!("Region select cut failed: {}", e);
            #[cfg(debug_assertions)]
            shared.test_mode.clear_pending_geometry();
            return;
        }

        // Select the inside sub-pieces from the now-current (post-cut) graph. The fill/edge
        // ids are stable because the committed graph is exactly `graph_after`.
        if let Some(AnyLayer::Vector(vl)) = shared.action_executor.document().get_layer(&layer_id) {
            if let Some(graph) = vl.graph_at_time(time) {
                for fid in &inside_fills {
                    shared.selection.select_fill(*fid, graph);
                }
                for eid in &inside_edges {
                    shared.selection.select_edge(*eid, graph);
                }
            }
        }

        if shared.selection.has_geometry_selection() {
            *shared.focus =
                lightningbeam_core::selection::FocusSelection::Geometry { layer_id, time };
        }

        #[cfg(debug_assertions)]
        shared.test_mode.clear_pending_geometry();
    }

    /// Create a rectangle path centered at origin (easier for curve editing later)
    fn create_rectangle_path(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> vello::kurbo::BezPath {
        use vello::kurbo::{BezPath, Point};

        let mut path = BezPath::new();
        path.move_to(Point::new(min_x, min_y));
        path.line_to(Point::new(max_x, min_y));
        path.line_to(Point::new(max_x, max_y));
        path.line_to(Point::new(min_x, max_y));
        path.close_path();
        path
    }

    /// Create an ellipse path in world space from bezier curves.
    fn create_ellipse_path(cx: f64, cy: f64, rx: f64, ry: f64) -> vello::kurbo::BezPath {
        use vello::kurbo::{BezPath, Point};

        const KAPPA: f64 = 0.5522847498;

        let kx = rx * KAPPA;
        let ky = ry * KAPPA;

        let mut path = BezPath::new();

        // Start at right point
        path.move_to(Point::new(cx + rx, cy));

        // Top-right quadrant (to top point)
        path.curve_to(
            Point::new(cx + rx, cy - ky),
            Point::new(cx + kx, cy - ry),
            Point::new(cx, cy - ry),
        );

        // Top-left quadrant (to left point)
        path.curve_to(
            Point::new(cx - kx, cy - ry),
            Point::new(cx - rx, cy - ky),
            Point::new(cx - rx, cy),
        );

        // Bottom-left quadrant (to bottom point)
        path.curve_to(
            Point::new(cx - rx, cy + ky),
            Point::new(cx - kx, cy + ry),
            Point::new(cx, cy + ry),
        );

        // Bottom-right quadrant (back to right point)
        path.curve_to(
            Point::new(cx + kx, cy + ry),
            Point::new(cx + rx, cy + ky),
            Point::new(cx + rx, cy),
        );

        path.close_path();
        path
    }

    /// Create a line path in world space from start to end.
    fn create_line_path(start: vello::kurbo::Point, end: vello::kurbo::Point) -> vello::kurbo::BezPath {
        use vello::kurbo::BezPath;

        let mut path = BezPath::new();
        path.move_to(start);
        path.line_to(end);
        path
    }

    /// Create a regular polygon path in world space.
    fn create_polygon_path(center: vello::kurbo::Point, num_sides: u32, radius: f64) -> vello::kurbo::BezPath {
        use vello::kurbo::{BezPath, Point};
        use std::f64::consts::PI;

        let mut path = BezPath::new();

        if num_sides < 3 {
            return path;
        }

        let angle_step = 2.0 * PI / num_sides as f64;
        let start_angle = -PI / 2.0;

        let first_x = center.x + radius * start_angle.cos();
        let first_y = center.y + radius * start_angle.sin();
        path.move_to(Point::new(first_x, first_y));

        for i in 1..num_sides {
            let angle = start_angle + angle_step * i as f64;
            let x = center.x + radius * angle.cos();
            let y = center.y + radius * angle.sin();
            path.line_to(Point::new(x, y));
        }

        path.close_path();
        path
    }

    fn handle_draw_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        // Check if we have an active vector layer
        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        let active_layer = match shared.action_executor.document().get_layer(&active_layer_id) {
            Some(layer) => layer,
            None => return,
        };

        // Only work on VectorLayer
        if !matches!(active_layer, AnyLayer::Vector(_)) {
            return;
        }

        let point = Point::new(world_pos.x as f64, world_pos.y as f64);

        // Mouse down: start drawing path (snap the first point)
        if self.rsp_drag_started(response) || self.rsp_clicked(response) {
            let snapped_start = self.snap_point(point, shared);
            *shared.tool_state = ToolState::DrawingPath {
                points: vec![snapped_start],
                simplify_mode: *shared.draw_simplify_mode,
            };
        }

        // Mouse drag: add points to path (no snapping for intermediate freehand points)
        if self.rsp_dragged(response) {
            self.current_snap = None;
            if let ToolState::DrawingPath { points, simplify_mode: _ } = &mut *shared.tool_state {
                // Only add point if it's far enough from the last point (reduce noise)
                const MIN_POINT_DISTANCE: f64 = 2.0;

                if let Some(last_point) = points.last() {
                    let dist_sq = (point.x - last_point.x).powi(2) + (point.y - last_point.y).powi(2);
                    if dist_sq > MIN_POINT_DISTANCE * MIN_POINT_DISTANCE {
                        points.push(point);
                    }
                } else {
                    points.push(point);
                }
            }
        }

        // Mouse up: snap the last point, then complete the path and create shape
        if self.rsp_drag_stopped(response) || (self.rsp_any_released(ui) && matches!(shared.tool_state, ToolState::DrawingPath { .. })) {
            // Snap the final point (extract last point first to avoid borrow conflict)
            let last_point = if let ToolState::DrawingPath { points, .. } = &*shared.tool_state {
                if points.len() >= 2 { Some(*points.last().unwrap()) } else { None }
            } else {
                None
            };
            if let Some(last) = last_point {
                let snapped_end = self.snap_point(last, shared);
                if let ToolState::DrawingPath { points, .. } = &mut *shared.tool_state {
                    *points.last_mut().unwrap() = snapped_end;
                }
            }
            self.current_snap = None;
            if let ToolState::DrawingPath { points, simplify_mode } = shared.tool_state.clone() {
                // Only create shape if we have enough points
                if points.len() >= 2 {
                    use lightningbeam_core::path_fitting::{
                        simplify_rdp, fit_bezier_curves, RdpConfig, SchneiderConfig,
                    };
                    use lightningbeam_core::shape::ShapeColor;
                    use lightningbeam_core::actions::AddShapeAction;

                    // Convert points to the appropriate path based on simplify mode
                    let path = match simplify_mode {
                        lightningbeam_core::tool::SimplifyMode::Corners => {
                            // RDP simplification first, then convert to bezier
                            let config = RdpConfig {
                                tolerance: *shared.rdp_tolerance,
                                highest_quality: false,
                            };
                            let simplified = simplify_rdp(&points, config);

                            // Convert simplified points to smooth bezier with mid-point curves
                            fit_bezier_curves(&simplified, SchneiderConfig {
                                max_error: *shared.schneider_max_error
                            })
                        }
                        lightningbeam_core::tool::SimplifyMode::Smooth => {
                            // Direct Schneider curve fitting for smooth curves
                            let config = SchneiderConfig {
                                max_error: *shared.schneider_max_error,
                            };
                            fit_bezier_curves(&points, config)
                        }
                        lightningbeam_core::tool::SimplifyMode::Verbatim => {
                            // Use raw points as line segments
                            let mut path = vello::kurbo::BezPath::new();
                            if let Some(first) = points.first() {
                                path.move_to(*first);
                                for point in &points[1..] {
                                    path.line_to(*point);
                                }
                            }
                            path
                        }
                    };

                    // A stroke that ends about where it began is a shape to fill, if they're filled
                    let ends_meet = points.len() > 2
                        && points.first().zip(points.last()).is_some_and(|(a, b)| {
                            a.distance(*b) < (*shared.stroke_width * 2.0).max(16.0 / self.zoom as f64)
                        });
                    let closed = *shared.fill_enabled && ends_meet;
                    let mut path = path;
                    if closed {
                        path.close_path();
                    }

                    // Only create shape if path is not empty
                    if !path.is_empty() {
                        use lightningbeam_core::shape::StrokeStyle;
                        // Path is already in world space from mouse coordinates

                        let fill_color = if *shared.fill_enabled {
                            Some(ShapeColor::from_egui(*shared.fill_color))
                        } else {
                            None
                        };

                        let action = AddShapeAction::new(
                            active_layer_id,
                            *shared.playback_time,
                            path,
                            Some(StrokeStyle { width: *shared.stroke_width, ..Default::default() }),
                            Some(ShapeColor::from_egui(*shared.stroke_color)),
                            fill_color,
                            closed,
                        ).with_description("Draw path");
                        let _ = shared.action_executor.execute(Box::new(action));
                    }
                }

                // Clear tool state to stop preview rendering
                *shared.tool_state = ToolState::Idle;
            }
        }
    }

    /// Handle raster stroke tool input (Draw/Erase/Smudge on a raster layer).
    ///
    /// Computes GPU dab lists for each drag event and stores them in
    /// Commit any live floating raster selection into `raw_pixels` right now,
    /// synchronously.  Must be called before capturing `buffer_before` for a
    /// new brush stroke or before starting a new marquee/lasso drag, so the
    /// GPU canvas and undo snapshots are based on the fully-composited canvas.
    ///
    /// Unlike the async `commit_raster_floating_if_any` flag (used for tool
    /// switches detected in main.rs), this path is needed for in-canvas
    /// interactions where the commit must happen *before* other per-frame work.
    fn commit_raster_floating_now(shared: &mut SharedPaneState) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::actions::RasterStrokeAction;
        use lightningbeam_core::selection::RasterFloatingSelection;

        let Some(float): Option<RasterFloatingSelection> =
            shared.selection.raster_floating.take()
        else {
            return;
        };
        let sel = shared.selection.raster_selection.take();

        let document = shared.action_executor.document_mut();
        let Some(AnyLayer::Raster(rl)) = document.get_layer_mut(&float.layer_id) else {
            return;
        };
        let Some(kf) = rl.keyframe_at_mut(float.time) else { return };

        // Ensure the canvas buffer is allocated (empty Vec = blank transparent canvas).
        let expected = (kf.width * kf.height * 4) as usize;
        if kf.raw_pixels.len() != expected {
            kf.raw_pixels.resize(expected, 0);
        }

        // Porter-Duff "src over dst" for sRGB-encoded premultiplied pixels,
        // masked by the selection C when present.
        for row in 0..float.height {
            let dy = float.y + row as i32;
            if dy < 0 || dy >= kf.height as i32 { continue; }
            for col in 0..float.width {
                let dx = float.x + col as i32;
                if dx < 0 || dx >= kf.width as i32 { continue; }
                // Apply selection mask C (if selection exists, only composite where inside)
                if let Some(ref s) = sel {
                    if !s.contains_pixel(dx, dy) { continue; }
                }
                let si = ((row * float.width + col) * 4) as usize;
                let di = ((dy as u32 * kf.width + dx as u32) * 4) as usize;
                let sa = float.pixels[si + 3] as u32;
                if sa == 0 { continue; }
                let da = kf.raw_pixels[di + 3] as u32;
                let out_a = sa + da * (255 - sa) / 255;
                kf.raw_pixels[di + 3] = out_a as u8;
                if out_a > 0 {
                    for c in 0..3 {
                        let v = float.pixels[si + c] as u32 * 255
                            + kf.raw_pixels[di + c] as u32 * (255 - sa);
                        kf.raw_pixels[di + c] = (v / 255).min(255) as u8;
                    }
                }
            }
        }

        let canvas_after = kf.raw_pixels.clone();
        let (w, h) = (kf.width, kf.height);
        let action = RasterStrokeAction::new(
            float.layer_id, float.time,
            std::sync::Arc::try_unwrap(float.canvas_before).unwrap_or_else(|a| (*a).clone()),
            canvas_after,
            w, h,
        );
        if let Err(e) = shared.action_executor.execute(Box::new(action)) {
            eprintln!("commit_raster_floating_now: {e}");
        }
    }

    /// Allocate the three A/B/C GPU canvases and build a [`crate::raster_tool::RasterWorkspace`]
    /// for a new raster tool operation.
    ///
    /// Called on **mousedown** before any tool-specific code runs.  The returned
    /// [`crate::raster_tool::WorkspaceInitPacket`] must be stored in `self.pending_workspace_init`
    /// so that [`VelloCallback::prepare`] can create the GPU textures on the first frame.
    ///
    /// - If a floating selection is active, the workspace targets it (Float path).
    /// - Otherwise, any lingering float is committed first, then the active raster
    ///   layer's keyframe becomes the workspace source (Layer path).
    ///
    /// Returns `None` when there is no raster target (no active layer, or the active
    /// layer is not a raster layer).
    fn begin_raster_workspace(
        shared: &mut SharedPaneState,
    ) -> Option<(crate::raster_tool::RasterWorkspace, crate::raster_tool::WorkspaceInitPacket)> {
        use crate::raster_tool::{WorkspaceInitPacket, WorkspaceSource, RasterWorkspace};
        use lightningbeam_core::layer::AnyLayer;

        if let Some(ref float) = shared.selection.raster_floating {
            // ── Float-active path ─────────────────────────────────────────
            // Paint onto the floating selection's existing GPU canvas (A).
            // Do NOT commit the float; it remains active.
            let pixels = if float.pixels.is_empty() {
                vec![0u8; (float.width * float.height * 4) as usize]
            } else {
                (*float.pixels).clone()
            };
            let (w, h, x, y) = (float.width, float.height, float.x, float.y);

            let a_id = uuid::Uuid::new_v4();
            let b_id = uuid::Uuid::new_v4();
            let c_id = uuid::Uuid::new_v4();

            let ws = RasterWorkspace {
                a_canvas_id: a_id,
                b_canvas_id: b_id,
                c_canvas_id: c_id,
                width: w,
                height: h,
                x,
                y,
                source: WorkspaceSource::Float,
                before_pixels: pixels.clone(),
            };
            let init = WorkspaceInitPacket {
                a_canvas_id: a_id,
                a_pixels: pixels,
                b_canvas_id: b_id,
                c_canvas_id: c_id,
                width: w,
                height: h,
                source_keyframe: None,
            };
            Some((ws, init))
        } else {
            // ── Layer-active path ─────────────────────────────────────────
            // Commit any lingering float so buffer_before reflects the fully-composited canvas.
            Self::commit_raster_floating_now(shared);

            let layer_id = (*shared.active_layer_id)?;
            let time = *shared.playback_time;

            let (_doc_w, _doc_h) = {
                let doc = shared.action_executor.document();
                (doc.width as u32, doc.height as u32)
            };

            // Don't create a keyframe — explicit "New Keyframe" only. The read below
            // returns None (no workspace) if there's no active keyframe to lift from.

            // Read keyframe id and pixels.
            let (_kf_id, w, h, pixels) = {
                let doc = shared.action_executor.document();
                let AnyLayer::Raster(rl) = doc.get_layer(&layer_id)? else { return None };
                let kf = rl.keyframe_at(time)?;
                let pixels = if kf.raw_pixels.is_empty() {
                    vec![0u8; (kf.width * kf.height * 4) as usize]
                } else {
                    kf.raw_pixels.clone()
                };
                (kf.id, kf.width, kf.height, pixels)
            };

            let a_id = uuid::Uuid::new_v4();
            let b_id = uuid::Uuid::new_v4();
            let c_id = uuid::Uuid::new_v4();

            let ws = RasterWorkspace {
                a_canvas_id: a_id,
                b_canvas_id: b_id,
                c_canvas_id: c_id,
                width: w,
                height: h,
                x: 0,
                y: 0,
                source: WorkspaceSource::Layer {
                    layer_id,
                    time,
                },
                before_pixels: pixels.clone(),
            };
            let init = WorkspaceInitPacket {
                a_canvas_id: a_id,
                a_pixels: pixels,
                b_canvas_id: b_id,
                c_canvas_id: c_id,
                width: w,
                height: h,
                source_keyframe: Some(_kf_id),
            };
            Some((ws, init))
        }
    }

    /// Unified raster stroke handler using the [`crate::raster_tool::RasterTool`] trait.
    ///
    /// Handles all paint-style brush tools (Paint, Pencil, Airbrush, Eraser, etc.).
    /// - **mousedown**: calls `begin_raster_workspace()` + instantiates `BrushRasterTool`.
    /// - **drag**: calls `tool.update()` each frame.
    /// - **mouseup**: calls `tool.finish()`, schedules GPU B-canvas readback if committed.
    fn handle_unified_raster_stroke_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        def: &'static dyn crate::tools::RasterToolDef,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::raster_layer::RasterBlendMode;
        use crate::raster_tool::{BrushRasterTool, RasterTool, WorkspaceSource};

        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        // Only operate on raster layers
        let is_raster = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, lightningbeam_core::layer::AnyLayer::Raster(_)));
        if !is_raster { return; }

        let blend_mode = def.blend_mode();

        // ----------------------------------------------------------------
        // Mouse down: initialise the workspace and start the tool
        // ----------------------------------------------------------------
        let stroke_start = (self.rsp_primary_pressed(ui) && response.hovered()
                            && self.active_raster_tool.is_none())
                        || (self.rsp_clicked(response) && self.active_raster_tool.is_none());
        if stroke_start {
            // Build brush settings from the tool definition.
            let bp = def.brush_params(shared.raster_settings);
            let (mut b, radius, opacity, hardness, spacing) =
                (bp.base_settings, bp.radius, bp.opacity, bp.hardness, bp.spacing);
            b.radius_log      = radius.ln() - b.pressure_radius_gain * 0.5;
            b.hardness        = hardness;
            b.opaque          = opacity;
            b.dabs_per_radius = spacing;
            if matches!(blend_mode, RasterBlendMode::Smudge) {
                b.dabs_per_actual_radius = 0.0;
                b.smudge_radius_log =
                    shared.raster_settings.brush(crate::tools::BrushKind::Smudge).strength;
            }
            if matches!(blend_mode, RasterBlendMode::BlurSharpen) {
                b.dabs_per_actual_radius = 0.0;
            }
            let color = if !def.uses_color() {
                [1.0f32, 1.0, 1.0, 1.0]
            } else {
                let c = if shared.raster_settings.brush(def.brush_kind()).use_fg {
                    *shared.stroke_color
                } else {
                    *shared.fill_color
                };
                let s2l = |v: u8| -> f32 {
                    let f = v as f32 / 255.0;
                    if f <= 0.04045 { f / 12.92 } else { ((f + 0.055) / 1.055).powf(2.4) }
                };
                [s2l(c.r()), s2l(c.g()), s2l(c.b()), c.a() as f32 / 255.0]
            };

            if let Some((ws, init)) = Self::begin_raster_workspace(shared) {
                let mut tool = Box::new(BrushRasterTool::new(color, b, blend_mode));
                self.raster_last_compute_time = ui.input(|i| i.time);
                tool.begin(&ws, world_pos, 0.0, shared.raster_settings);
                self.pending_workspace_init = Some(init);
                *shared.tool_state = ToolState::DrawingRasterStroke { points: vec![] };
                self.active_raster_tool = Some((tool, ws));
            }
        }

        // ----------------------------------------------------------------
        // Per-frame update: fires every frame while stroke is active so
        // time-based brushes (airbrush) accumulate dabs even when stationary.
        // ----------------------------------------------------------------
        if self.active_raster_tool.is_some()
            && matches!(*shared.tool_state, ToolState::DrawingRasterStroke { .. })
            && !stroke_start
        {
            let current_time = ui.input(|i| i.time);
            let dt = (current_time - self.raster_last_compute_time).clamp(0.0, 0.1) as f32;
            self.raster_last_compute_time = current_time;
            if let Some((ref mut tool, ref ws)) = self.active_raster_tool {
                tool.update(ws, world_pos, dt, shared.raster_settings);
            }
        }

        // Keep egui repainting while a stroke is in progress.
        if matches!(*shared.tool_state, ToolState::DrawingRasterStroke { .. }) {
            ui.ctx().request_repaint();
        }

        // ----------------------------------------------------------------
        // Mouse up: finish the tool, trigger readback if needed
        // ----------------------------------------------------------------
        let stroke_end = self.rsp_drag_stopped(response)
            || (self.rsp_any_released(ui)
                && self.active_raster_tool.is_some()
                && matches!(*shared.tool_state, ToolState::DrawingRasterStroke { .. }));
        if stroke_end {
            *shared.tool_state = ToolState::Idle;
            if self.active_raster_tool.is_some() {
                let needs_commit = {
                    let (ref mut tool, ref ws) = self.active_raster_tool.as_mut().unwrap();
                    tool.finish(ws)
                };
                if needs_commit {
                    let ws = &self.active_raster_tool.as_ref().unwrap().1;
                    self.painting_float = matches!(ws.source, WorkspaceSource::Float);
                    let (undo_layer_id, undo_time) = match &ws.source {
                        WorkspaceSource::Layer { layer_id, time, .. } => (*layer_id, *time),
                        WorkspaceSource::Float => (uuid::Uuid::nil(), 0.0),
                    };
                    self.pending_undo_before = Some((
                        undo_layer_id, undo_time, ws.width, ws.height,
                        ws.before_pixels.clone(),
                    ));
                    self.pending_tool_readback_b = Some(ws.b_canvas_id);
                    self.active_tool_awaiting_readback = true;
                    // Keep active_raster_tool alive until render_content() consumes the result.
                } else {
                    // No commit (no dabs were placed); discard immediately.
                    if let Some((_, ws)) = self.active_raster_tool.take() {
                        self.pending_canvas_removals.extend(ws.canvas_ids());
                    }
                }
            }
        }
    }

    fn lift_selection_to_float(shared: &mut SharedPaneState) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::selection::RasterFloatingSelection;

        // Clone the selection before any mutable borrows.
        let Some(sel) = shared.selection.raster_selection.clone() else { return };
        let Some(layer_id) = *shared.active_layer_id else { return };
        let time = *shared.playback_time;

        // Commit any existing float first (clears raster_selection — re-set below).
        Self::commit_raster_floating_now(shared);

        let doc = shared.action_executor.document_mut();
        let Some(AnyLayer::Raster(rl)) = doc.get_layer_mut(&layer_id) else { return };
        let Some(kf) = rl.keyframe_at_mut(time) else { return };

        let canvas_before = kf.raw_pixels.clone();
        let (x0, y0, x1, y1) = sel.bounding_rect();
        let w = (x1 - x0).max(0) as u32;
        let h = (y1 - y0).max(0) as u32;
        if w == 0 || h == 0 { return; }

        let mut float_pixels = vec![0u8; (w * h * 4) as usize];
        if !kf.raw_pixels.is_empty() {
            for row in 0..h {
                let sy = y0 + row as i32;
                if sy < 0 || sy >= kf.height as i32 { continue; }
                for col in 0..w {
                    let sx = x0 + col as i32;
                    if sx < 0 || sx >= kf.width as i32 { continue; }
                    if !sel.contains_pixel(sx, sy) { continue; }
                    let si = ((sy as u32 * kf.width + sx as u32) * 4) as usize;
                    let di = ((row * w + col) * 4) as usize;
                    float_pixels[di..di + 4].copy_from_slice(&kf.raw_pixels[si..si + 4]);
                    kf.raw_pixels[si..si + 4].fill(0);
                }
            }
            // Punching the hole edits raw_pixels but is NOT committed through an
            // action yet — mark dirty so eviction can't drop the un-persisted hole.
            kf.dirty = true;
        }

        // Re-set selection (commit_raster_floating_now cleared it) and create float.
        shared.selection.raster_selection = Some(sel);
        shared.selection.raster_floating = Some(RasterFloatingSelection {
            pixels: std::sync::Arc::new(float_pixels),
            width: w,
            height: h,
            x: x0,
            y: y0,
            layer_id,
            time,
            canvas_before: std::sync::Arc::new(canvas_before),
            canvas_id: uuid::Uuid::new_v4(),
        });
    }

    /// `self.pending_raster_dabs` for dispatch by `VelloCallback::prepare()`.
    ///
    /// The actual pixel rendering happens on the GPU (compute shader).  The CPU
    /// Build the `tool_params: [f32; 4]` for a StrokeRecord.
    /// For clone/healing: [offset_x, offset_y, 0, 0] (computed from clone_stroke_offset).
    /// For all other tools: delegates to def.tool_params().
    fn make_tool_params(
        &self,
        def: &dyn crate::tools::RasterToolDef,
        shared: &SharedPaneState,
    ) -> [f32; 4] {
        use lightningbeam_core::raster_layer::RasterBlendMode;
        match def.blend_mode() {
            RasterBlendMode::CloneStamp | RasterBlendMode::Healing => {
                if let Some((ox, oy)) = self.clone_stroke_offset {
                    [ox, oy, 0.0, 0.0]
                } else {
                    [0.0; 4]
                }
            }
            _ => def.tool_params(shared.raster_settings),
        }
    }

    /// only does dab placement arithmetic (cheap).  On stroke end a readback is
    /// requested so the undo system can capture the final pixel state.
    fn handle_raster_stroke_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        def: &'static dyn crate::tools::RasterToolDef,
        shared: &mut SharedPaneState,
    ) {
        let blend_mode = def.blend_mode();
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::raster_layer::StrokePoint;
        use lightningbeam_core::brush_engine::{BrushEngine, StrokeState};
        use lightningbeam_core::raster_layer::StrokeRecord;

        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        // Only operate on raster layers
        let is_raster = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Raster(_)));
        if !is_raster { return; }

        let brush = {
            // Delegate brush parameter extraction to the tool definition.
            let bp = def.brush_params(shared.raster_settings);
            let (base_settings, radius, opacity, hardness, spacing) =
                (bp.base_settings, bp.radius, bp.opacity, bp.hardness, bp.spacing);
            let mut b = base_settings;
            // Compensate for pressure_radius_gain so that the UI-chosen radius is the
            // actual rendered radius at our fixed mouse pressure of 1.0.
            // radius_at_pressure(1.0) = exp(radius_log + gain × 0.5)
            // → radius_log = ln(radius) - gain × 0.5
            b.radius_log      = radius.ln() - b.pressure_radius_gain * 0.5;
            b.hardness        = hardness;
            b.opaque          = opacity;
            b.dabs_per_radius = spacing;
            if matches!(blend_mode, lightningbeam_core::raster_layer::RasterBlendMode::Smudge) {
                // Zero dabs_per_actual_radius so the spacing slider is the sole density control.
                b.dabs_per_actual_radius = 0.0;
                // strength controls how far behind the stroke to sample (smudge_dist multiplier).
                // smudge_dist = radius * exp(smudge_radius_log), so log(strength) gives the ratio.
                b.smudge_radius_log =
                    shared.raster_settings.brush(crate::tools::BrushKind::Smudge).strength;
            }
            if matches!(blend_mode, lightningbeam_core::raster_layer::RasterBlendMode::BlurSharpen) {
                // Zero dabs_per_actual_radius so the spacing slider is the sole density control.
                b.dabs_per_actual_radius = 0.0;
            }
            b
        };

        let color = if !def.uses_color() {
            [1.0f32, 1.0, 1.0, 1.0]
        } else {
            let c = if shared.raster_settings.brush(def.brush_kind()).use_fg {
                *shared.stroke_color
            } else {
                *shared.fill_color
            };
            let s2l = |v: u8| -> f32 {
                let f = v as f32 / 255.0;
                if f <= 0.04045 { f / 12.92 } else { ((f + 0.055) / 1.055).powf(2.4) }
            };
            [s2l(c.r()), s2l(c.g()), s2l(c.b()), c.a() as f32 / 255.0]
        };

        // ----------------------------------------------------------------
        // Mouse down: capture buffer_before, start stroke, compute first dab
        // ----------------------------------------------------------------
        // Use primary_pressed (fires immediately on mouse-down) so the first dab
        // appears before any drag movement.  Guard against re-triggering if a stroke
        // is already in progress.
        // rsp_clicked fires on the release frame of a quick click; the first condition
        // already handles the press frame with is_none() guard.  The clicked guard is
        // only needed when no stroke is active (avoids re-starting mid-stroke).
        let stroke_start = (self.rsp_primary_pressed(ui) && response.hovered()
                            && self.raster_stroke_state.is_none())
                        || (self.rsp_clicked(response) && self.raster_stroke_state.is_none());
        if stroke_start {
            // Clone stamp / healing brush: compute and store the source offset (source - drag_start).
            // This is constant for the entire stroke and used in every StrokeRecord below.
            if matches!(blend_mode, lightningbeam_core::raster_layer::RasterBlendMode::CloneStamp
                                  | lightningbeam_core::raster_layer::RasterBlendMode::Healing) {
                self.clone_stroke_offset = shared.raster_settings.clone_source.map(|s| (
                    s.x - world_pos.x, s.y - world_pos.y,
                ));
            } else {
                self.clone_stroke_offset = None;
            }

            // Determine if we are painting into the float (B) or the layer (A).
            let painting_float = shared.selection.raster_floating.is_some();
            self.painting_float = painting_float;
            self.stroke_clip_selection = shared.selection.raster_selection.clone();

            if painting_float {
                // ---- Paint onto float buffer B ----
                // Do NOT commit the float. Use the float's own GPU canvas.
                let (canvas_id, float_x, float_y, canvas_width, canvas_height,
                     buffer_before, layer_id, time) = {
                    let float = shared.selection.raster_floating.as_ref().unwrap();
                    let buf = (*float.pixels).clone();
                    (float.canvas_id, float.x, float.y, float.width, float.height,
                     buf, float.layer_id, float.time)
                };

                // Compute first dab (same arithmetic as the layer case).
                let mut stroke_state = StrokeState::new();
                // Convert to float-local space: dabs must be in canvas pixel coords.
                let (tilt_x, tilt_y) = crate::tablet::current_tilt();
                let first_pt = StrokePoint {
                    x: world_pos.x - float_x as f32,
                    y: world_pos.y - float_y as f32,
                    pressure: crate::tablet::current_pressure(),
                    tilt_x, tilt_y,
                    timestamp: 0.0,
                };
                let single = StrokeRecord {
                    brush_settings: brush.clone(),
                    color,
                    blend_mode,
                    tool_params: self.make_tool_params(def, shared),
                    points: vec![first_pt.clone()],
                };
                let (dabs, dab_bbox) = BrushEngine::compute_dabs(&single, &mut stroke_state, 0.0);
                self.raster_last_compute_time = ui.input(|i| i.time);

                self.painting_canvas = Some((layer_id, canvas_id));
                self.pending_undo_before = Some((
                    layer_id,
                    time,
                    canvas_width,
                    canvas_height,
                    buffer_before,
                ));
                self.pending_raster_dabs = Some(PendingRasterDabs {
                    keyframe_id: canvas_id,
                    canvas_width,
                    canvas_height,
                    initial_pixels: None,  // canvas already initialized via lazy GPU init
                    dabs,
                    dab_bbox,
                    wants_final_readback: false,
                });
                self.raster_stroke_state = Some((
                    layer_id,
                    time,
                    stroke_state,
                    Vec::new(),
                ));
                self.raster_last_point = Some(first_pt);
                *shared.tool_state = ToolState::DrawingRasterStroke { points: vec![] };

            } else {
                // ---- Paint onto layer canvas A (existing behavior) ----
                // Commit any floating selection synchronously so buffer_before and
                // the GPU canvas initial upload see the fully-composited canvas.
                Self::commit_raster_floating_now(shared);

                let (doc_width, doc_height) = {
                    let doc = shared.action_executor.document();
                    (doc.width as u32, doc.height as u32)
                };

                // Paint into the ACTIVE keyframe (the one at-or-before the playhead) —
                // do NOT create one. Keyframes are made explicitly via "New Keyframe"
                // (a new layer already seeds one). If none exists at-or-before the
                // playhead, there's nothing to paint into; bail.
                let _ = (doc_width, doc_height);
                let (keyframe_id, kf_time, canvas_width, canvas_height, buffer_before, initial_pixels) = {
                    let doc = shared.action_executor.document();
                    if let Some(AnyLayer::Raster(rl)) = doc.get_layer(&active_layer_id) {
                        if let Some(kf) = rl.keyframe_at(*shared.playback_time) {
                            let raw = kf.raw_pixels.clone();
                            let init = if raw.is_empty() {
                                vec![0u8; (kf.width * kf.height * 4) as usize]
                            } else {
                                raw.clone()
                            };
                            (kf.id, kf.time, kf.width, kf.height, raw, init)
                        } else {
                            return; // no keyframe at/before the playhead — nothing to paint
                        }
                    } else {
                        return;
                    }
                };

                // Compute the first dab (single-point tap)
                let mut stroke_state = StrokeState::new();

                let (tilt_x, tilt_y) = crate::tablet::current_tilt();
                let first_pt = StrokePoint {
                    x: world_pos.x, y: world_pos.y,
                    pressure: crate::tablet::current_pressure(),
                    tilt_x, tilt_y,
                    timestamp: 0.0,
                };
                let single = StrokeRecord {
                    brush_settings: brush.clone(),
                    color,
                    blend_mode,
                    tool_params: self.make_tool_params(def, shared),
                    points: vec![first_pt.clone()],
                };
                let (dabs, dab_bbox) = BrushEngine::compute_dabs(&single, &mut stroke_state, 0.0);
                self.raster_last_compute_time = ui.input(|i| i.time);

                // Layer strokes apply selection masking at readback time via stroke_clip_selection.

                self.painting_canvas = Some((active_layer_id, keyframe_id));
                self.pending_undo_before = Some((
                    active_layer_id,
                    kf_time,
                    canvas_width,
                    canvas_height,
                    buffer_before,
                ));
                self.pending_raster_dabs = Some(PendingRasterDabs {
                    keyframe_id,
                    canvas_width,
                    canvas_height,
                    initial_pixels: Some(initial_pixels),
                    dabs,
                    dab_bbox,
                    wants_final_readback: false,
                });
                self.raster_stroke_state = Some((
                    active_layer_id,
                    kf_time,
                    stroke_state,
                    Vec::new(), // buffer_before now lives in pending_undo_before
                ));
                self.raster_last_point = Some(first_pt);
                *shared.tool_state = ToolState::DrawingRasterStroke { points: vec![] };
            }
        }

        // ----------------------------------------------------------------
        // Mouse drag: compute dabs for this segment
        // ----------------------------------------------------------------
        if self.rsp_dragged(response) {
            let tool_params = self.make_tool_params(def, shared);
            if let Some((layer_id, time, ref mut stroke_state, _)) = self.raster_stroke_state {
                if let Some(prev_pt) = self.raster_last_point.take() {
                    // Get canvas info and float offset now (used for both distance check
                    // and dab dispatch).  prev_pt is already in canvas-local space.
                    let canvas_info = if self.painting_float {
                        shared.selection.raster_floating.as_ref().map(|f| {
                            (f.canvas_id, f.width, f.height, f.x as f32, f.y as f32)
                        })
                    } else {
                        let doc = shared.action_executor.document();
                        if let Some(AnyLayer::Raster(rl)) = doc.get_layer(&layer_id) {
                            if let Some(kf) = rl.keyframe_at(time) {
                                Some((kf.id, kf.width, kf.height, 0.0f32, 0.0f32))
                            } else { None }
                        } else { None }
                    };

                    let Some((canvas_id, cw, ch, cx, cy)) = canvas_info else {
                        self.raster_last_point = Some(prev_pt);
                        return;
                    };

                    // Convert current world position to canvas-local space.
                    let (tilt_x, tilt_y) = crate::tablet::current_tilt();
                    let curr_local = StrokePoint {
                        x: world_pos.x - cx, y: world_pos.y - cy,
                        pressure: crate::tablet::current_pressure(),
                        tilt_x, tilt_y,
                        timestamp: 0.0,
                    };

                    const MIN_DIST_SQ: f32 = 1.5 * 1.5;
                    let dx = curr_local.x - prev_pt.x;
                    let dy = curr_local.y - prev_pt.y;
                    let moved_pt = if dx * dx + dy * dy >= MIN_DIST_SQ {
                        curr_local.clone()
                    } else {
                        prev_pt.clone()
                    };

                    if dx * dx + dy * dy >= MIN_DIST_SQ {
                        let seg = StrokeRecord {
                            brush_settings: brush.clone(),
                            color,
                            blend_mode,
                            tool_params,
                            points: vec![prev_pt, curr_local],
                        };
                        let current_time = ui.input(|i| i.time);
                        let dt = (current_time - self.raster_last_compute_time).clamp(0.0, 0.1) as f32;
                        self.raster_last_compute_time = current_time;
                        let (dabs, dab_bbox) = BrushEngine::compute_dabs(&seg, stroke_state, dt);
                        self.pending_raster_dabs = Some(PendingRasterDabs {
                            keyframe_id: canvas_id,
                            canvas_width: cw,
                            canvas_height: ch,
                            initial_pixels: None,
                            dabs,
                            dab_bbox,
                            wants_final_readback: false,
                        });
                    }

                    self.raster_last_point = Some(moved_pt);
                }
            }
        }

        // ----------------------------------------------------------------
        // Stationary time-based dabs: when the mouse hasn't moved this frame,
        // still pass dt to the engine so time-based brushes (airbrush, etc.)
        // can accumulate and fire at the cursor position.
        // ----------------------------------------------------------------
        if self.pending_raster_dabs.is_none()
            && matches!(*shared.tool_state, ToolState::DrawingRasterStroke { .. })
        {
            let current_time = ui.input(|i| i.time);
            if self.raster_last_compute_time > 0.0 {
                let dt = (current_time - self.raster_last_compute_time).clamp(0.0, 0.1) as f32;
                self.raster_last_compute_time = current_time;
                let tool_params = self.make_tool_params(def, shared);

                if let Some((layer_id, time, ref mut stroke_state, _)) = self.raster_stroke_state {
                    let canvas_info = if self.painting_float {
                        shared.selection.raster_floating.as_ref().map(|f| {
                            (f.canvas_id, f.width, f.height, f.x as f32, f.y as f32)
                        })
                    } else {
                        let doc = shared.action_executor.document();
                        if let Some(AnyLayer::Raster(rl)) = doc.get_layer(&layer_id) {
                            if let Some(kf) = rl.keyframe_at(time) {
                                Some((kf.id, kf.width, kf.height, 0.0f32, 0.0f32))
                            } else { None }
                        } else { None }
                    };

                    if let Some((canvas_id, cw, ch, cx, cy)) = canvas_info {
                        let (tilt_x, tilt_y) = crate::tablet::current_tilt();
                        let pt = StrokePoint {
                            x: world_pos.x - cx,
                            y: world_pos.y - cy,
                            pressure: crate::tablet::current_pressure(),
                            tilt_x, tilt_y,
                            timestamp: 0.0,
                        };
                        let single = StrokeRecord {
                            brush_settings: brush.clone(),
                            color,
                            blend_mode,
                            tool_params,
                            points: vec![pt],
                        };
                        let (dabs, dab_bbox) = BrushEngine::compute_dabs(&single, stroke_state, dt);
                        if !dabs.is_empty() {
                            self.pending_raster_dabs = Some(PendingRasterDabs {
                                keyframe_id: canvas_id,
                                canvas_width: cw,
                                canvas_height: ch,
                                initial_pixels: None,
                                dabs,
                                dab_bbox,
                                wants_final_readback: false,
                            });
                        }
                    }
                }
            }
        }

        // Reset compute-time tracker when stroke ends so next stroke starts fresh.
        if !matches!(*shared.tool_state, ToolState::DrawingRasterStroke { .. }) {
            self.raster_last_compute_time = 0.0;
        }

        // Keep egui repainting while a stroke is active so that:
        //   1. Time-based dabs (dabs_per_second) fire at the correct rate even when the
        //      mouse is held stationary (no move events → no automatic egui repaint).
        //   2. The post-stroke Vello update (consuming the readback result) happens on
        //      the very next frame rather than waiting for the next user input event.
        if matches!(*shared.tool_state, ToolState::DrawingRasterStroke { .. }) {
            ui.ctx().request_repaint();
        }

        // ----------------------------------------------------------------
        // Mouse up: request a full-canvas readback for the undo snapshot
        // ----------------------------------------------------------------
        if self.rsp_drag_stopped(response)
            || (self.rsp_any_released(ui) && matches!(*shared.tool_state, ToolState::DrawingRasterStroke { .. }))
        {
            self.raster_stroke_state = None;
            self.raster_last_point = None;
            *shared.tool_state = ToolState::Idle;

            // Mark the pending dabs (if any this frame) for final readback.
            // If there are no pending dabs this frame, create a "readback only" entry.
            if let Some(ref mut pending) = self.pending_raster_dabs {
                pending.wants_final_readback = true;
            } else if let Some((ub_layer, ub_time, ub_cw, ub_ch, _)) =
                    self.pending_undo_before.as_ref()
            {
                let (ub_layer, ub_time, ub_cw, ub_ch) = (*ub_layer, *ub_time, *ub_cw, *ub_ch);
                // Get canvas_id for the canvas texture lookup.
                // When painting into the float, use float.canvas_id; otherwise the keyframe id.
                let kf_id = if self.painting_float {
                    self.painting_canvas.map(|(_, cid)| cid)
                } else {
                    shared.action_executor.document()
                        .get_layer(&ub_layer)
                        .and_then(|l| if let AnyLayer::Raster(rl) = l {
                            rl.keyframe_at(ub_time).map(|kf| kf.id)
                        } else { None })
                };
                if let Some(kf_id) = kf_id {
                    self.pending_raster_dabs = Some(PendingRasterDabs {
                        keyframe_id: kf_id,
                        canvas_width: ub_cw,
                        canvas_height: ub_ch,
                        initial_pixels: None,
                        dabs: Vec::new(),
                        dab_bbox: (i32::MAX, i32::MAX, i32::MIN, i32::MIN),
                        wants_final_readback: true,
                    });
                }
            }
        }
    }

    /// Rectangular marquee selection tool for raster layers.
    /// Snapshot the active raster keyframe pixels, pass them to `draw_fn` to
    /// modify the buffer, then apply the result as an undoable `RasterFillAction`.
    ///
    /// Returns `false` if the layer or keyframe is not available.
    fn apply_raster_pixel_edit<F>(
        shared: &mut SharedPaneState,
        layer_id: uuid::Uuid,
        description: &'static str,
        draw_fn: F,
    ) -> bool
    where
        F: FnOnce(&mut [u8], u32, u32),
    {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::actions::RasterFillAction;

        let time = *shared.playback_time;
        // Canvas dimensions (to create keyframe if needed).
        let (_doc_w, _doc_h) = {
            let doc = shared.action_executor.document();
            (doc.width as u32, doc.height as u32)
        };
        // Ensure a keyframe exists at the current time.
        // Don't create a keyframe — keyframes are made explicitly via "New Keyframe".
        // The snapshot below edits the active keyframe and bails if none exists.
        // Snapshot the pixel buffer before drawing.
        let (buffer_before, w, h) = {
            let doc = shared.action_executor.document();
            match doc.get_layer(&layer_id) {
                Some(AnyLayer::Raster(rl)) => match rl.keyframe_at(time) {
                    Some(kf) => {
                        let expected = (kf.width * kf.height * 4) as usize;
                        let buf = if kf.raw_pixels.len() == expected {
                            kf.raw_pixels.clone()
                        } else {
                            vec![0u8; expected]
                        };
                        (buf, kf.width, kf.height)
                    }
                    None => return false,
                },
                _ => return false,
            }
        };
        let mut buffer_after = buffer_before.clone();
        draw_fn(&mut buffer_after, w, h);
        let action = RasterFillAction::new(layer_id, time, buffer_before, buffer_after, w, h)
            .with_description(description);
        let _ = shared.action_executor.execute(Box::new(action));
        true
    }

    /// Build a per-pixel boolean mask for an ellipse inscribed in the given
    /// axis-aligned bounding box. Used by the elliptical marquee mode.
    fn make_ellipse_mask(x0: i32, y0: i32, x1: i32, y1: i32) -> lightningbeam_core::selection::RasterSelection {
        use lightningbeam_core::selection::RasterSelection;
        let w = (x1 - x0) as u32;
        let h = (y1 - y0) as u32;
        if w == 0 || h == 0 {
            return RasterSelection::Mask { data: vec![], width: 0, height: 0, origin_x: x0, origin_y: y0 };
        }
        // Center in local pixel space. Add 0.5 to radii so the ellipse
        // touches every edge pixel without cutting them off.
        let cx = (w as f32 - 1.0) / 2.0;
        let cy = (h as f32 - 1.0) / 2.0;
        let rx = cx + 0.5;
        let ry = cy + 0.5;
        let mut data = vec![false; (w * h) as usize];
        for row in 0..h {
            for col in 0..w {
                let dx = (col as f32 - cx) / rx;
                let dy = (row as f32 - cy) / ry;
                data[(row * w + col) as usize] = dx * dx + dy * dy <= 1.0;
            }
        }
        RasterSelection::Mask { data, width: w, height: h, origin_x: x0, origin_y: y0 }
    }

    fn handle_raster_select_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::selection::RasterSelection;
        use lightningbeam_core::tool::ToolState;
        use crate::tools::SelectionShape;

        let Some(layer_id) = *shared.active_layer_id else { return };
        let doc = shared.action_executor.document();
        let Some(kf) = doc.get_layer(&layer_id).and_then(|l| {
            if let AnyLayer::Raster(rl) = l { rl.keyframe_at(*shared.playback_time) } else { None }
        }) else { return };
        let (canvas_w, canvas_h) = (kf.width as i32, kf.height as i32);
        let ellipse = shared.raster_settings.select_shape == SelectionShape::Ellipse;

        if self.rsp_drag_started(response) {
            let (px, py) = (world_pos.x as i32, world_pos.y as i32);
            let inside = shared.selection.raster_selection
                .as_ref()
                .map_or(false, |sel| sel.contains_pixel(px, py));

            if inside {
                // Drag inside the selection — move it (and any floating pixels).
                // As a safety net, lift the selection if no float exists yet.
                if shared.selection.raster_floating.is_none() {
                    Self::lift_selection_to_float(shared);
                }
                *shared.tool_state = ToolState::MovingRasterSelection { last: (px, py) };
            } else {
                // Drag outside — start a new marquee (commit any floating first).
                Self::commit_raster_floating_now(shared);
                *shared.tool_state = ToolState::DrawingRasterMarquee {
                    start: (px, py),
                    current: (px, py),
                };
            }
        }

        if self.rsp_dragged(response) {
            let (px, py) = (world_pos.x as i32, world_pos.y as i32);
            match *shared.tool_state {
                ToolState::DrawingRasterMarquee { start, ref mut current } => {
                    *current = (px, py);
                    let (x0, x1) = (start.0.min(px).max(0), start.0.max(px).min(canvas_w));
                    let (y0, y1) = (start.1.min(py).max(0), start.1.max(py).min(canvas_h));
                    shared.selection.raster_selection = Some(if ellipse {
                        Self::make_ellipse_mask(x0, y0, x1, y1)
                    } else {
                        RasterSelection::Rect(x0, y0, x1, y1)
                    });
                }
                ToolState::MovingRasterSelection { ref mut last } => {
                    let (dx, dy) = (px - last.0, py - last.1);
                    *last = (px, py);
                    // Shift the marquee.
                    if let Some(ref mut sel) = shared.selection.raster_selection {
                        *sel = match sel {
                            RasterSelection::Rect(x0, y0, x1, y1) =>
                                RasterSelection::Rect(*x0 + dx, *y0 + dy, *x1 + dx, *y1 + dy),
                            RasterSelection::Lasso(pts) =>
                                RasterSelection::Lasso(pts.iter().map(|(x, y)| (x + dx, y + dy)).collect()),
                            RasterSelection::Mask { data, width, height, origin_x, origin_y } =>
                                RasterSelection::Mask {
                                    data: std::mem::take(data),
                                    width: *width, height: *height,
                                    origin_x: *origin_x + dx,
                                    origin_y: *origin_y + dy,
                                },
                        };
                    }
                    // Shift floating pixels if any.
                    if let Some(ref mut float) = shared.selection.raster_floating {
                        float.x += dx;
                        float.y += dy;
                    }
                }
                _ => {}
            }
        }

        if self.rsp_drag_stopped(response) {
            match *shared.tool_state {
                ToolState::DrawingRasterMarquee { start, current } => {
                    let (x0, x1) = (start.0.min(current.0).max(0), start.0.max(current.0).min(canvas_w));
                    let (y0, y1) = (start.1.min(current.1).max(0), start.1.max(current.1).min(canvas_h));
                    if x1 > x0 && y1 > y0 {
                        shared.selection.raster_selection = Some(if ellipse {
                            Self::make_ellipse_mask(x0, y0, x1, y1)
                        } else {
                            RasterSelection::Rect(x0, y0, x1, y1)
                        });
                        Self::lift_selection_to_float(shared);
                    } else {
                        shared.selection.raster_selection = None;
                    }
                }
                ToolState::MovingRasterSelection { .. } => {}
                _ => {}
            }
            *shared.tool_state = ToolState::Idle;
        }

        if self.rsp_clicked(response) {
            // A click with no drag: if outside the selection, commit any float and
            // clear; if inside, do nothing (preserves the selection).
            let (px, py) = (world_pos.x as i32, world_pos.y as i32);
            let inside = shared.selection.raster_selection
                .as_ref()
                .map_or(false, |sel| sel.contains_pixel(px, py));
            if !inside {
                Self::commit_raster_floating_now(shared);
                shared.selection.raster_selection = None;
            }
            *shared.tool_state = ToolState::Idle;
        }

        let _ = (ui, canvas_h);
    }

    /// Freehand lasso selection tool for raster layers.
    fn handle_raster_lasso_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::selection::RasterSelection;
        use lightningbeam_core::tool::ToolState;

        let Some(layer_id) = *shared.active_layer_id else { return };
        if !shared.action_executor.document()
            .get_layer(&layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Raster(_)))
        { return; }

        if self.rsp_drag_started(response) {
            Self::commit_raster_floating_now(shared);
            let pt = (world_pos.x as i32, world_pos.y as i32);
            *shared.tool_state = ToolState::DrawingRasterLasso { points: vec![pt] };
        }

        if self.rsp_dragged(response) {
            if let ToolState::DrawingRasterLasso { ref mut points } = *shared.tool_state {
                let pt = (world_pos.x as i32, world_pos.y as i32);
                if let Some(&last) = points.last() {
                    let (dx, dy) = (pt.0 - last.0, pt.1 - last.1);
                    if dx * dx + dy * dy >= 9 {
                        points.push(pt);
                    }
                }
                if points.len() >= 2 {
                    shared.selection.raster_selection = Some(RasterSelection::Lasso(points.clone()));
                }
            }
        }

        if self.rsp_drag_stopped(response) {
            if let ToolState::DrawingRasterLasso { ref points } = *shared.tool_state {
                if points.len() >= 3 {
                    shared.selection.raster_selection = Some(RasterSelection::Lasso(points.clone()));
                    Self::lift_selection_to_float(shared);
                } else {
                    shared.selection.raster_selection = None;
                }
            }
            *shared.tool_state = ToolState::Idle;
        }

        if self.rsp_clicked(response) {
            shared.selection.raster_selection = None;
            *shared.tool_state = ToolState::Idle;
        }

        let _ = ui;
    }

    /// Animated "marching ants" dashed outline along a closed screen-space polygon.
    /// `phase` advances over time to animate the dashes.
    fn draw_marching_ants(painter: &egui::Painter, pts: &[egui::Pos2], phase: f32) {
        if pts.len() < 2 { return; }
        let n = pts.len();
        let mut d = phase.rem_euclid(8.0); // 4px on, 4px off
        for i in 0..n {
            let (a, b) = (pts[i], pts[(i + 1) % n]);
            let seg = a.distance(b);
            if seg < 0.5 { continue; }
            let dir = (b - a) / seg;
            let mut t = 0.0f32;
            while t < seg {
                let rem = if d < 4.0 { 4.0 - d } else { 8.0 - d };
                let dl = rem.min(seg - t);
                if d < 4.0 {
                    let p0 = a + dir * t;
                    let p1 = a + dir * (t + dl);
                    painter.line_segment([p0, p1], egui::Stroke::new(2.5, egui::Color32::WHITE));
                    painter.line_segment([p0, p1], egui::Stroke::new(1.5, egui::Color32::BLACK));
                }
                d = (d + dl).rem_euclid(8.0);
                t += dl;
            }
        }
    }

    /// Draw marching ants around a canvas-space rect converted to screen space.
    fn draw_marching_ants_rect(
        painter: &egui::Painter,
        rect_min: egui::Pos2,
        x0: i32, y0: i32, x1: i32, y1: i32,
        zoom: f32, pan: egui::Vec2, phase: f32,
    ) {
        let s = |cx: i32, cy: i32| egui::pos2(
            rect_min.x + pan.x + cx as f32 * zoom,
            rect_min.y + pan.y + cy as f32 * zoom,
        );
        Self::draw_marching_ants(painter, &[s(x0,y0), s(x1,y0), s(x1,y1), s(x0,y1)], phase);
    }

    /// Draw marching ants around a canvas-space lasso polygon.
    fn draw_marching_ants_lasso(
        painter: &egui::Painter,
        rect_min: egui::Pos2,
        pts: &[(i32, i32)],
        zoom: f32, pan: egui::Vec2, phase: f32,
    ) {
        let screen: Vec<egui::Pos2> = pts.iter().map(|&(cx, cy)| egui::pos2(
            rect_min.x + pan.x + cx as f32 * zoom,
            rect_min.y + pan.y + cy as f32 * zoom,
        )).collect();
        Self::draw_marching_ants(painter, &screen, phase);
    }

    fn handle_paint_bucket_tool(
        &mut self,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;

        let active_layer_id = match shared.active_layer_id {
            Some(id) => *id,
            None => return,
        };

        if !self.rsp_clicked(response) { return; }

        let is_raster = shared.action_executor.document()
            .get_layer(&active_layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Raster(_)));

        if is_raster {
            self.handle_raster_paint_bucket(world_pos, active_layer_id, shared);
        } else {
            use lightningbeam_core::shape::ShapeColor;
            use lightningbeam_core::actions::PaintBucketAction;
            use vello::kurbo::Point;
            let click_point = Point::new(world_pos.x as f64, world_pos.y as f64);
            let fill_color = ShapeColor::from_egui(bucket_color(shared));
            let action = PaintBucketAction::new(
                active_layer_id,
                *shared.playback_time,
                click_point,
                fill_color,
            );
            let _ = shared.action_executor.execute(Box::new(action));
        }
    }

    fn handle_raster_paint_bucket(
        &mut self,
        world_pos: egui::Vec2,
        layer_id: uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::actions::RasterFillAction;
        use lightningbeam_core::flood_fill::{raster_flood_fill, FillThresholdMode};
        use crate::tools::FillThresholdMode as EditorMode;

        let time = *shared.playback_time;

        // Ensure a keyframe exists at the current time.
        let (_doc_w, _doc_h) = {
            let doc = shared.action_executor.document();
            (doc.width as u32, doc.height as u32)
        };
        // Don't create a keyframe — keyframes are made explicitly via "New Keyframe".
        // The snapshot below edits the active keyframe and bails if none exists.

        // Snapshot current pixels.
        let (buffer_before, width, height) = {
            let doc = shared.action_executor.document();
            if let Some(AnyLayer::Raster(rl)) = doc.get_layer(&layer_id) {
                if let Some(kf) = rl.keyframe_at(time) {
                    let expected = (kf.width * kf.height * 4) as usize;
                    let buf = if kf.raw_pixels.len() == expected {
                        kf.raw_pixels.clone()
                    } else {
                        vec![0u8; expected]
                    };
                    (buf, kf.width, kf.height)
                } else { return; }
            } else { return; }
        };

        let seed_x = world_pos.x as i32;
        let seed_y = world_pos.y as i32;
        if seed_x < 0 || seed_y < 0 || seed_x >= width as i32 || seed_y >= height as i32 {
            return;
        }

        let fill_egui = bucket_color(shared);
        let fill_color = [fill_egui.r(), fill_egui.g(), fill_egui.b(), fill_egui.a()];
        let threshold  = shared.raster_settings.fill_threshold;
        let softness   = shared.raster_settings.fill_softness;
        let core_mode  = match shared.raster_settings.fill_threshold_mode {
            EditorMode::Absolute => FillThresholdMode::Absolute,
            EditorMode::Relative => FillThresholdMode::Relative,
        };

        let mut buffer_after = buffer_before.clone();
        raster_flood_fill(
            &mut buffer_after,
            width, height,
            seed_x, seed_y,
            fill_color,
            threshold, softness,
            core_mode,
            true, // paint bucket always fills contiguous region
            shared.selection.raster_selection.as_ref(),
        );

        let action = RasterFillAction::new(layer_id, time, buffer_before, buffer_after, width, height);
        let _ = shared.action_executor.execute(Box::new(action));
    }

    fn handle_magic_wand_tool(
        &mut self,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::flood_fill::{raster_fill_mask, FillThresholdMode};
        use lightningbeam_core::selection::RasterSelection;
        use crate::tools::FillThresholdMode as EditorMode;

        if !self.rsp_clicked(response) { return; }

        let Some(layer_id) = *shared.active_layer_id else { return };

        let is_raster = shared.action_executor.document()
            .get_layer(&layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Raster(_)));
        if !is_raster { return; }

        let time = *shared.playback_time;

        // Ensure keyframe exists.
        let (_doc_w, _doc_h) = {
            let doc = shared.action_executor.document();
            (doc.width as u32, doc.height as u32)
        };
        // Don't create a keyframe — keyframes are made explicitly via "New Keyframe".
        // The snapshot below edits the active keyframe and bails if none exists.

        let (pixels, width, height) = {
            let doc = shared.action_executor.document();
            if let Some(AnyLayer::Raster(rl)) = doc.get_layer(&layer_id) {
                if let Some(kf) = rl.keyframe_at(time) {
                    let expected = (kf.width * kf.height * 4) as usize;
                    let buf = if kf.raw_pixels.len() == expected {
                        kf.raw_pixels.clone()
                    } else {
                        vec![0u8; expected]
                    };
                    (buf, kf.width, kf.height)
                } else { return; }
            } else { return; }
        };

        let seed_x = world_pos.x as i32;
        let seed_y = world_pos.y as i32;
        if seed_x < 0 || seed_y < 0 || seed_x >= width as i32 || seed_y >= height as i32 {
            return;
        }

        let threshold  = shared.raster_settings.wand_threshold;
        let contiguous = shared.raster_settings.wand_contiguous;
        let core_mode  = match shared.raster_settings.wand_mode {
            EditorMode::Absolute => FillThresholdMode::Absolute,
            EditorMode::Relative => FillThresholdMode::Relative,
        };

        // Use existing raster_selection as clip if present (so the wand only
        // selects inside the current selection — Shift/Intersect not yet supported).
        let dist_map = raster_fill_mask(
            &pixels, width, height,
            seed_x, seed_y,
            threshold, core_mode, contiguous,
            None, // ignore existing selection for wand — it defines a new one
        );

        let data: Vec<bool> = dist_map.iter().map(|d| d.is_some()).collect();

        shared.selection.raster_selection = Some(RasterSelection::Mask {
            data,
            width,
            height,
            origin_x: 0,
            origin_y: 0,
        });
        Self::lift_selection_to_float(shared);
    }

    fn handle_quick_select_tool(
        &mut self,
        _ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::selection::RasterSelection;

        let Some(layer_id) = *shared.active_layer_id else { return };

        let is_raster = shared.action_executor.document()
            .get_layer(&layer_id)
            .map_or(false, |l| matches!(l, AnyLayer::Raster(_)));
        if !is_raster { return; }

        let time = *shared.playback_time;
        let radius = shared.raster_settings.quick_select_radius;
        let threshold = shared.raster_settings.wand_threshold;

        if self.rsp_drag_started(response) {
            // Commit any existing float selection before starting a new one.
            Self::commit_raster_floating_now(shared);

            // Ensure the keyframe exists.
            let (_doc_w, _doc_h) = {
                let doc = shared.action_executor.document();
                (doc.width as u32, doc.height as u32)
            };
            // Don't create a keyframe — explicit "New Keyframe" only; bail below if none.

            // Snapshot canvas pixels.
            let (pixels, width, height) = {
                let doc = shared.action_executor.document();
                if let Some(AnyLayer::Raster(rl)) = doc.get_layer(&layer_id) {
                    if let Some(kf) = rl.keyframe_at(time) {
                        let expected = (kf.width * kf.height * 4) as usize;
                        let buf = if kf.raw_pixels.len() == expected {
                            kf.raw_pixels.clone()
                        } else {
                            vec![0u8; expected]
                        };
                        (buf, kf.width, kf.height)
                    } else { return; }
                } else { return; }
            };

            let seed_x = world_pos.x as i32;
            let seed_y = world_pos.y as i32;
            let mask = vec![false; (width * height) as usize];

            let mut qs = QuickSelectState {
                mask,
                pixels,
                width,
                height,
                last_pos: (seed_x - (radius as i32 * 2), seed_y), // force first fill
            };

            // Run the initial fill at the starting position.
            let mode = match shared.raster_settings.wand_mode {
                crate::tools::FillThresholdMode::Absolute =>
                    lightningbeam_core::flood_fill::FillThresholdMode::Absolute,
                crate::tools::FillThresholdMode::Relative =>
                    lightningbeam_core::flood_fill::FillThresholdMode::Relative,
            };
            Self::quick_select_fill_point(&mut qs, seed_x, seed_y, threshold, mode, radius);

            shared.selection.raster_selection = Some(RasterSelection::Mask {
                data: qs.mask.clone(),
                width: qs.width,
                height: qs.height,
                origin_x: 0,
                origin_y: 0,
            });

            self.quick_select_state = Some(qs);
        }

        if self.rsp_dragged(response) {
            let mode = match shared.raster_settings.wand_mode {
                crate::tools::FillThresholdMode::Absolute =>
                    lightningbeam_core::flood_fill::FillThresholdMode::Absolute,
                crate::tools::FillThresholdMode::Relative =>
                    lightningbeam_core::flood_fill::FillThresholdMode::Relative,
            };

            if let Some(ref mut qs) = self.quick_select_state {
                let sx = world_pos.x as i32;
                let sy = world_pos.y as i32;
                let dx = sx - qs.last_pos.0;
                let dy = sy - qs.last_pos.1;
                let min_move = (radius / 2.0).max(1.0) as i32;
                if dx * dx + dy * dy >= min_move * min_move {
                    Self::quick_select_fill_point(qs, sx, sy, threshold, mode, radius);
                }
                // Always sync raster_selection from the current mask so the
                // marching ants update every frame (same pattern as marquee select).
                shared.selection.raster_selection = Some(RasterSelection::Mask {
                    data: qs.mask.clone(),
                    width: qs.width,
                    height: qs.height,
                    origin_x: 0,
                    origin_y: 0,
                });
            }
        }

        if self.rsp_drag_stopped(response) {
            if self.quick_select_state.is_some() {
                Self::lift_selection_to_float(shared);
                self.quick_select_state = None;
            }
        }
    }

    /// Run a single flood-fill from `(seed_x, seed_y)` clipped to a local region
    /// and OR the result into `qs.mask`.
    fn quick_select_fill_point(
        qs: &mut QuickSelectState,
        seed_x: i32, seed_y: i32,
        threshold: f32,
        mode: lightningbeam_core::flood_fill::FillThresholdMode,
        radius: f32,
    ) {
        use lightningbeam_core::flood_fill::raster_fill_mask;
        use lightningbeam_core::selection::RasterSelection;

        if seed_x < 0 || seed_y < 0
            || seed_x >= qs.width as i32
            || seed_y >= qs.height as i32
        {
            return;
        }

        let expand = (radius * 3.0) as i32;
        let clip_x0 = (seed_x - expand).max(0);
        let clip_y0 = (seed_y - expand).max(0);
        let clip_x1 = (seed_x + expand).min(qs.width as i32);
        let clip_y1 = (seed_y + expand).min(qs.height as i32);
        let clip = RasterSelection::Rect(clip_x0, clip_y0, clip_x1, clip_y1);

        let dist_map = raster_fill_mask(
            &qs.pixels, qs.width, qs.height,
            seed_x, seed_y,
            threshold, mode, true, // contiguous = true
            Some(&clip),
        );

        for (i, d) in dist_map.iter().enumerate() {
            if d.is_some() {
                qs.mask[i] = true;
            }
        }
        qs.last_pos = (seed_x, seed_y);
    }

    /// Draw marching ants for a pixel mask selection.
    ///
    /// Animates horizontal edges leftward and vertical edges downward (position-based),
    /// producing a coherent clockwise-like marching effect without contour tracing.
    fn draw_marching_ants_mask(
        painter: &egui::Painter,
        rect_min: egui::Pos2,
        data: &[bool],
        width: u32, height: u32,
        origin_x: i32, origin_y: i32,
        zoom: f32, pan: egui::Vec2,
        phase: f32,
    ) {
        let w = width as i32;
        let h = height as i32;

        // Phase in screen pixels: 4px on, 4px off cycling every 8 screen pixels.
        // One canvas pixel = zoom screen pixels; scale phase accordingly.
        let screen_phase = phase; // already in screen pixels (matches draw_marching_ants)
        let cycle_canvas = 8.0 / zoom.max(0.01); // canvas-pixel length of a full 8-screen-px cycle
        let half_cycle_canvas = cycle_canvas / 2.0;

        let to_screen = |cx: i32, cy: i32| egui::pos2(
            rect_min.x + pan.x + cx as f32 * zoom,
            rect_min.y + pan.y + cy as f32 * zoom,
        );

        // Pre-scan: compute tight bounding box of set pixels so we don't iterate
        // the full canvas every frame (critical perf for large canvases with small masks).
        let mut min_row = h;
        let mut max_row = -1i32;
        let mut min_col = w;
        let mut max_col = -1i32;
        for row in 0..h {
            for col in 0..w {
                if data[(row * w + col) as usize] {
                    if row < min_row { min_row = row; }
                    if row > max_row { max_row = row; }
                    if col < min_col { min_col = col; }
                    if col > max_col { max_col = col; }
                }
            }
        }
        if max_row < 0 { return; } // Empty mask — nothing to draw.
        let r0 = (min_row - 1).max(0);
        let r1 = (max_row + 1).min(h - 1);
        let c0 = (min_col - 1).max(0);
        let c1 = (max_col + 1).min(w - 1);

        // Horizontal edges: between (row-1) and (row). Animate along x axis.
        // Use screen-space phase so the dash pattern looks correct at any zoom.
        for row in r0..=(r1 + 1) {
            for col in c0..=c1 {
                let above = row > 0   && data[((row-1) * w + col) as usize];
                let below = row < h   && data[(row     * w + col) as usize];
                if above == below { continue; }
                let cx = origin_x + col;
                let cy = origin_y + row;
                // canvas-pixel position along the edge, converted to screen pixels for phase
                let cx_screen = cx as f32 * zoom;
                let on = (cx_screen - screen_phase).rem_euclid(8.0) < 4.0;
                // Also check next pixel to handle partial overlap of the 4-px window
                let _ = half_cycle_canvas; // suppress unused warning
                if on {
                    let p0 = to_screen(cx, cy);
                    let p1 = to_screen(cx + 1, cy);
                    painter.line_segment([p0, p1], egui::Stroke::new(2.5, egui::Color32::WHITE));
                    painter.line_segment([p0, p1], egui::Stroke::new(1.5, egui::Color32::BLACK));
                }
            }
        }

        // Vertical edges: between (col-1) and (col). Animate along y axis.
        for col in c0..=(c1 + 1) {
            for row in r0..=r1 {
                let left  = col > 0 && data[(row * w + col - 1) as usize];
                let right = col < w && data[(row * w + col    ) as usize];
                if left == right { continue; }
                let cx = origin_x + col;
                let cy = origin_y + row;
                let cy_screen = cy as f32 * zoom;
                let on = (cy_screen - screen_phase).rem_euclid(8.0) < 4.0;
                if on {
                    let p0 = to_screen(cx, cy);
                    let p1 = to_screen(cx, cy + 1);
                    painter.line_segment([p0, p1], egui::Stroke::new(2.5, egui::Color32::WHITE));
                    painter.line_segment([p0, p1], egui::Stroke::new(1.5, egui::Color32::BLACK));
                }
            }
        }
    }

    /// Apply transform preview to objects based on current mouse position
    fn apply_transform_preview(
        vector_layer: &mut lightningbeam_core::layer::VectorLayer,
        mode: &lightningbeam_core::tool::TransformMode,
        original_transforms: &std::collections::HashMap<uuid::Uuid, lightningbeam_core::object::Transform>,
        _pivot: vello::kurbo::Point,
        start_mouse: vello::kurbo::Point,
        current_mouse: vello::kurbo::Point,
        original_bbox: vello::kurbo::Rect,
        _time: f64,
    ) {
        use lightningbeam_core::tool::{TransformMode, Axis};

        match mode {
            TransformMode::ScaleCorner { origin } => {
                println!("--- SCALE CORNER ---");
                println!("Origin: ({:.1}, {:.1})", origin.x, origin.y);
                println!("Start mouse: ({:.1}, {:.1})", start_mouse.x, start_mouse.y);
                println!("Current mouse: ({:.1}, {:.1})", current_mouse.x, current_mouse.y);

                // Calculate world-space scale from opposite corner
                let start_vec = start_mouse - *origin;
                let current_vec = current_mouse - *origin;

                println!("Start vec: ({:.1}, {:.1})", start_vec.x, start_vec.y);
                println!("Current vec: ({:.1}, {:.1})", current_vec.x, current_vec.y);

                let scale_x_world = if start_vec.x.abs() > 0.001 {
                    current_vec.x / start_vec.x
                } else {
                    1.0
                };

                let scale_y_world = if start_vec.y.abs() > 0.001 {
                    current_vec.y / start_vec.y
                } else {
                    1.0
                };

                println!("Scale world: ({:.3}, {:.3})", scale_x_world, scale_y_world);

                // Apply scale to all selected objects (both shape instances and clip instances)
                for (object_id, original_transform) in original_transforms {
                    println!("\nObject {:?}:", object_id);
                    println!("  Original pos: ({:.1}, {:.1})", original_transform.x, original_transform.y);
                    println!("  Original rotation: {:.1}°", original_transform.rotation);
                    println!("  Original scale: ({:.3}, {:.3})", original_transform.scale_x, original_transform.scale_y);

                    // Try to apply to shape instance
                    vector_layer.modify_object_internal(object_id, |obj| {
                        // Get object's rotation in radians
                        let rotation_rad = original_transform.rotation.to_radians();
                        let cos_r = rotation_rad.cos();
                        let sin_r = rotation_rad.sin();

                        // Transform scale from world space to object's local space
                        let cos_r_sq = cos_r * cos_r;
                        let sin_r_sq = sin_r * sin_r;
                        let sx_abs = scale_x_world.abs();
                        let sy_abs = scale_y_world.abs();

                        // Compute how much the object grows along its local axes
                        let local_scale_x = (cos_r_sq * sx_abs * sx_abs + sin_r_sq * sy_abs * sy_abs).sqrt();
                        let local_scale_y = (sin_r_sq * sx_abs * sx_abs + cos_r_sq * sy_abs * sy_abs).sqrt();

                        println!("  Local scale factors: ({:.3}, {:.3})", local_scale_x, local_scale_y);

                        // Scale the object's position relative to the origin point in world space
                        let rel_x = original_transform.x - origin.x;
                        let rel_y = original_transform.y - origin.y;

                        println!("  Relative pos from origin: ({:.1}, {:.1})", rel_x, rel_y);

                        obj.transform.x = origin.x + rel_x * scale_x_world;
                        obj.transform.y = origin.y + rel_y * scale_y_world;

                        println!("  New pos: ({:.1}, {:.1})", obj.transform.x, obj.transform.y);

                        // Apply local-space scale
                        obj.transform.scale_x = original_transform.scale_x * local_scale_x;
                        obj.transform.scale_y = original_transform.scale_y * local_scale_y;

                        println!("  New scale: ({:.3}, {:.3})", obj.transform.scale_x, obj.transform.scale_y);

                        // Keep rotation unchanged
                        obj.transform.rotation = original_transform.rotation;
                    });

                    // Also try to apply to clip instance
                    if let Some(clip_instance) = vector_layer.clip_instances.iter_mut().find(|ci| ci.id == *object_id) {
                        let rotation_rad = original_transform.rotation.to_radians();
                        let cos_r = rotation_rad.cos();
                        let sin_r = rotation_rad.sin();
                        let cos_r_sq = cos_r * cos_r;
                        let sin_r_sq = sin_r * sin_r;
                        let sx_abs = scale_x_world.abs();
                        let sy_abs = scale_y_world.abs();
                        let local_scale_x = (cos_r_sq * sx_abs * sx_abs + sin_r_sq * sy_abs * sy_abs).sqrt();
                        let local_scale_y = (sin_r_sq * sx_abs * sx_abs + cos_r_sq * sy_abs * sy_abs).sqrt();
                        let rel_x = original_transform.x - origin.x;
                        let rel_y = original_transform.y - origin.y;

                        clip_instance.transform.x = origin.x + rel_x * scale_x_world;
                        clip_instance.transform.y = origin.y + rel_y * scale_y_world;
                        clip_instance.transform.scale_x = original_transform.scale_x * local_scale_x;
                        clip_instance.transform.scale_y = original_transform.scale_y * local_scale_y;
                        clip_instance.transform.rotation = original_transform.rotation;
                    }
                }
            }

            TransformMode::ScaleEdge { axis, origin } => {
                // UNIFIED MATRIX APPROACH: Calculate bounding box transform, then apply to each object

                // Step 1: Calculate the bounding box transform (world-space scale from origin)
                // Preserve sign to allow flipping when dragging past the origin
                let (scale_x_world, scale_y_world) = match axis {
                    Axis::Horizontal => {
                        let start_dist = start_mouse.x - origin.x;
                        let current_dist = current_mouse.x - origin.x;
                        let scale = if start_dist.abs() > 0.001 {
                            current_dist / start_dist
                        } else {
                            1.0
                        };
                        (scale, 1.0)
                    }
                    Axis::Vertical => {
                        let start_dist = start_mouse.y - origin.y;
                        let current_dist = current_mouse.y - origin.y;
                        let scale = if start_dist.abs() > 0.001 {
                            current_dist / start_dist
                        } else {
                            1.0
                        };
                        (1.0, scale)
                    }
                };

                // Build the bounding box transform: translate to origin, scale, translate back
                use kurbo::Affine;
                let bbox_transform = Affine::translate((origin.x, origin.y))
                    * Affine::scale_non_uniform(scale_x_world, scale_y_world)
                    * Affine::translate((-origin.x, -origin.y));

                // Step 2: Apply to each object using matrix composition
                for (object_id, original_transform) in original_transforms {
                    // TODO: DCEL - opacity lookup disabled during migration
                    let original_opacity = 1.0_f64;

                    // New position: transform the object's position through bbox_transform
                    let new_pos = bbox_transform * kurbo::Point::new(original_transform.x, original_transform.y);

                    // Transform bbox operation to object's local space
                    // local_transform = R^(-1) * bbox_transform * R
                    let rotation = Affine::rotate(original_transform.rotation.to_radians());
                    let rotation_inv = Affine::rotate(-original_transform.rotation.to_radians());

                    // Extract just the linear part of bbox_transform (no translation)
                    let bbox_linear = Affine::scale_non_uniform(scale_x_world, scale_y_world);

                    // Transform to local space
                    let local_transform = rotation_inv * bbox_linear * rotation;

                    // Extract scale and skew directly from the 2x2 matrix
                    // Matrix form: [[a, c], [b, d]] = [[sx, sx*tan(ky)], [sy*tan(kx), sy]]
                    let coeffs = local_transform.as_coeffs();
                    let a = coeffs[0];
                    let b = coeffs[1];
                    let c = coeffs[2];
                    let d = coeffs[3];

                    // Direct extraction (no rotation assumed in local space)
                    let local_sx = a;
                    let local_sy = d;
                    let local_skew_x = if d.abs() > 0.001 { (b / d).atan().to_degrees() } else { 0.0 };
                    let local_skew_y = if a.abs() > 0.001 { (c / a).atan().to_degrees() } else { 0.0 };

                    // Apply to object
                    vector_layer.modify_object_internal(object_id, |obj| {
                        obj.transform.x = new_pos.x;
                        obj.transform.y = new_pos.y;
                        obj.transform.rotation = original_transform.rotation; // Preserve rotation
                        obj.transform.scale_x = original_transform.scale_x * local_sx;
                        obj.transform.scale_y = original_transform.scale_y * local_sy;
                        obj.transform.skew_x = original_transform.skew_x + local_skew_x;
                        obj.transform.skew_y = original_transform.skew_y + local_skew_y;
                        obj.opacity = original_opacity; // Preserve opacity (now separate from transform)
                    });
                }
            }

            TransformMode::Rotate { center } => {
                // Calculate rotation angle
                let start_vec = start_mouse - *center;
                let current_vec = current_mouse - *center;

                let start_angle = start_vec.y.atan2(start_vec.x);
                let current_angle = current_vec.y.atan2(current_vec.x);
                let delta_angle = (current_angle - start_angle).to_degrees();

                // Apply rotation to all selected objects
                for (object_id, original_transform) in original_transforms {
                    vector_layer.modify_object_internal(object_id, |obj| {
                        // Rotate position around center
                        let rel_x = original_transform.x - center.x;
                        let rel_y = original_transform.y - center.y;

                        let angle_rad = delta_angle.to_radians();
                        let cos_a = angle_rad.cos();
                        let sin_a = angle_rad.sin();

                        obj.transform.x = center.x + rel_x * cos_a - rel_y * sin_a;
                        obj.transform.y = center.y + rel_x * sin_a + rel_y * cos_a;
                        obj.transform.rotation = original_transform.rotation + delta_angle;

                        // Keep scale unchanged
                        obj.transform.scale_x = original_transform.scale_x;
                        obj.transform.scale_y = original_transform.scale_y;
                    });
                }
            }

            TransformMode::Skew { axis, origin } => {
                // Calculate skew angle for center-relative skewing (center stays fixed)
                let center = original_bbox.center();
                let skew_radians = match axis {
                    Axis::Horizontal => {
                        // Determine which horizontal edge we're dragging
                        let edge_y = if (origin.y - original_bbox.y0).abs() < 0.1 {
                            original_bbox.y1 // Origin is top edge, so dragging bottom
                        } else {
                            original_bbox.y0 // Origin is bottom edge, so dragging top
                        };
                        let distance = edge_y - center.y;  // Distance from center to edge
                        if distance.abs() > 0.1 {
                            // tan(skew) = mouse_movement / distance_from_center
                            let tan_skew = (current_mouse.x - start_mouse.x) / distance;
                            tan_skew.atan()
                        } else {
                            0.0
                        }
                    }
                    Axis::Vertical => {
                        // Determine which vertical edge we're dragging
                        let edge_x = if (origin.x - original_bbox.x0).abs() < 0.1 {
                            original_bbox.x1 // Origin is left edge, so dragging right
                        } else {
                            original_bbox.x0 // Origin is right edge, so dragging left
                        };
                        let distance = edge_x - center.x;  // Distance from center to edge
                        if distance.abs() > 0.1 {
                            // tan(skew) = mouse_movement / distance_from_center
                            let tan_skew = (current_mouse.y - start_mouse.y) / distance;
                            tan_skew.atan()
                        } else {
                            0.0
                        }
                    }
                };
                let skew_degrees = skew_radians.to_degrees();

                // Calculate selection center for group skew - this stays fixed
                let selection_center = match axis {
                    Axis::Horizontal => original_bbox.center().y,
                    Axis::Vertical => original_bbox.center().x,
                };

                // Apply skew to all selected objects
                // Note: skew_radians = atan(tan_skew), so tan(skew_radians) = tan_skew
                let tan_skew = skew_radians.tan();
                for (object_id, original_transform) in original_transforms {
                    // Calculate the world-space center where the renderer applies skew
                    // This is the shape's bounding box center transformed to world space
                    // TODO: DCEL - shape center lookup disabled during migration
                    let shape_center_world = (original_transform.x, original_transform.y);

                    vector_layer.modify_object_internal(object_id, |obj| {
                        // Distance from selection center using the object's actual skew center
                        let distance_from_center = match axis {
                            Axis::Horizontal => shape_center_world.1 - selection_center,
                            Axis::Vertical => shape_center_world.0 - selection_center,
                        };

                        // Calculate translation to make group skew around center
                        let (offset_x, offset_y) = match axis {
                            Axis::Horizontal => {
                                // Horizontal skew: objects above/below center move horizontally
                                (distance_from_center * tan_skew, 0.0)
                            }
                            Axis::Vertical => {
                                // Vertical skew: objects left/right of center move vertically
                                (0.0, distance_from_center * tan_skew)
                            }
                        };

                        // Apply skew to individual object
                        match axis {
                            Axis::Horizontal => {
                                obj.transform.skew_x = original_transform.skew_x + skew_degrees;
                            }
                            Axis::Vertical => {
                                obj.transform.skew_y = original_transform.skew_y + skew_degrees;
                            }
                        }

                        // Translate object for group-relative skew
                        obj.transform.x = original_transform.x + offset_x;
                        obj.transform.y = original_transform.y + offset_y;

                        // Keep other transform properties unchanged
                        obj.transform.rotation = original_transform.rotation;
                        obj.transform.scale_x = original_transform.scale_x;
                        obj.transform.scale_y = original_transform.scale_y;
                    });
                }
            }
        }
    }

    /// Hit test transform handles and return which handle was clicked
    fn hit_test_transform_handle(
        point: vello::kurbo::Point,
        bbox: vello::kurbo::Rect,
        tolerance: f64,
    ) -> Option<lightningbeam_core::tool::TransformMode> {
        use lightningbeam_core::tool::{TransformMode, Axis};
        use vello::kurbo::Point;

        // Check rotation handle first (20px above top edge)
        let rotation_handle = Point::new(bbox.center().x, bbox.y0 - 20.0);
        if point.distance(rotation_handle) < tolerance {
            return Some(TransformMode::Rotate {
                center: bbox.center(),
            });
        }

        // Check corner handles (8x8 squares)
        let corners = [
            (Point::new(bbox.x0, bbox.y0), 0), // Top-left
            (Point::new(bbox.x1, bbox.y0), 1), // Top-right
            (Point::new(bbox.x1, bbox.y1), 2), // Bottom-right
            (Point::new(bbox.x0, bbox.y1), 3), // Bottom-left
        ];

        for (corner, idx) in &corners {
            if point.distance(*corner) < tolerance {
                // Opposite corner is 2 positions away (diagonal)
                let opposite = corners[(idx + 2) % 4].0;
                return Some(TransformMode::ScaleCorner { origin: opposite });
            }
        }

        // Check edge handles (circles at midpoints)
        let edges = [
            (Point::new(bbox.center().x, bbox.y0), Axis::Vertical, bbox.y1),   // Top
            (Point::new(bbox.x1, bbox.center().y), Axis::Horizontal, bbox.x0), // Right
            (Point::new(bbox.center().x, bbox.y1), Axis::Vertical, bbox.y0),   // Bottom
            (Point::new(bbox.x0, bbox.center().y), Axis::Horizontal, bbox.x1), // Left
        ];

        for (edge, axis, origin_coord) in &edges {
            if point.distance(*edge) < tolerance {
                let origin = match axis {
                    Axis::Horizontal => Point::new(*origin_coord, edge.y),
                    Axis::Vertical => Point::new(edge.x, *origin_coord),
                };
                return Some(TransformMode::ScaleEdge {
                    axis: *axis,
                    origin,
                });
            }
        }

        // Check for skew (hovering over edge but not near a handle)
        // Define edge segments
        let edge_segments = [
            // Top edge
            (Point::new(bbox.x0, bbox.y0), Point::new(bbox.x1, bbox.y0), Axis::Horizontal, bbox.y1),
            // Right edge
            (Point::new(bbox.x1, bbox.y0), Point::new(bbox.x1, bbox.y1), Axis::Vertical, bbox.x0),
            // Bottom edge
            (Point::new(bbox.x1, bbox.y1), Point::new(bbox.x0, bbox.y1), Axis::Horizontal, bbox.y0),
            // Left edge
            (Point::new(bbox.x0, bbox.y1), Point::new(bbox.x0, bbox.y0), Axis::Vertical, bbox.x1),
        ];

        let skew_tolerance = tolerance * 1.5; // Slightly larger tolerance for edge detection
        for (start, end, axis, origin_coord) in &edge_segments {
            // Calculate distance from point to line segment
            let edge_vec = *end - *start;
            let point_vec = point - *start;
            let edge_length = edge_vec.hypot();

            if edge_length > 0.0 {
                // Project point onto line segment
                let t = (point_vec.x * edge_vec.x + point_vec.y * edge_vec.y) / (edge_length * edge_length);

                // Check if projection is within segment bounds (not at ends where handles are)
                let handle_exclusion = tolerance / edge_length; // Exclude regions near handles

                if t > handle_exclusion && t < (1.0 - handle_exclusion) {
                    // Calculate perpendicular distance to edge
                    let closest_point = *start + edge_vec * t;
                    let distance = point.distance(closest_point);

                    if distance < skew_tolerance {
                        let origin = match axis {
                            Axis::Horizontal => Point::new(point.x, *origin_coord),
                            Axis::Vertical => Point::new(*origin_coord, point.y),
                        };
                        return Some(TransformMode::Skew {
                            axis: *axis,
                            origin,
                        });
                    }
                }
            }
        }

        None
    }

    /// Handle transform tool for DCEL elements (vertices/edges).
    /// Uses snapshot-based undo via ModifyGraphAction.
    fn handle_transform_graph(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        point: vello::kurbo::Point,
        active_layer_id: &uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;

        let time = *shared.playback_time;

        // Calculate bounding box of selected DCEL vertices
        let selected_verts: Vec<lightningbeam_core::vector_graph::VertexId> =
            shared.selection.selected_vertices().iter().copied().collect();

        if selected_verts.is_empty() {
            return;
        }

        let bbox = {
            let document = shared.action_executor.document();
            if let Some(AnyLayer::Vector(vl)) = document.get_layer(active_layer_id) {
                if let Some(graph) = vl.graph_at_time(time) {
                    let mut min_x = f64::MAX;
                    let mut min_y = f64::MAX;
                    let mut max_x = f64::MIN;
                    let mut max_y = f64::MIN;
                    for &vid in &selected_verts {
                        let v = graph.vertex(vid);
                        if v.deleted { continue; }
                        min_x = min_x.min(v.position.x);
                        min_y = min_y.min(v.position.y);
                        max_x = max_x.max(v.position.x);
                        max_y = max_y.max(v.position.y);
                    }
                    if min_x > max_x { return; }
                    vello::kurbo::Rect::new(min_x, min_y, max_x, max_y)
                } else {
                    return;
                }
            } else {
                return;
            }
        };

        // If already transforming, handle drag and release
        match shared.tool_state.clone() {
            ToolState::Transforming { mode, start_mouse, original_bbox, .. } => {
                // Drag: apply transform preview to DCEL
                if self.rsp_dragged(response) {
                    *shared.tool_state = ToolState::Transforming {
                        mode: mode.clone(),
                        original_transforms: std::collections::HashMap::new(),
                        pivot: original_bbox.center(),
                        start_mouse,
                        current_mouse: point,
                        original_bbox,
                    };

                    if let Some(ref cache) = self.graph_editing_cache {
                        let original_graph = cache.graph_before.clone();
                        let selected_verts_set: std::collections::HashSet<lightningbeam_core::vector_graph::VertexId> =
                            selected_verts.iter().copied().collect();
                        let selected_edges: std::collections::HashSet<lightningbeam_core::vector_graph::EdgeId> =
                            shared.selection.selected_edges().iter().copied().collect();

                        let affine = Self::compute_transform_affine(
                            &mode, start_mouse, point, &original_bbox,
                        );

                        let document = shared.action_executor.document_mut();
                        if let Some(AnyLayer::Vector(vl)) = document.get_layer_mut(active_layer_id) {
                            if let Some(graph) = vl.graph_at_time_mut(time) {
                                Self::apply_graph_transform(
                                    graph, &original_graph, &selected_verts_set, &selected_edges, affine,
                                );
                            }
                        }
                    }
                }

                // Release: finalize
                if self.rsp_drag_stopped(response) || (self.rsp_any_released(ui) && matches!(*shared.tool_state, ToolState::Transforming { .. })) {
                    if let Some(cache) = self.graph_editing_cache.take() {
                        let graph_after = {
                            let document = shared.action_executor.document();
                            match document.get_layer(active_layer_id) {
                                Some(AnyLayer::Vector(vl)) => vl.graph_at_time(time).cloned(),
                                _ => None,
                            }
                        };
                        if let Some(graph_after) = graph_after {
                            use lightningbeam_core::actions::ModifyGraphAction;
                            let action = ModifyGraphAction::new(
                                cache.layer_id, cache.time, cache.graph_before, graph_after, "Transform",
                            );
                            shared.pending_actions.push(Box::new(action));
                        }
                    }
                    *shared.tool_state = ToolState::Idle;
                }

                return;
            }
            _ => {}
        }

        // Idle: check for handle clicks to start a transform
        if self.rsp_drag_started(response) || self.rsp_clicked(response) {
            let tolerance = 10.0;
            if let Some(mode) = Self::hit_test_transform_handle(point, bbox, tolerance) {
                // Snapshot DCEL for undo
                let document = shared.action_executor.document();
                if let Some(AnyLayer::Vector(vl)) = document.get_layer(active_layer_id) {
                    if let Some(graph) = vl.graph_at_time(time) {
                        self.graph_editing_cache = Some(GraphEditingCache {
                            layer_id: *active_layer_id,
                            time,
                            graph_before: graph.clone(),
                        });
                    }
                }

                *shared.tool_state = ToolState::Transforming {
                    mode,
                    original_transforms: std::collections::HashMap::new(),
                    pivot: bbox.center(),
                    start_mouse: point,
                    current_mouse: point,
                    original_bbox: bbox,
                };
            }
        }
    }

    /// Compute an Affine transform from a TransformMode, start mouse, and current mouse position.
    fn compute_transform_affine(
        mode: &lightningbeam_core::tool::TransformMode,
        start_mouse: vello::kurbo::Point,
        current_mouse: vello::kurbo::Point,
        original_bbox: &vello::kurbo::Rect,
    ) -> vello::kurbo::Affine {
        use lightningbeam_core::tool::{TransformMode, Axis};
        use vello::kurbo::Affine;

        match mode {
            TransformMode::ScaleCorner { origin } => {
                let start_vec = start_mouse - *origin;
                let current_vec = current_mouse - *origin;
                let sx = if start_vec.x.abs() > 0.001 { current_vec.x / start_vec.x } else { 1.0 };
                let sy = if start_vec.y.abs() > 0.001 { current_vec.y / start_vec.y } else { 1.0 };
                Affine::translate((origin.x, origin.y))
                    * Affine::scale_non_uniform(sx, sy)
                    * Affine::translate((-origin.x, -origin.y))
            }
            TransformMode::ScaleEdge { axis, origin } => {
                let (sx, sy) = match axis {
                    Axis::Horizontal => {
                        let sd = start_mouse.x - origin.x;
                        let cd = current_mouse.x - origin.x;
                        (if sd.abs() > 0.001 { cd / sd } else { 1.0 }, 1.0)
                    }
                    Axis::Vertical => {
                        let sd = start_mouse.y - origin.y;
                        let cd = current_mouse.y - origin.y;
                        (1.0, if sd.abs() > 0.001 { cd / sd } else { 1.0 })
                    }
                };
                Affine::translate((origin.x, origin.y))
                    * Affine::scale_non_uniform(sx, sy)
                    * Affine::translate((-origin.x, -origin.y))
            }
            TransformMode::Rotate { center } => {
                let start_angle = (start_mouse.y - center.y).atan2(start_mouse.x - center.x);
                let current_angle = (current_mouse.y - center.y).atan2(current_mouse.x - center.x);
                let delta = current_angle - start_angle;
                Affine::translate((center.x, center.y))
                    * Affine::rotate(delta)
                    * Affine::translate((-center.x, -center.y))
            }
            TransformMode::Skew { axis, origin } => {
                let center = original_bbox.center();
                let skew_radians = match axis {
                    Axis::Horizontal => {
                        let edge_y = if (origin.y - original_bbox.y0).abs() < 0.1 {
                            original_bbox.y1
                        } else {
                            original_bbox.y0
                        };
                        let distance = edge_y - center.y;
                        if distance.abs() > 0.1 {
                            ((current_mouse.x - start_mouse.x) / distance).atan()
                        } else {
                            0.0
                        }
                    }
                    Axis::Vertical => {
                        let edge_x = if (origin.x - original_bbox.x0).abs() < 0.1 {
                            original_bbox.x1
                        } else {
                            original_bbox.x0
                        };
                        let distance = edge_x - center.x;
                        if distance.abs() > 0.1 {
                            ((current_mouse.y - start_mouse.y) / distance).atan()
                        } else {
                            0.0
                        }
                    }
                };
                let tan_s = skew_radians.tan();
                let (kx, ky) = match axis {
                    Axis::Horizontal => (tan_s, 0.0),
                    Axis::Vertical => (0.0, tan_s),
                };
                // Skew around center: translate to center, skew, translate back
                let skew = Affine::new([1.0, ky, kx, 1.0, 0.0, 0.0]);
                Affine::translate((center.x, center.y))
                    * skew
                    * Affine::translate((-center.x, -center.y))
            }
        }
    }

    // -------------------------------------------------------------------------
    // Raster transform tool
    // -------------------------------------------------------------------------

    /// CPU computation for raster transform: output AABB and inverse affine matrix.
    ///
    /// Returns `(new_w, new_h, new_x, new_y, a00, a01, a10, a11, b0, b1)` where
    /// the inverse affine maps output pixel (ox, oy) → source pixel (sx, sy):
    ///   sx = a00*ox + a01*oy + b0
    ///   sy = a10*ox + a11*oy + b1
    fn compute_transform_params(
        orig_w: u32, orig_h: u32,
        cx: f32, cy: f32,
        scale_x: f32, scale_y: f32,
        angle: f32,
    ) -> (u32, u32, i32, i32, f32, f32, f32, f32, f32, f32) {
        let hw = scale_x * orig_w as f32 / 2.0;
        let hh = scale_y * orig_h as f32 / 2.0;
        let cos_a = angle.cos();
        let sin_a = angle.sin();

        // Rotate corners of scaled rect around (cx, cy)
        let local = [(-hw, -hh), (hw, -hh), (-hw, hh), (hw, hh)];
        let rotated: [(f32, f32); 4] = local.map(|(lx, ly)| {
            (cx + lx * cos_a - ly * sin_a, cy + lx * sin_a + ly * cos_a)
        });

        // AABB of rotated corners
        let min_x = rotated.iter().map(|p| p.0).fold(f32::INFINITY,     f32::min).floor();
        let min_y = rotated.iter().map(|p| p.1).fold(f32::INFINITY,     f32::min).floor();
        let max_x = rotated.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max).ceil();
        let max_y = rotated.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max).ceil();
        let new_x = min_x as i32;
        let new_y = min_y as i32;
        let new_w = ((max_x - min_x).max(1.0)) as u32;
        let new_h = ((max_y - min_y).max(1.0)) as u32;

        // Inverse affine: R^-1 * S^-1
        // Forward: dst = cx + R * S * (src_center_offset)
        // Inverse: src_pixel = (src_w/2, src_h/2) + S^-1 * R^-1 * (out_pixel - cx, out_pixel_y - cy)
        // with out_pixel center accounted for by baking +0.5 into b (CPU side).
        let a00 =  cos_a / scale_x;
        let a01 =  sin_a / scale_x;
        let a10 = -sin_a / scale_y;
        let a11 =  cos_a / scale_y;

        // b accounts for the center offset and the new AABB origin.
        // For output pixel (ox, oy) at its center (ox + 0.5, oy + 0.5) in output canvas coords,
        // the source pixel is:
        //   (src_w/2, src_h/2) + A^-1 * ((new_x + ox + 0.5) - cx, (new_y + oy + 0.5) - cy)
        // We bake (new_x + 0.5 - cx, new_y + 0.5 - cy) into b so the shader just uses ox/oy directly.
        let off_x = new_x as f32 + 0.5 - cx;
        let off_y = new_y as f32 + 0.5 - cy;
        let b0 = orig_w as f32 / 2.0 + a00 * off_x + a01 * off_y;
        let b1 = orig_h as f32 / 2.0 + a10 * off_x + a11 * off_y;

        (new_w, new_h, new_x, new_y, a00, a01, a10, a11, b0, b1)
    }

    fn handle_raster_transform_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        // If float was cleared, clear transform state.
        if shared.selection.raster_floating.is_none() {
            self.raster_transform_state = None;
            return;
        }
        let float_canvas_id = shared.selection.raster_floating.as_ref().unwrap().canvas_id;

        // If the float changed (new selection made), clear and reinit state.
        if let Some(ref ts) = self.raster_transform_state {
            if ts.float_canvas_id != float_canvas_id {
                self.raster_transform_state = None;
            }
        }

        // --- Lazy init ---
        if self.raster_transform_state.is_none() {
            let float = shared.selection.raster_floating.as_ref().unwrap();
            let expected_len = (float.width * float.height * 4) as usize;
            let anchor_pixels = if float.pixels.len() == expected_len {
                (*float.pixels).clone()
            } else {
                vec![0u8; expected_len]
            };
            let cx = float.x as f32 + float.width  as f32 / 2.0;
            let cy = float.y as f32 + float.height as f32 / 2.0;
            self.raster_transform_state = Some(RasterTransformState {
                float_canvas_id:   float.canvas_id,
                anchor_canvas_id:  uuid::Uuid::new_v4(),
                anchor_pixels,
                anchor_w: float.width,
                anchor_h: float.height,
                display_canvas_id: uuid::Uuid::new_v4(),
                cx, cy,
                scale_x: 1.0, scale_y: 1.0, angle: 0.0,
                origin_x: cx, origin_y: cy,
                active_handle: None, hovered_handle: None,
                drag_start_world: world_pos,
                snap_cx: cx, snap_cy: cy,
                snap_sx: 1.0, snap_sy: 1.0, snap_angle: 0.0,
                snap_origin_x: cx, snap_origin_y: cy,
                transform_applied: true,
                wants_apply: false,
            });
            // Queue an identity dispatch immediately so the display canvas is populated
            // from frame 1. Without this, Move-only drags don't update the image because
            // transform_applied would stay false (no scale/rotate → no needs_dispatch).
            let init_dispatch = {
                let ts = self.raster_transform_state.as_ref().unwrap();
                let (new_w, new_h, new_x, new_y, a00, a01, a10, a11, b0, b1) =
                    Self::compute_transform_params(ts.anchor_w, ts.anchor_h, ts.cx, ts.cy, 1.0, 1.0, 0.0);
                PendingTransformDispatch {
                    anchor_canvas_id:  ts.anchor_canvas_id,
                    anchor_pixels:     ts.anchor_pixels.clone(),
                    anchor_w:          ts.anchor_w,
                    anchor_h:          ts.anchor_h,
                    display_canvas_id: ts.display_canvas_id,
                    new_x, new_y, new_w, new_h,
                    a00, a01, a10, a11, b0, b1,
                    is_final_commit: false,
                }
            };
            self.pending_transform_dispatch = Some(init_dispatch);
        }

        // Early return while waiting for a final readback (wants_apply set, readback pending).
        if self.raster_transform_state.as_ref().map_or(false, |ts| ts.wants_apply) {
            return;
        }

        // --- Keyboard shortcuts, or the buttons in the tool's settings ---
        let request = shared.raster_settings.tool_request;
        // Enter: queue final dispatch + readback, keep state alive until readback completes.
        if ui.input(|i| i.key_pressed(egui::Key::Enter)) || request == Some(ToolRequest::Apply) {
            let dispatch = self.raster_transform_state.as_ref().and_then(|ts| {
                if ts.transform_applied {
                    let (new_w, new_h, new_x, new_y, a00, a01, a10, a11, b0, b1) =
                        Self::compute_transform_params(ts.anchor_w, ts.anchor_h, ts.cx, ts.cy, ts.scale_x, ts.scale_y, ts.angle);
                    Some(PendingTransformDispatch {
                        anchor_canvas_id: ts.anchor_canvas_id,
                        anchor_pixels:    ts.anchor_pixels.clone(),
                        anchor_w: ts.anchor_w, anchor_h: ts.anchor_h,
                        display_canvas_id: ts.display_canvas_id,
                        new_x, new_y, new_w, new_h,
                        a00, a01, a10, a11, b0, b1,
                        is_final_commit: true,
                    })
                } else {
                    None
                }
            });
            if let Some(d) = dispatch {
                self.pending_transform_dispatch = Some(d);
                // Keep state alive (wants_apply = true) until readback completes.
                self.raster_transform_state.as_mut().unwrap().wants_apply = true;
            } else {
                // No transform was applied — just clear state.
                self.raster_transform_state = None;
            }
            return;
        }

        // Escape: float canvas is unchanged — just clear state.
        // The anchor/display canvases are orphaned; they'll be freed when the GPU engine
        // is next queried (the canvases are small and short-lived).
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) || request == Some(ToolRequest::Cancel) {
            self.raster_transform_state = None;
            return;
        }

        // Read drag states before the mutable borrow of raster_transform_state.
        let drag_started = self.rsp_drag_started(response);
        let dragged      = self.rsp_dragged(response);
        let drag_stopped = self.rsp_drag_stopped(response);
        let shift        = ui.input(|i| i.modifiers.shift);

        // Collect pending dispatch from the inner block to assign after the borrow ends.
        let pending_dispatch;
        {
            let ts = self.raster_transform_state.as_mut().unwrap();

            // --- Compute handle positions in world space ---
            let hw = ts.scale_x * ts.anchor_w as f32 / 2.0;
            let hh = ts.scale_y * ts.anchor_h as f32 / 2.0;
            let cos_a = ts.angle.cos();
            let sin_a = ts.angle.sin();
            let zoom  = self.zoom;

            // Local offset → world position
            let to_world = |lx: f32, ly: f32| -> egui::Vec2 {
                egui::vec2(ts.cx + lx * cos_a - ly * sin_a, ts.cy + lx * sin_a + ly * cos_a)
            };

            // Rotate handle: above top-center, 24 screen-pixels outside bbox.
            let rotate_offset = 24.0 / zoom;
            let rotate_handle = to_world(0.0, -hh - rotate_offset);

            let handles: [(RasterTransformHandle, egui::Vec2); 10] = [
                (RasterTransformHandle::Corner { right: false, bottom: false }, to_world(-hw, -hh)),
                (RasterTransformHandle::Corner { right: true,  bottom: false }, to_world( hw, -hh)),
                (RasterTransformHandle::Corner { right: false, bottom: true  }, to_world(-hw,  hh)),
                (RasterTransformHandle::Corner { right: true,  bottom: true  }, to_world( hw,  hh)),
                (RasterTransformHandle::EdgeH  { bottom: false }, to_world(0.0, -hh)),
                (RasterTransformHandle::EdgeH  { bottom: true  }, to_world(0.0,  hh)),
                (RasterTransformHandle::EdgeV  { right: false  }, to_world(-hw, 0.0)),
                (RasterTransformHandle::EdgeV  { right: true   }, to_world( hw, 0.0)),
                (RasterTransformHandle::Rotate,                   rotate_handle),
                (RasterTransformHandle::Origin,                   egui::vec2(ts.origin_x, ts.origin_y)),
            ];

            let hit_r_world = 8.0 / zoom;
            let hovered = handles.iter()
                .find(|(_, wp)| (world_pos - *wp).length() <= hit_r_world)
                .map(|(h, _)| *h);

            // Inside bbox → Move handle (if no specific handle hit)
            let in_bbox = {
                let dx = world_pos.x - ts.cx;
                let dy = world_pos.y - ts.cy;
                let local_x =  dx * cos_a + dy * sin_a;
                let local_y = -dx * sin_a + dy * cos_a;
                local_x.abs() <= hw && local_y.abs() <= hh
            };
            let hovered = hovered.or_else(|| if in_bbox { Some(RasterTransformHandle::Move) } else { None });

            // Store hovered handle for visual feedback in the draw function.
            ts.hovered_handle = if ts.active_handle.is_none() { hovered } else { ts.active_handle };

            // Set cursor icon based on hovered/active handle.
            if let Some(h) = ts.active_handle.or(ts.hovered_handle) {
                let cursor = match h {
                    RasterTransformHandle::Move   => egui::CursorIcon::Grab,
                    RasterTransformHandle::Origin => egui::CursorIcon::Crosshair,
                    RasterTransformHandle::Corner { right, bottom } => {
                        if right == bottom { egui::CursorIcon::ResizeNwSe }
                        else               { egui::CursorIcon::ResizeNeSw }
                    }
                    RasterTransformHandle::EdgeH { .. } => egui::CursorIcon::ResizeVertical,
                    RasterTransformHandle::EdgeV { .. } => egui::CursorIcon::ResizeHorizontal,
                    RasterTransformHandle::Rotate       => egui::CursorIcon::AllScroll,
                };
                ui.ctx().set_cursor_icon(cursor);
            }

            // --- Drag start: use press_origin for hit testing (drag fires after threshold) ---
            if drag_started {
                let click_world = ui.input(|i| i.pointer.press_origin())
                    .map(|sp| {
                        let canvas_pos = sp - response.rect.min.to_vec2();
                        egui::vec2(
                            (canvas_pos.x - self.pan_offset.x) / self.zoom,
                            (canvas_pos.y - self.pan_offset.y) / self.zoom,
                        )
                    })
                    .unwrap_or(world_pos);

                // Recompute hovered handle at click_world position.
                let click_hovered = handles.iter()
                    .find(|(_, wp)| (click_world - *wp).length() <= hit_r_world)
                    .map(|(h, _)| *h);
                let click_in_bbox = {
                    let dx = click_world.x - ts.cx;
                    let dy = click_world.y - ts.cy;
                    let local_x =  dx * cos_a + dy * sin_a;
                    let local_y = -dx * sin_a + dy * cos_a;
                    local_x.abs() <= hw && local_y.abs() <= hh
                };
                let click_handle = click_hovered.or_else(|| if click_in_bbox { Some(RasterTransformHandle::Move) } else { None });

                ts.active_handle     = click_handle;
                ts.drag_start_world  = click_world;
                ts.snap_cx           = ts.cx;
                ts.snap_cy           = ts.cy;
                ts.snap_sx           = ts.scale_x;
                ts.snap_sy           = ts.scale_y;
                ts.snap_angle        = ts.angle;
                ts.snap_origin_x     = ts.origin_x;
                ts.snap_origin_y     = ts.origin_y;
            }

            // --- Drag ---
            let mut needs_dispatch = false;
            if dragged {
                if let Some(handle) = ts.active_handle {
                    let delta      = world_pos - ts.drag_start_world;
                    let snap_hw    = ts.snap_sx * ts.anchor_w as f32 / 2.0;
                    let snap_hh    = ts.snap_sy * ts.anchor_h as f32 / 2.0;
                    let local_dx   =  delta.x * cos_a + delta.y * sin_a;
                    let local_dy   = -delta.x * sin_a + delta.y * cos_a;

                    match handle {
                        RasterTransformHandle::Move => {
                            ts.cx = ts.snap_cx + delta.x;
                            ts.cy = ts.snap_cy + delta.y;
                            ts.origin_x = ts.snap_origin_x + delta.x;
                            ts.origin_y = ts.snap_origin_y + delta.y;
                            // Pure move: display canvas keeps same pixels, position updated via compute_transform_params.
                        }
                        RasterTransformHandle::Origin => {
                            ts.origin_x = ts.snap_origin_x + delta.x;
                            ts.origin_y = ts.snap_origin_y + delta.y;
                            // No GPU dispatch needed for origin move alone.
                        }
                        RasterTransformHandle::Corner { right, bottom } => {
                            let sign_x = if right  { 1.0_f32 } else { -1.0 };
                            let sign_y = if bottom { 1.0_f32 } else { -1.0 };
                            // Divide by 2: dragged corner = new_cx ± new_hw, and
                            // new_cx = wfx ± new_hw, so corner = wfx ± 2*new_hw.
                            // To make the corner move 1:1 with mouse, new_hw grows by delta/2.
                            // Signed clamp: allow negative scale (flip) but prevent exactly 0
                            // which would make the inverse affine matrix singular.
                            let raw_hw = snap_hw + sign_x * local_dx / 2.0;
                            let new_hw = if raw_hw.abs() < 0.001 { if raw_hw <= 0.0 { -0.001 } else { 0.001 } } else { raw_hw };
                            let new_hh = if shift {
                                // Preserve aspect ratio; sign follows new_hw.
                                new_hw * (ts.anchor_h as f32 / ts.anchor_w as f32).max(0.001)
                            } else {
                                let raw_hh = snap_hh + sign_y * local_dy / 2.0;
                                if raw_hh.abs() < 0.001 { if raw_hh <= 0.0 { -0.001 } else { 0.001 } } else { raw_hh }
                            };
                            ts.scale_x = new_hw / (ts.anchor_w as f32 / 2.0).max(0.001);
                            ts.scale_y = new_hh / (ts.anchor_h as f32 / 2.0).max(0.001);
                            // Fixed corner world pos (opposite corner, from snap state).
                            let wfx = ts.snap_cx - sign_x * snap_hw * cos_a + sign_y * snap_hh * sin_a;
                            let wfy = ts.snap_cy - sign_x * snap_hw * sin_a - sign_y * snap_hh * cos_a;
                            // New center: fixed corner + rotated new half-extents.
                            ts.cx = wfx + sign_x * new_hw * cos_a - sign_y * new_hh * sin_a;
                            ts.cy = wfy + sign_x * new_hw * sin_a + sign_y * new_hh * cos_a;
                            // Maintain origin's relative position within the scaled bbox.
                            let o_dx = ts.snap_origin_x - ts.snap_cx;
                            let o_dy = ts.snap_origin_y - ts.snap_cy;
                            let o_local_x =  o_dx * cos_a + o_dy * sin_a;
                            let o_local_y = -o_dx * sin_a + o_dy * cos_a;
                            let o_norm_x = if snap_hw > 0.0 { o_local_x / snap_hw } else { 0.0 };
                            let o_norm_y = if snap_hh > 0.0 { o_local_y / snap_hh } else { 0.0 };
                            let no_x = o_norm_x * new_hw;
                            let no_y = o_norm_y * new_hh;
                            ts.origin_x = ts.cx + no_x * cos_a - no_y * sin_a;
                            ts.origin_y = ts.cy + no_x * sin_a + no_y * cos_a;
                            needs_dispatch = true;
                        }
                        RasterTransformHandle::EdgeH { bottom } => {
                            let sign_y = if bottom { 1.0_f32 } else { -1.0 };
                            let raw_hh = snap_hh + sign_y * local_dy / 2.0;
                            let new_hh = if raw_hh.abs() < 0.001 { if raw_hh <= 0.0 { -0.001 } else { 0.001 } } else { raw_hh };
                            ts.scale_y = new_hh / (ts.anchor_h as f32 / 2.0).max(0.001);
                            // Fixed edge world position (opposite edge center).
                            let wfx = ts.snap_cx + sign_y * snap_hh * sin_a;
                            let wfy = ts.snap_cy - sign_y * snap_hh * cos_a;
                            ts.cx = wfx - sign_y * new_hh * sin_a;
                            ts.cy = wfy + sign_y * new_hh * cos_a;
                            // Maintain origin's relative Y position within the scaled bbox.
                            let o_dx = ts.snap_origin_x - ts.snap_cx;
                            let o_dy = ts.snap_origin_y - ts.snap_cy;
                            let o_local_x =  o_dx * cos_a + o_dy * sin_a;
                            let o_local_y = -o_dx * sin_a + o_dy * cos_a;
                            let o_norm_y = if snap_hh > 0.0 { o_local_y / snap_hh } else { 0.0 };
                            let no_x = o_local_x; // X local coord unchanged by EdgeH
                            let no_y = o_norm_y * new_hh;
                            ts.origin_x = ts.cx + no_x * cos_a - no_y * sin_a;
                            ts.origin_y = ts.cy + no_x * sin_a + no_y * cos_a;
                            needs_dispatch = true;
                        }
                        RasterTransformHandle::EdgeV { right } => {
                            let sign_x = if right { 1.0_f32 } else { -1.0 };
                            let raw_hw = snap_hw + sign_x * local_dx / 2.0;
                            let new_hw = if raw_hw.abs() < 0.001 { if raw_hw <= 0.0 { -0.001 } else { 0.001 } } else { raw_hw };
                            ts.scale_x = new_hw / (ts.anchor_w as f32 / 2.0).max(0.001);
                            // Fixed edge world position (opposite edge center).
                            let wfx = ts.snap_cx - sign_x * snap_hw * cos_a;
                            let wfy = ts.snap_cy - sign_x * snap_hw * sin_a;
                            ts.cx = wfx + sign_x * new_hw * cos_a;
                            ts.cy = wfy + sign_x * new_hw * sin_a;
                            // Maintain origin's relative X position within the scaled bbox.
                            let o_dx = ts.snap_origin_x - ts.snap_cx;
                            let o_dy = ts.snap_origin_y - ts.snap_cy;
                            let o_local_x =  o_dx * cos_a + o_dy * sin_a;
                            let o_local_y = -o_dx * sin_a + o_dy * cos_a;
                            let o_norm_x = if snap_hw > 0.0 { o_local_x / snap_hw } else { 0.0 };
                            let no_x = o_norm_x * new_hw;
                            let no_y = o_local_y; // Y local coord unchanged by EdgeV
                            ts.origin_x = ts.cx + no_x * cos_a - no_y * sin_a;
                            ts.origin_y = ts.cy + no_x * sin_a + no_y * cos_a;
                            needs_dispatch = true;
                        }
                        RasterTransformHandle::Rotate => {
                            // Rotate around origin (not center).
                            let v_start = ts.drag_start_world - egui::vec2(ts.origin_x, ts.origin_y);
                            let v_now   = world_pos           - egui::vec2(ts.origin_x, ts.origin_y);
                            let a_start = v_start.y.atan2(v_start.x);
                            let a_now   = v_now.y.atan2(v_now.x);
                            let d_angle = a_now - a_start;
                            ts.angle = ts.snap_angle + d_angle;
                            // Also rotate cx/cy around the origin.
                            let ox  = ts.snap_origin_x;
                            let oy  = ts.snap_origin_y;
                            let dcx = ts.snap_cx - ox;
                            let dcy = ts.snap_cy - oy;
                            let (cos_d, sin_d) = (d_angle.cos(), d_angle.sin());
                            ts.cx = ox + dcx * cos_d - dcy * sin_d;
                            ts.cy = oy + dcx * sin_d + dcy * cos_d;
                            needs_dispatch = true;
                        }
                    }
                }
            }

            // Build pending dispatch before the borrow ends (avoid partial move issues).
            if needs_dispatch && dragged {
                let (new_w, new_h, new_x, new_y, a00, a01, a10, a11, b0, b1) =
                    Self::compute_transform_params(ts.anchor_w, ts.anchor_h, ts.cx, ts.cy, ts.scale_x, ts.scale_y, ts.angle);
                ts.transform_applied = true;
                let anchor_canvas_id  = ts.anchor_canvas_id;
                let anchor_pixels     = ts.anchor_pixels.clone();
                let anchor_w          = ts.anchor_w;
                let anchor_h          = ts.anchor_h;
                let display_canvas_id = ts.display_canvas_id;
                pending_dispatch = Some(PendingTransformDispatch {
                    anchor_canvas_id, anchor_pixels, anchor_w, anchor_h,
                    display_canvas_id, new_x, new_y, new_w, new_h,
                    a00, a01, a10, a11, b0, b1,
                    is_final_commit: false,
                });
            } else {
                pending_dispatch = None;
            }

            // --- Drag stop ---
            if drag_stopped {
                ts.active_handle = None;
            }
        }

        if let Some(p) = pending_dispatch {
            self.pending_transform_dispatch = Some(p);
        }

        // Handle drawing is deferred to render_raster_transform_overlays(), called
        // from render_content() AFTER the VelloCallback is registered, so the handles
        // appear on top of the Vello scene rather than underneath it.
    }

    fn draw_raster_transform_handles_static(
        ui: &mut egui::Ui,
        rect: egui::Rect,
        ts: &RasterTransformState,
        zoom: f32,
        pan: egui::Vec2,
    ) {
        let painter = ui.painter_at(rect);

        // World → screen
        let w2s = |wx: f32, wy: f32| -> egui::Pos2 {
            egui::pos2(
                wx * zoom + pan.x + rect.min.x,
                wy * zoom + pan.y + rect.min.y,
            )
        };

        let hw = ts.scale_x * ts.anchor_w as f32 / 2.0;
        let hh = ts.scale_y * ts.anchor_h as f32 / 2.0;
        let cos_a = ts.angle.cos();
        let sin_a = ts.angle.sin();
        let to_world = |lx: f32, ly: f32| -> (f32, f32) {
            (ts.cx + lx * cos_a - ly * sin_a, ts.cy + lx * sin_a + ly * cos_a)
        };

        // Draw bounding box outline (4 edges between corners)
        let corners_local = [(-hw, -hh), (hw, -hh), (hw, hh), (-hw, hh)];
        let corners_screen: Vec<egui::Pos2> = corners_local.iter()
            .map(|&(lx, ly)| { let (wx, wy) = to_world(lx, ly); w2s(wx, wy) })
            .collect();
        let outline_color = egui::Color32::from_rgba_unmultiplied(255, 255, 255, 200);
        let shadow_color  = egui::Color32::from_rgba_unmultiplied(0,   0,   0,   120);
        for i in 0..4 {
            let a = corners_screen[i];
            let b = corners_screen[(i + 1) % 4];
            painter.line_segment([a, b], egui::Stroke::new(2.0, shadow_color));
            painter.line_segment([a, b], egui::Stroke::new(1.0, outline_color));
        }

        // Colors
        let handle_normal  = egui::Color32::WHITE;
        let handle_hovered = egui::Color32::from_rgb(100, 180, 255); // light blue
        let handle_active  = egui::Color32::from_rgb(30,  120, 255); // bright blue

        let handle_color = |h: RasterTransformHandle| -> egui::Color32 {
            if ts.active_handle == Some(h) { handle_active }
            else if ts.hovered_handle == Some(h) { handle_hovered }
            else { handle_normal }
        };

        // Draw corner + edge handles (paired with their handle enum variant)
        let handle_pairs: [(RasterTransformHandle, (f32, f32)); 8] = [
            (RasterTransformHandle::Corner { right: false, bottom: false }, to_world(-hw, -hh)),
            (RasterTransformHandle::Corner { right: true,  bottom: false }, to_world( hw, -hh)),
            (RasterTransformHandle::Corner { right: false, bottom: true  }, to_world(-hw,  hh)),
            (RasterTransformHandle::Corner { right: true,  bottom: true  }, to_world( hw,  hh)),
            (RasterTransformHandle::EdgeH  { bottom: false }, to_world(0.0, -hh)),
            (RasterTransformHandle::EdgeH  { bottom: true  }, to_world(0.0,  hh)),
            (RasterTransformHandle::EdgeV  { right: false  }, to_world(-hw, 0.0)),
            (RasterTransformHandle::EdgeV  { right: true   }, to_world( hw, 0.0)),
        ];
        for (handle, (wx, wy)) in handle_pairs {
            let sp = w2s(wx, wy);
            let is_hover = ts.hovered_handle == Some(handle) || ts.active_handle == Some(handle);
            let size = if is_hover { 10.0 } else { 8.0 };
            let inner = if is_hover {  8.0 } else { 6.0 };
            painter.rect_filled(
                egui::Rect::from_center_size(sp, egui::vec2(size, size)),
                0.0,
                shadow_color,
            );
            painter.rect_filled(
                egui::Rect::from_center_size(sp, egui::vec2(inner, inner)),
                0.0,
                handle_color(handle),
            );
        }

        // Draw rotate handle (circle above top-center)
        let rotate_offset = 24.0 / zoom;
        let (rwx, rwy) = to_world(0.0, -hh - rotate_offset);
        let rsp = w2s(rwx, rwy);
        // Line from top-center to rotate handle
        let (tcx, tcy) = to_world(0.0, -hh);
        painter.line_segment([w2s(tcx, tcy), rsp], egui::Stroke::new(1.0, outline_color));
        let rot_hov = ts.hovered_handle == Some(RasterTransformHandle::Rotate)
            || ts.active_handle  == Some(RasterTransformHandle::Rotate);
        let rot_color = if ts.active_handle  == Some(RasterTransformHandle::Rotate) { handle_active }
            else if ts.hovered_handle == Some(RasterTransformHandle::Rotate) { handle_hovered }
            else { handle_normal };
        let rot_r = if rot_hov { 7.0 } else { 5.0 };
        painter.circle_filled(rsp, rot_r, rot_color);
        painter.circle_stroke(rsp, rot_r, egui::Stroke::new(1.5, shadow_color));

        // Draw origin handle (pivot point for rotate/scale) — a small crosshair circle.
        // origin_x/origin_y are already in world coords, use w2s directly.
        let origin_sp = w2s(ts.origin_x, ts.origin_y);
        let orig_color = if ts.hovered_handle == Some(RasterTransformHandle::Origin)
            || ts.active_handle == Some(RasterTransformHandle::Origin) { handle_hovered } else { handle_normal };
        painter.circle_filled(origin_sp, 5.0, orig_color);
        painter.circle_stroke(origin_sp, 5.0, egui::Stroke::new(1.5, shadow_color));
        let arm = 6.0;
        painter.line_segment([origin_sp - egui::vec2(arm, 0.0), origin_sp + egui::vec2(arm, 0.0)],
            egui::Stroke::new(1.0, shadow_color));
        painter.line_segment([origin_sp - egui::vec2(0.0, arm), origin_sp + egui::vec2(0.0, arm)],
            egui::Stroke::new(1.0, shadow_color));
    }

    /// Apply an affine transform to selected DCEL vertices and their connected edge control points.
    /// Reads original positions from `original_dcel` and writes transformed positions to `dcel`.
    fn apply_graph_transform(
        graph: &mut lightningbeam_core::vector_graph::VectorGraph,
        original_graph: &lightningbeam_core::vector_graph::VectorGraph,
        selected_verts: &std::collections::HashSet<lightningbeam_core::vector_graph::VertexId>,
        selected_edges: &std::collections::HashSet<lightningbeam_core::vector_graph::EdgeId>,
        affine: vello::kurbo::Affine,
    ) {
        // Transform selected vertex positions
        for &vid in selected_verts {
            let original_pos = original_graph.vertex(vid).position;
            graph.vertex_mut(vid).position = affine * original_pos;
        }

        // Transform edge curves for selected edges
        for &eid in selected_edges {
            let original_curve = original_graph.edge(eid).curve;
            let edge = graph.edge_mut(eid);
            edge.curve.p0 = affine * original_curve.p0;
            edge.curve.p1 = affine * original_curve.p1;
            edge.curve.p2 = affine * original_curve.p2;
            edge.curve.p3 = affine * original_curve.p3;
        }
    }

    // -----------------------------------------------------------------------
    // Warp tool
    // -----------------------------------------------------------------------

    fn handle_raster_warp_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use uuid::Uuid;

        // Ensure we're on a raster layer.
        let Some(layer_id) = *shared.active_layer_id else { return; };
        let is_raster = shared.action_executor.document().get_layer(&layer_id)
            .map_or(false, |l| matches!(l, lightningbeam_core::layer::AnyLayer::Raster(_)));
        if !is_raster { return; }

        let grid_cols = shared.raster_settings.warp_grid_cols.max(2);
        let grid_rows = shared.raster_settings.warp_grid_rows.max(2);

        // ---- Enter = commit, Escape = cancel, or the buttons in the tool's settings ----
        let request = shared.raster_settings.tool_request;
        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter)) || request == Some(ToolRequest::Apply);
        let escape = ui.input(|i| i.key_pressed(egui::Key::Escape)) || request == Some(ToolRequest::Cancel);

        if escape {
            if let Some(ws) = self.warp_state.take() {
                // Schedule cleanup of display canvas.
                self.pending_canvas_removal = Some(ws.display_canvas_id);
                self.painting_canvas = None;
                if ws.float_offset.is_none() {
                    self.pending_canvas_removals.push(ws.anchor_canvas_id);
                }
            }
            return;
        }

        if enter {
            if let Some(ref mut ws) = self.warp_state {
                if !ws.wants_commit {
                    ws.wants_commit = true;
                    let disp_data = Self::extract_grid_disps(&ws.control_points);
                    self.pending_warp_ops.push(PendingWarpOp::WarpApply {
                        anchor_canvas_id:  ws.anchor_canvas_id,
                        disp_buf_id:       ws.disp_buf_id,
                        display_canvas_id: ws.display_canvas_id,
                        disp_data:         Some(disp_data),
                        grid_cols:         ws.grid_cols,
                        grid_rows:         ws.grid_rows,
                        final_commit: true,
                        layer_id:     ws.layer_id,
                        time:         ws.time,
                        is_float_warp: ws.float_offset.is_some(),
                    });
                }
            }
            return;
        }

        // ---- Lazy init (first time Warp tool is active on this layer) ----
        let time = *shared.playback_time;
        let needs_init = self.warp_state.as_ref()
            .map_or(true, |ws| ws.layer_id != layer_id);

        if needs_init {
            // Clean up old state if switching layers.
            if let Some(old) = self.warp_state.take() {
                self.pending_canvas_removal = Some(old.display_canvas_id);
                self.painting_canvas = None;
            }

            // Determine anchor source: floating selection on this layer, or the keyframe.
            let float_offset: Option<(i32, i32)>;
            let anchor_canvas_id: uuid::Uuid;
            let anchor_pixels: Vec<u8>;
            let w: u32;
            let h: u32;

            if let Some(float_sel) = shared.selection.raster_floating.as_ref()
                .filter(|f| f.layer_id == layer_id)
            {
                // Warp the floating selection.
                float_offset    = Some((float_sel.x, float_sel.y));
                anchor_canvas_id = float_sel.canvas_id;
                w               = float_sel.width;
                h               = float_sel.height;
                anchor_pixels   = if float_sel.pixels.is_empty() {
                    vec![0u8; (w * h * 4) as usize]
                } else {
                    (*float_sel.pixels).clone()
                };
            } else {
                // Warp the full keyframe canvas.
                float_offset = None;
                let doc = shared.action_executor.document();
                let (kf_id, kw, kh, raw_pix) = doc.get_layer(&layer_id)
                    .and_then(|l| if let lightningbeam_core::layer::AnyLayer::Raster(rl) = l {
                        rl.keyframe_at(time).map(|kf| {
                            let expected = (kf.width * kf.height * 4) as usize;
                            let mut pix = kf.raw_pixels.clone();
                            if pix.len() != expected { pix.resize(expected, 0); }
                            (kf.id, kf.width, kf.height, pix)
                        })
                    } else { None })
                    .unwrap_or_else(|| {
                        let dw = 1920u32; let dh = 1080u32;
                        (Uuid::new_v4(), dw, dh, vec![0u8; (dw * dh * 4) as usize])
                    });
                anchor_canvas_id = kf_id;
                w               = kw;
                h               = kh;
                anchor_pixels   = raw_pix;
            }

            let display_canvas_id = Uuid::new_v4();
            let disp_buf_id       = Uuid::new_v4();

            // Build evenly-spaced control point grid in world space.
            // For a float, control points are offset by float_offset so they align with the float.
            let (ox, oy) = float_offset
                .map(|(x, y)| (x as f32, y as f32))
                .unwrap_or((0.0, 0.0));
            let num_pts = (grid_cols * grid_rows) as usize;
            let mut control_points = Vec::with_capacity(num_pts);
            for row in 0..grid_rows {
                for col in 0..grid_cols {
                    let hx = ox + col as f32 / (grid_cols - 1) as f32 * w as f32;
                    let hy = oy + row as f32 / (grid_rows - 1) as f32 * h as f32;
                    control_points.push([hx, hy, hx, hy]);
                }
            }

            // Queue GPU init.
            self.pending_warp_ops.push(PendingWarpOp::Init {
                anchor_canvas_id,
                display_canvas_id,
                disp_buf_id,
                w, h,
                anchor_pixels,
                is_liquify: false,
            });

            self.warp_state = Some(WarpState {
                layer_id,
                time,
                anchor_canvas_id,
                display_canvas_id,
                disp_buf_id,
                anchor_w: w,
                anchor_h: h,
                grid_cols,
                grid_rows,
                float_offset,
                control_points,
                active_point: None,
                hovered_point: None,
                dirty: false,
                warp_applied: false,
                wants_commit: false,
            });
        }

        // Pre-check drag states before taking the warp_state borrow.
        let drag_started = self.rsp_drag_started(response);
        let dragged      = self.rsp_dragged(response);
        let drag_stopped = self.rsp_drag_stopped(response);
        let drag_delta   = response.drag_delta() / self.zoom;

        let ws = match self.warp_state.as_mut() {
            Some(ws) => ws,
            None => return,
        };

        // Update painting_canvas each frame (in case it was cleared).
        // NOTE: Can't write to self.painting_canvas here while ws borrows self.warp_state.
        // Set painting_canvas after the ws block via a flag.

        // ---- Draw grid overlay ----
        // Use Order::Foreground so the grid renders on top of the GPU canvas paint callback.
        let rect = response.rect;
        let mut painter = ui.ctx().layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("warp_grid_overlay"),
        ));
        painter.set_clip_rect(rect);
        let to_screen = |cx: f32, cy: f32| -> egui::Pos2 {
            egui::pos2(
                rect.min.x + self.pan_offset.x + cx * self.zoom,
                rect.min.y + self.pan_offset.y + cy * self.zoom,
            )
        };
        // Horizontal lines
        for row in 0..ws.grid_rows {
            for col in 0..ws.grid_cols - 1 {
                let a = &ws.control_points[(row * ws.grid_cols + col) as usize];
                let b = &ws.control_points[(row * ws.grid_cols + col + 1) as usize];
                painter.line_segment([to_screen(a[2], a[3]), to_screen(b[2], b[3])],
                    egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(180, 180, 180, 180)));
            }
        }
        // Vertical lines
        for row in 0..ws.grid_rows - 1 {
            for col in 0..ws.grid_cols {
                let a = &ws.control_points[(row * ws.grid_cols + col) as usize];
                let b = &ws.control_points[((row + 1) * ws.grid_cols + col) as usize];
                painter.line_segment([to_screen(a[2], a[3]), to_screen(b[2], b[3])],
                    egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(180, 180, 180, 180)));
            }
        }

        // ---- Hit-test control points (hover uses current pos; drag-start uses press_origin) ----
        let hover_r = 10.0_f32;
        let mouse_screen = egui::pos2(
            rect.min.x + self.pan_offset.x + world_pos.x * self.zoom,
            rect.min.y + self.pan_offset.y + world_pos.y * self.zoom,
        );
        let mut new_hover: Option<usize> = None;
        for (i, pt) in ws.control_points.iter().enumerate() {
            let screen_pt = to_screen(pt[2], pt[3]);
            if screen_pt.distance(mouse_screen) < hover_r {
                new_hover = Some(i);
                break;
            }
        }
        ws.hovered_point = new_hover;

        // Draw control points
        for (i, pt) in ws.control_points.iter().enumerate() {
            let screen_pt = to_screen(pt[2], pt[3]);
            let (size, color) = if ws.active_point == Some(i) {
                (5.0, egui::Color32::WHITE)
            } else if ws.hovered_point == Some(i) {
                (4.0, egui::Color32::from_rgb(255, 220, 80))
            } else {
                (3.0, egui::Color32::from_rgba_unmultiplied(220, 220, 220, 200))
            };
            painter.rect_filled(egui::Rect::from_center_size(screen_pt, egui::Vec2::splat(size * 2.0)), 0.0, color);
            painter.rect_stroke(egui::Rect::from_center_size(screen_pt, egui::Vec2::splat(size * 2.0)),
                0.0, egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(60, 60, 60, 200)), egui::StrokeKind::Inside);
        }

        // ---- Drag handling ----
        if drag_started {
            // Use press_origin for hit-testing — drag_started fires after the threshold,
            // so world_pos is already offset from where the user actually clicked.
            let click_screen = ui.input(|i| i.pointer.press_origin())
                .unwrap_or_else(|| egui::pos2(mouse_screen.x, mouse_screen.y));
            ws.active_point = ws.control_points.iter().enumerate()
                .find(|(_, pt)| to_screen(pt[2], pt[3]).distance(click_screen) < hover_r)
                .map(|(i, _)| i);
        }
        if dragged {
            if let Some(idx) = ws.active_point {
                ws.control_points[idx][2] += drag_delta.x;
                ws.control_points[idx][3] += drag_delta.y;
                ws.dirty = true;
            }
        }
        if drag_stopped {
            ws.active_point = None;
        }

        // ---- Collect pending warp op data before releasing ws borrow ----
        let pending_op = if ws.dirty && !ws.wants_commit {
            ws.dirty = false;
            ws.warp_applied = true;
            let disp_data = Self::extract_grid_disps(&ws.control_points);
            Some(PendingWarpOp::WarpApply {
                anchor_canvas_id:  ws.anchor_canvas_id,
                disp_buf_id:       ws.disp_buf_id,
                display_canvas_id: ws.display_canvas_id,
                disp_data:         Some(disp_data),
                grid_cols:         ws.grid_cols,
                grid_rows:         ws.grid_rows,
                final_commit: false,
                layer_id:     ws.layer_id,
                time:         ws.time,
                is_float_warp: ws.float_offset.is_some(),
            })
        } else {
            None
        };
        let (ws_layer_id, ws_display_id, ws_float_offset) = (ws.layer_id, ws.display_canvas_id, ws.float_offset);
        let _ = ws;  // release borrow of warp_state

        // Display canvas is initialised by Init (zero-displacement apply), so it always
        // has valid content. For full-layer warp, override the layer blit unconditionally.
        // For float warp the override is done via transform_display in render_content().
        if ws_float_offset.is_none() {
            self.painting_canvas = Some((ws_layer_id, ws_display_id));
        }
        if let Some(op) = pending_op {
            self.pending_warp_ops.push(op);
            ui.ctx().request_repaint();
        }
    }

    /// Compute a per-pixel displacement map from a warp control-point grid.
    ///
    /// For each pixel (x, y) we find its fractional grid position, then bilinearly
    /// interpolate the displacements of the surrounding 4 grid points.
    /// Extract per-control-point displacements (displaced - home) from the control point array.
    /// Returns a tiny vec (grid_cols * grid_rows entries) uploaded to the GPU displacement buffer.
    /// The shader does bilinear interpolation per pixel, so no per-pixel CPU work is needed.
    fn extract_grid_disps(control_points: &[[f32; 4]]) -> Vec<[f32; 2]> {
        // The warp shader is an inverse warp: output pixel (x,y) samples source at (x+d.x, y+d.y).
        // So to make content follow the handle (forward warp), negate: d = home - displaced.
        control_points.iter()
            .map(|p| [p[0] - p[2], p[1] - p[3]])
            .collect()
    }

    // -----------------------------------------------------------------------
    // Liquify tool
    // -----------------------------------------------------------------------

    fn handle_raster_liquify_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use uuid::Uuid;

        // Ensure we're on a raster layer.
        let Some(layer_id) = *shared.active_layer_id else { return; };
        let is_raster = shared.action_executor.document().get_layer(&layer_id)
            .map_or(false, |l| matches!(l, lightningbeam_core::layer::AnyLayer::Raster(_)));
        if !is_raster { return; }

        let radius   = shared.raster_settings.liquify_radius;
        let strength = shared.raster_settings.liquify_strength;
        let mode     = shared.raster_settings.liquify_mode.as_u32();

        // ---- Enter = commit, Escape = cancel, or the buttons in the tool's settings ----
        let request = shared.raster_settings.tool_request;
        let enter  = ui.input(|i| i.key_pressed(egui::Key::Enter)) || request == Some(ToolRequest::Apply);
        let escape = ui.input(|i| i.key_pressed(egui::Key::Escape)) || request == Some(ToolRequest::Cancel);

        if escape {
            if let Some(ls) = self.liquify_state.take() {
                self.pending_canvas_removal = Some(ls.display_canvas_id);
                self.painting_canvas = None;
                if ls.float_offset.is_none() {
                    self.pending_canvas_removals.push(ls.anchor_canvas_id);
                }
            }
            return;
        }

        if enter {
            if let Some(ref mut ls) = self.liquify_state {
                if !ls.wants_commit {
                    ls.wants_commit = true;
                    self.pending_warp_ops.push(PendingWarpOp::LiquifyApply {
                        anchor_canvas_id:  ls.anchor_canvas_id,
                        disp_buf_id:       ls.disp_buf_id,
                        display_canvas_id: ls.display_canvas_id,
                        final_commit: true,
                        layer_id:     ls.layer_id,
                        time:         ls.time,
                        is_float_warp: ls.float_offset.is_some(),
                    });
                }
            }
            return;
        }

        // ---- Draw brush cursor ----
        let liq_rect  = response.rect;
        let screen_cx = liq_rect.min.x + self.pan_offset.x + world_pos.x * self.zoom;
        let screen_cy = liq_rect.min.y + self.pan_offset.y + world_pos.y * self.zoom;
        let screen_r  = radius * self.zoom;
        let painter   = ui.painter_at(liq_rect);
        let time      = ui.input(|i| i.time) as f32;
        let phase     = (time * 8.0).rem_euclid(8.0);

        let pts: Vec<egui::Pos2> = (0..64).map(|i| {
            let a = i as f32 / 64.0 * std::f32::consts::TAU;
            egui::pos2(screen_cx + a.cos() * screen_r,
                       screen_cy + a.sin() * screen_r)
        }).collect();
        Self::draw_marching_ants(&painter, &pts, phase);

        // ---- Lazy init ----
        let playhead_time = *shared.playback_time;
        let needs_init = self.liquify_state.as_ref()
            .map_or(true, |ls| ls.layer_id != layer_id);

        if needs_init {
            if let Some(old) = self.liquify_state.take() {
                self.pending_canvas_removal = Some(old.display_canvas_id);
                self.painting_canvas = None;
            }

            // Determine anchor: floating selection on this layer, or the keyframe.
            let float_offset: Option<(i32, i32)>;
            let anchor_canvas_id: uuid::Uuid;
            let anchor_pixels: Vec<u8>;
            let w: u32;
            let h: u32;

            if let Some(float_sel) = shared.selection.raster_floating.as_ref()
                .filter(|f| f.layer_id == layer_id)
            {
                float_offset     = Some((float_sel.x, float_sel.y));
                anchor_canvas_id = float_sel.canvas_id;
                w                = float_sel.width;
                h                = float_sel.height;
                anchor_pixels    = if float_sel.pixels.is_empty() {
                    vec![0u8; (w * h * 4) as usize]
                } else {
                    (*float_sel.pixels).clone()
                };
            } else {
                float_offset = None;
                let doc = shared.action_executor.document();
                let (kf_id, kw, kh, raw_pix) = doc.get_layer(&layer_id)
                    .and_then(|l| if let lightningbeam_core::layer::AnyLayer::Raster(rl) = l {
                        rl.keyframe_at(playhead_time).map(|kf| {
                            let expected = (kf.width * kf.height * 4) as usize;
                            let mut pix = kf.raw_pixels.clone();
                            if pix.len() != expected { pix.resize(expected, 0); }
                            (kf.id, kf.width, kf.height, pix)
                        })
                    } else { None })
                    .unwrap_or_else(|| {
                        let dw = 1920u32; let dh = 1080u32;
                        (Uuid::new_v4(), dw, dh, vec![0u8; (dw * dh * 4) as usize])
                    });
                anchor_canvas_id = kf_id;
                w                = kw;
                h                = kh;
                anchor_pixels    = raw_pix;
            }

            let display_canvas_id = Uuid::new_v4();
            let disp_buf_id       = Uuid::new_v4();

            self.pending_warp_ops.push(PendingWarpOp::Init {
                anchor_canvas_id,
                display_canvas_id,
                disp_buf_id,
                w, h,
                anchor_pixels,
                is_liquify: true,
            });

            self.liquify_state = Some(LiquifyState {
                layer_id,
                time: playhead_time,
                anchor_canvas_id,
                display_canvas_id,
                disp_buf_id,
                anchor_w: w,
                anchor_h: h,
                last_brush_pos: None,
                liquify_applied: false,
                wants_commit: false,
                float_offset,
            });
        }

        // Pre-check drag states before taking the liquify_state borrow.
        let drag_started_l = self.rsp_drag_started(response);
        let dragged_l      = self.rsp_dragged(response);
        let drag_stopped_l = self.rsp_drag_stopped(response);

        // Extract what we need from liquify_state and update it, then release borrow.
        // Returns (layer_id, display_id, brush_op) where brush_op is Some if we should
        // push GPU ops this frame.
        let brush_op = {
            let ls = match self.liquify_state.as_mut() {
                Some(ls) => ls,
                None => return,
            };

            let mut op: Option<(uuid::Uuid, uuid::Uuid, uuid::Uuid, u32, u32, f64)> = None;
            // (x, y, direction x, direction y)
            let mut steps: Vec<[f32; 4]> = Vec::new();

            if drag_started_l {
                ls.last_brush_pos = Some((world_pos.x, world_pos.y));
                ls.liquify_applied = true;
                op = Some((ls.anchor_canvas_id, ls.disp_buf_id, ls.display_canvas_id,
                           ls.anchor_w, ls.anchor_h, ls.time));
                steps.push([world_pos.x, world_pos.y, 0.0, 0.0]);
            } else if dragged_l {
                if let Some((lx, ly)) = ls.last_brush_pos {
                    let dx = world_pos.x - lx;
                    let dy = world_pos.y - ly;
                    let dist2 = dx * dx + dy * dy;
                    let min_step = (radius / 4.0).max(1.0);
                    if dist2 >= min_step * min_step {
                        let len = dist2.sqrt().max(0.001);
                        let (dir_x, dir_y) = (dx / len, dy / len);
                        // The pointer can go far in one frame, so step along the way
                        let count = (len / min_step).floor().min(256.0) as usize;
                        steps.extend((1..=count).map(|i| {
                            let along = min_step * i as f32;
                            [lx + dir_x * along, ly + dir_y * along, dir_x, dir_y]
                        }));
                        ls.last_brush_pos = steps.last().map(|step| (step[0], step[1]));
                        op = Some((ls.anchor_canvas_id, ls.disp_buf_id, ls.display_canvas_id,
                                   ls.anchor_w, ls.anchor_h, ls.time));
                    }
                }
            }
            if drag_stopped_l {
                ls.last_brush_pos = None;
            }
            let is_float = ls.float_offset.is_some();
            op.map(|o| (ls.layer_id, is_float, o, steps))
        };

        // For full-layer liquify: override layer blit with display canvas.
        // For float liquify: override the float blit via transform_display in render_content().
        if let Some(ls) = self.liquify_state.as_ref() {
            if ls.float_offset.is_none() {
                self.painting_canvas = Some((ls.layer_id, ls.display_canvas_id));
            }
        }

        if let Some((ls_layer_id, is_float_warp, (anchor_id, disp_buf, display_id, w, h, time), steps)) = brush_op {
            self.pending_warp_ops.extend(steps.into_iter().map(|[cx, cy, dx, dy]| PendingWarpOp::LiquifyBrushStep {
                disp_buf_id: disp_buf,
                params: crate::gpu_brush::LiquifyBrushParams {
                    cx, cy, radius, strength,
                    dx, dy, mode,
                    map_w: w, map_h: h,
                    _pad0: 0, _pad1: 0, _pad2: 0,
                },
            }));
            self.pending_warp_ops.push(PendingWarpOp::LiquifyApply {
                anchor_canvas_id:  anchor_id,
                disp_buf_id:       disp_buf,
                display_canvas_id: display_id,
                final_commit: false,
                layer_id: ls_layer_id,
                time,
                is_float_warp,
            });
            ui.ctx().request_repaint();
        }
    }

    fn handle_raster_gradient_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::actions::RasterFillAction;
        use lightningbeam_core::layer::AnyLayer;

        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        // Delegate to the vector handler when the active layer is a vector layer.
        if let Some(AnyLayer::Vector(_)) = shared.action_executor.document().get_layer(&active_layer_id) {
            return self.handle_vector_gradient_tool(ui, response, world_pos, shared, response.rect);
        }

        let drag_started = response.drag_started();
        let dragged      = response.dragged();
        let drag_stopped = response.drag_stopped();

        // ── Drag started: snapshot pixels, create GPU canvases ───────────────
        if drag_started {
            // Determine whether we're painting on the floating selection or the layer.
            // Float: gradient writes into float.canvas_id (shown by the float path).
            // Layer: gradient writes into a new display canvas shown via painting_canvas.
            let float_info = shared.selection.raster_floating.as_ref().map(|f| {
                let pixels = if f.pixels.is_empty() {
                    vec![0u8; (f.width * f.height * 4) as usize]
                } else {
                    (*f.pixels).clone()
                };
                (pixels, f.width, f.height, f.time, f.canvas_id, f.x as f32, f.y as f32, f.layer_id)
            });

            let layer_result = if float_info.is_none() {
                let doc = shared.action_executor.document();
                let r = if let Some(layer) = doc.get_layer(&active_layer_id) {
                    if let AnyLayer::Raster(rl) = layer {
                        let time = *shared.playback_time;
                        if let Some(kf) = rl.keyframe_at(time) {
                            let w = doc.width as u32;
                            let h = doc.height as u32;
                            let pixels = if kf.raw_pixels.is_empty() {
                                vec![0u8; (w * h * 4) as usize]
                            } else { kf.raw_pixels.clone() };
                            Some((pixels, w, h, kf.time))
                        } else { None }
                    } else { None }
                } else { None };
                let _ = doc;
                r
            } else { None };

            // Unpack into a common set of fields.
            let setup = if let Some((pixels, w, h, time, fid, fx, fy, flid)) = float_info {
                Some((pixels, w, h, time, flid, true, Some(fid), Some((fx, fy))))
            } else if let Some((pixels, w, h, time)) = layer_result {
                Some((pixels, w, h, time, active_layer_id, false, None, None))
            } else { None };

            if let Some((before_pixels, canvas_w, canvas_h, kf_time,
                         target_layer_id, is_float,
                         existing_display_id, float_offset)) = setup
            {
                let anchor_canvas_id  = uuid::Uuid::new_v4();
                let display_canvas_id = existing_display_id.unwrap_or_else(uuid::Uuid::new_v4);

                // Convert world drag-start to canvas-local coords.
                let (sx, sy) = if let Some((fx, fy)) = float_offset {
                    (world_pos.x - fx, world_pos.y - fy)
                } else {
                    (world_pos.x, world_pos.y)
                };

                let gpu_stops = Self::gradient_to_gpu_stops(&shared.raster_settings.gradient);
                let gradient  = &shared.raster_settings.gradient;

                self.gradient_state = Some(GradientState {
                    layer_id: target_layer_id,
                    time: kf_time,
                    start: world_pos,
                    end:   world_pos,
                    before_pixels: before_pixels.clone(),
                    canvas_w,
                    canvas_h,
                    anchor_canvas_id,
                    display_canvas_id,
                    is_float,
                    float_offset,
                });

                self.pending_gradient_op = Some(PendingGradientOp {
                    anchor_canvas_id,
                    display_canvas_id,
                    w: canvas_w,
                    h: canvas_h,
                    anchor_pixels: Some(before_pixels),
                    start_x: sx, start_y: sy,
                    end_x:   sx, end_y:   sy,
                    opacity:     shared.raster_settings.gradient_opacity,
                    extend_mode: Self::gradient_extend_to_u32(gradient.extend),
                    kind:        Self::gradient_kind_to_u32(gradient.kind),
                    stops:       gpu_stops,
                });

                // For layer gradient show a separate display canvas via painting_canvas.
                // For float gradient the float's own canvas_id IS display_canvas_id
                // and is already shown by the float rendering path.
                if !is_float {
                    self.painting_canvas = Some((target_layer_id, display_canvas_id));
                }
                ui.ctx().request_repaint();
            }
        }

        // ── Dragged: update end point, queue GPU dispatch ─────────────────────
        // Skip on the same frame as drag_started — that block already queued the initial
        // GPU op with anchor_pixels = Some(...).  Overwriting it here would lose the upload.
        if dragged && !drag_started {
            if let Some(ref mut gs) = self.gradient_state {
                gs.end = world_pos;
            }
            if let Some(ref gs) = self.gradient_state {
                let gradient = &shared.raster_settings.gradient;
                // Convert world coords to canvas-local (subtract float offset if needed).
                let to_local = |v: egui::Vec2| -> (f32, f32) {
                    if let Some((fx, fy)) = gs.float_offset {
                        (v.x - fx, v.y - fy)
                    } else {
                        (v.x, v.y)
                    }
                };
                let (sx, sy) = to_local(gs.start);
                let (ex, ey) = to_local(gs.end);
                self.pending_gradient_op = Some(PendingGradientOp {
                    anchor_canvas_id:  gs.anchor_canvas_id,
                    display_canvas_id: gs.display_canvas_id,
                    w: gs.canvas_w,
                    h: gs.canvas_h,
                    anchor_pixels: None,  // already on GPU
                    start_x: sx, start_y: sy,
                    end_x:   ex, end_y:   ey,
                    opacity:     shared.raster_settings.gradient_opacity,
                    extend_mode: Self::gradient_extend_to_u32(gradient.extend),
                    kind:        Self::gradient_kind_to_u32(gradient.kind),
                    stops:       Self::gradient_to_gpu_stops(gradient),
                });
                ui.ctx().request_repaint();
            }
        }

        // ── Drag stopped: commit ──────────────────────────────────────────────
        if drag_stopped {
            if let Some(ref mut gs) = self.gradient_state {
                gs.end = world_pos;
            }
            if let Some(ref gs) = self.gradient_state {
                let after_pixels = Self::compute_gradient_pixels(gs, shared);
                if gs.is_float {
                    // Update the float's pixel buffer in place.
                    // The float's GPU canvas (display_canvas_id) already shows the result.
                    if let Some(ref mut float) = shared.selection.raster_floating {
                        float.pixels = std::sync::Arc::new(after_pixels);
                    }
                } else {
                    let action = RasterFillAction::new(
                        gs.layer_id, gs.time,
                        gs.before_pixels.clone(), after_pixels,
                        gs.canvas_w, gs.canvas_h,
                    ).with_description("Gradient Fill");
                    let _ = shared.action_executor.execute(Box::new(action));
                }
            }
            if let Some(gs) = self.gradient_state.take() {
                // Always remove the anchor canvas (temporary scratch).
                // For layer gradient, also remove the display canvas.
                // For float gradient, display_canvas_id IS the float's canvas — keep it.
                if gs.is_float {
                    self.pending_canvas_removal = Some(gs.anchor_canvas_id);
                } else {
                    self.pending_canvas_removal = Some(gs.display_canvas_id);
                    // Anchor leaks here (pre-existing behaviour); acceptable for now.
                }
            }
            self.painting_canvas = None;
        }

        // Keep painting_canvas pointing at the display canvas each frame (layer gradient only).
        if let Some(ref gs) = self.gradient_state {
            if !gs.is_float {
                self.painting_canvas = Some((gs.layer_id, gs.display_canvas_id));
            }
        }

        // Draw direction line overlay.
        if let Some(ref gs) = self.gradient_state {
            let zoom = self.zoom;
            let pan  = self.pan_offset;
            let world_to_screen = |v: egui::Vec2| egui::pos2(v.x * zoom + pan.x, v.y * zoom + pan.y);
            let p0 = world_to_screen(gs.start);
            let p1 = world_to_screen(gs.end);
            let painter = ui.painter();
            painter.line_segment(
                [p0, p1],
                egui::Stroke::new(1.5, egui::Color32::WHITE),
            );
            painter.circle_filled(p0, 5.0, egui::Color32::WHITE);
            painter.circle_filled(p1, 5.0, egui::Color32::WHITE);
            painter.circle_stroke(p0, 5.0, egui::Stroke::new(1.0, egui::Color32::DARK_GRAY));
            painter.circle_stroke(p1, 5.0, egui::Stroke::new(1.0, egui::Color32::DARK_GRAY));
        }
    }

    fn gradient_extend_to_u32(extend: lightningbeam_core::gradient::GradientExtend) -> u32 {
        use lightningbeam_core::gradient::GradientExtend;
        match extend {
            GradientExtend::Pad     => 0,
            GradientExtend::Reflect => 1,
            GradientExtend::Repeat  => 2,
        }
    }

    fn gradient_kind_to_u32(kind: lightningbeam_core::gradient::GradientType) -> u32 {
        use lightningbeam_core::gradient::GradientType;
        match kind {
            GradientType::Linear => 0,
            GradientType::Radial => 1,
        }
    }

    /// Convert gradient stops to GPU-ready form (sRGB u8 → linear f32).
    fn gradient_to_gpu_stops(gradient: &lightningbeam_core::gradient::ShapeGradient) -> Vec<crate::gpu_brush::GpuGradientStop> {
        gradient.stops.iter().map(|s| {
            crate::gpu_brush::GpuGradientStop::from_srgb_u8(
                s.position, s.color.r, s.color.g, s.color.b, s.color.a,
            )
        }).collect()
    }

    /// Compute gradient-filled pixel buffer (CPU), respecting active selection.
    ///
    /// All blending is done in linear premultiplied space to match the GPU shader.
    fn compute_gradient_pixels(gs: &GradientState, shared: &SharedPaneState) -> Vec<u8> {
        let w = gs.canvas_w;
        let h = gs.canvas_h;
        let gradient = &shared.raster_settings.gradient;
        let opacity  = shared.raster_settings.gradient_opacity;

        // Selection confinement (not applicable to float — the float IS the selection).
        let sel = if gs.is_float { None } else { shared.selection.raster_selection.as_ref() };

        // Convert world start/end to canvas-local coords (subtract float offset if any).
        let (start_x, start_y) = if let Some((fx, fy)) = gs.float_offset {
            (gs.start.x - fx, gs.start.y - fy)
        } else {
            (gs.start.x, gs.start.y)
        };
        let (end_x, end_y) = if let Some((fx, fy)) = gs.float_offset {
            (gs.end.x - fx, gs.end.y - fy)
        } else {
            (gs.end.x, gs.end.y)
        };

        let dx = end_x - start_x;
        let dy = end_y - start_y;
        let len2 = dx * dx + dy * dy;
        let is_radial = gradient.kind == lightningbeam_core::gradient::GradientType::Radial;

        // sRGB ↔ linear helpers (match gpu_brush.rs).
        let srgb_to_linear = |c: f32| -> f32 {
            if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
        };
        let linear_to_srgb = |c: f32| -> f32 {
            let c = c.clamp(0.0, 1.0);
            if c <= 0.0031308 { c * 12.92 } else { 1.055 * c.powf(1.0 / 2.4) - 0.055 }
        };

        let mut out = gs.before_pixels.clone();

        for py in 0..h {
            for px in 0..w {
                let idx = ((py * w + px) * 4) as usize;

                let cx_f = px as f32 + 0.5;
                let cy_f = py as f32 + 0.5;
                let t_raw = if is_radial {
                    // Radial: center at start point, radius = |end-start|.
                    let radius = len2.sqrt();
                    if radius < 0.5 { 0.0f32 } else {
                        let pdx = cx_f - start_x;
                        let pdy = cy_f - start_y;
                        (pdx * pdx + pdy * pdy).sqrt() / radius
                    }
                } else {
                    // Linear: project pixel centre onto gradient axis.
                    if len2 < 1.0 { 0.0f32 } else {
                        let fx = cx_f - start_x;
                        let fy = cy_f - start_y;
                        (fx * dx + fy * dy) / len2
                    }
                };

                let t = gradient.apply_extend(t_raw);
                let [gr, gg, gb, ga] = gradient.eval(t);

                // Selection confinement.
                if let Some(s) = sel {
                    if !s.contains_pixel(px as i32, py as i32) {
                        continue;
                    }
                }

                // Effective alpha: gradient alpha × tool opacity (straight-alpha [0,1]).
                let a = ga as f32 / 255.0 * opacity;

                // Convert gradient RGB from sRGB straight-alpha to linear straight-alpha.
                let gr_lin = srgb_to_linear(gr as f32 / 255.0);
                let gg_lin = srgb_to_linear(gg as f32 / 255.0);
                let gb_lin = srgb_to_linear(gb as f32 / 255.0);

                // Source pixel: sRGB premultiplied bytes → linear premultiplied floats.
                // (upload() does the same conversion for the GPU anchor canvas.)
                let src_r_lin = srgb_to_linear(out[idx]     as f32 / 255.0);
                let src_g_lin = srgb_to_linear(out[idx + 1] as f32 / 255.0);
                let src_b_lin = srgb_to_linear(out[idx + 2] as f32 / 255.0);
                let src_a     = out[idx + 3] as f32 / 255.0;

                // Alpha-over in linear premultiplied space (matches GPU shader exactly).
                let out_a       = a + src_a * (1.0 - a);
                let out_r_lin   = gr_lin * a + src_r_lin * (1.0 - a);
                let out_g_lin   = gg_lin * a + src_g_lin * (1.0 - a);
                let out_b_lin   = gb_lin * a + src_b_lin * (1.0 - a);

                // Convert linear premultiplied → sRGB premultiplied bytes.
                out[idx]     = (linear_to_srgb(out_r_lin) * 255.0 + 0.5) as u8;
                out[idx + 1] = (linear_to_srgb(out_g_lin) * 255.0 + 0.5) as u8;
                out[idx + 2] = (linear_to_srgb(out_b_lin) * 255.0 + 0.5) as u8;
                out[idx + 3] = (out_a * 255.0).clamp(0.0, 255.0) as u8;
            }
        }

        out
    }

    /// Handle the Gradient tool when the active layer is a vector layer.
    ///
    /// Drag start→end across a face to set its gradient angle. On release the
    /// current gradient settings (stops, kind, extend) are applied via
    /// `SetFillPaintAction`, which records an undo entry.
    fn handle_vector_gradient_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
        rect: egui::Rect,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::vector_graph::FillId;

        let Some(layer_id) = *shared.active_layer_id else { return };

        // ── Drag started: pick the face under the click origin ───────────────
        if response.drag_started() {
            let click_world = ui
                .input(|i| i.pointer.press_origin())
                .map(|p| {
                    let rel = p - rect.min - self.pan_offset;
                    egui::Vec2::new(rel.x / self.zoom, rel.y / self.zoom)
                })
                .unwrap_or(world_pos);

            let doc = shared.action_executor.document();
            let Some(AnyLayer::Vector(vl)) = doc.get_layer(&layer_id) else { return };
            let Some(kf) = vl.keyframe_at(*shared.playback_time) else { return };

            let point = vello::kurbo::Point::new(click_world.x as f64, click_world.y as f64);
            let fill_id = match kf.graph.find_fill_at_point(point) {
                Some(fid) => fid,
                None => return, // No fill at this point
            };

            if kf.graph.fill(fill_id).deleted { return; }

            // If the clicked fill is already selected, apply to all selected fills;
            // otherwise apply only to the clicked fill.
            let fill_ids: Vec<FillId> = if shared.selection.selected_fills().contains(&fill_id) {
                shared.selection.selected_fills().iter().cloned().collect()
            } else {
                vec![fill_id]
            };

            self.vector_gradient_state = Some(VectorGradientState {
                layer_id,
                time: *shared.playback_time,
                fill_ids,
                start: click_world,
                end:   click_world,
            });
        }

        // ── Dragged: update end point ─────────────────────────────────────────
        if let Some(ref mut gs) = self.vector_gradient_state {
            if response.dragged() {
                gs.end = world_pos;
            }
        }

        // ── Drag stopped: commit gradient ─────────────────────────────────────
        if response.drag_stopped() {
            if let Some(gs) = self.vector_gradient_state.take() {
                let dx = gs.end.x - gs.start.x;
                let dy = gs.end.y - gs.start.y;
                // Tiny / no drag → keep the angle stored in the current gradient settings.
                let angle = if dx.abs() < 0.5 && dy.abs() < 0.5 {
                    shared.raster_settings.gradient.angle
                } else {
                    dy.atan2(dx).to_degrees()
                };

                let gradient = lightningbeam_core::gradient::ShapeGradient {
                    kind:   shared.raster_settings.gradient.kind,
                    stops:  shared.raster_settings.gradient.stops.clone(),
                    angle,
                    extend: shared.raster_settings.gradient.extend,
                    start_world: Some((gs.start.x as f64, gs.start.y as f64)),
                    end_world:   Some((gs.end.x as f64, gs.end.y as f64)),
                };

                use lightningbeam_core::actions::SetFillPaintAction;
                let action = SetFillPaintAction::gradient(
                    gs.layer_id, gs.time, gs.fill_ids, Some(gradient),
                );
                if let Err(e) = shared.action_executor.execute(Box::new(action)) {
                    eprintln!("Vector gradient fill: {e}");
                }
            }
        }
    }

    fn handle_transform_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        // Raster floating selection on a raster layer → raster transform path.
        if let Some(active_id) = *shared.active_layer_id {
            let is_raster = shared.action_executor.document().get_layer(&active_id)
                .map_or(false, |l| matches!(l, AnyLayer::Raster(_)));
            if is_raster && shared.selection.raster_floating.is_some() {
                return self.handle_raster_transform_tool(ui, response, world_pos, shared);
            }
        }

        // Check if we have an active layer
        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        // Check layer type - support VectorLayer (with selection) and VideoLayer (visible clip at playback time)
        let is_vector_layer;
        let is_video_layer;
        {
            let active_layer = match shared.action_executor.document().get_layer(&active_layer_id) {
                Some(layer) => layer,
                None => return,
            };

            is_vector_layer = matches!(active_layer, AnyLayer::Vector(_));
            is_video_layer = matches!(active_layer, AnyLayer::Video(_));
        }

        // For vector layers, need a selection to transform
        // For video layers, transform the visible clip at playback time
        // Any other layer type (raster, text, group), or a vector layer with nothing selected,
        // transforms the layer AS A WHOLE via its own Layer::transform.
        if !is_video_layer && (!is_vector_layer || shared.selection.is_empty()) {
            self.handle_transform_layer(ui, response, world_pos, active_layer_id, shared);
            return;
        }

        // Block transforming a clip instance that's mid motion-tween (on an in-between
        // frame) — it would silently insert a keyframe and disturb the tween.
        if is_vector_layer {
            let locked = match shared.action_executor.document().get_layer(&active_layer_id) {
                Some(AnyLayer::Vector(vl)) => shared.selection.clip_instances().iter().any(|id| {
                    vl.layer.animation_data.is_object_tweened_at(*id, *shared.playback_time)
                }),
                _ => false,
            };
            if locked {
                return;
            }
        }

        let point = Point::new(world_pos.x as f64, world_pos.y as f64);

        // For video layers, transform the visible clip at playback time (no selection needed)
        if is_video_layer {
            self.handle_transform_video_clip(ui, response, point, &active_layer_id, shared);
            return;
        }

        // For vector layers with DCEL selection, use DCEL-specific transform path
        if shared.selection.has_geometry_selection() {
            self.handle_transform_graph(ui, response, point, &active_layer_id, shared);
            return;
        }

        // For vector layers: single object uses rotated bbox, multiple objects use axis-aligned bbox
        let total_selected = shared.selection.clip_instances().len();
        if total_selected == 1 {
            // Single object - rotated bounding box
            self.handle_transform_single_object(ui, response, point, &active_layer_id, shared);
        } else {
            // Multiple objects - axis-aligned bounding box
            // Calculate combined bounding box for handle hit testing
            let mut combined_bbox: Option<vello::kurbo::Rect> = None;

            // Get immutable reference just for bbox calculation
            if let Some(AnyLayer::Vector(vector_layer)) = shared.action_executor.document().get_layer(&active_layer_id) {
                // TODO: DCEL - shape instance bbox calculation disabled during migration
                // (was: get_shape_in_keyframe to compute combined bbox for shape instances)

                // Calculate bounding box for clip instances
                for &clip_id in shared.selection.clip_instances() {
                    if let Some(clip_instance) = vector_layer.clip_instances.iter().find(|ci| ci.id == clip_id) {
                        // Calculate clip-local time
                        let start_secs = shared.action_executor.document().tempo_map().beats_to_seconds(clip_instance.timeline_start).seconds_to_f64();
                        let clip_time = ((*shared.playback_time - start_secs) * clip_instance.playback_speed) + clip_instance.trim_start.raw();

                        // Get dynamic clip bounds from content at current time
                        use vello::kurbo::Rect as KurboRect;
                        let clip_bbox = if let Some(vector_clip) = shared.action_executor.document().get_vector_clip(&clip_instance.clip_id) {
                            vector_clip.calculate_content_bounds(shared.action_executor.document(), clip_time)
                        } else if let Some(video_clip) = shared.action_executor.document().get_video_clip(&clip_instance.clip_id) {
                            KurboRect::new(0.0, 0.0, video_clip.width, video_clip.height)
                        } else {
                            continue; // Clip not found or is audio
                        };

                        println!("Multi-object clip bbox: clip_id={}, bbox=({:.1}, {:.1}, {:.1}, {:.1}), size={:.1}x{:.1}",
                                 clip_instance.clip_id, clip_bbox.x0, clip_bbox.y0, clip_bbox.x1, clip_bbox.y1,
                                 clip_bbox.width(), clip_bbox.height());

                        // Apply clip instance transform
                        let clip_transform = clip_instance.transform.to_affine();

                        println!("  Transform: x={}, y={}, scale_x={}, scale_y={}, rotation={}",
                                 clip_instance.transform.x, clip_instance.transform.y,
                                 clip_instance.transform.scale_x, clip_instance.transform.scale_y,
                                 clip_instance.transform.rotation);
                        let transformed_bbox = clip_transform.transform_rect_bbox(clip_bbox);

                        combined_bbox = Some(match combined_bbox {
                            None => transformed_bbox,
                            Some(existing) => existing.union(transformed_bbox),
                        });
                    }
                }
            }

            let bbox = match combined_bbox {
                Some(b) => b,
                None => return,
            };

            // Set cursor based on hovering over handles
            let tolerance = 10.0;
            if let Some(mode) = Self::hit_test_transform_handle(point, bbox, tolerance) {
                use lightningbeam_core::tool::TransformMode;
                let cursor = match mode {
                    TransformMode::ScaleCorner { origin } => {
                        // Determine which corner based on origin
                        if (origin.x - bbox.x0).abs() < 0.1 && (origin.y - bbox.y0).abs() < 0.1 {
                            egui::CursorIcon::ResizeNwSe // Top-left
                        } else if (origin.x - bbox.x1).abs() < 0.1 && (origin.y - bbox.y0).abs() < 0.1 {
                            egui::CursorIcon::ResizeNeSw // Top-right
                        } else if (origin.x - bbox.x1).abs() < 0.1 && (origin.y - bbox.y1).abs() < 0.1 {
                            egui::CursorIcon::ResizeNwSe // Bottom-right
                        } else {
                            egui::CursorIcon::ResizeNeSw // Bottom-left
                        }
                    }
                    TransformMode::ScaleEdge { axis, .. } => {
                        use lightningbeam_core::tool::Axis;
                        match axis {
                            Axis::Horizontal => egui::CursorIcon::ResizeHorizontal,
                            Axis::Vertical => egui::CursorIcon::ResizeVertical,
                        }
                    }
                    TransformMode::Rotate { .. } => egui::CursorIcon::AllScroll,
                    TransformMode::Skew { axis, .. } => {
                        use lightningbeam_core::tool::Axis;
                        // Use Move cursor to indicate skew
                        match axis {
                            Axis::Horizontal => egui::CursorIcon::ResizeHorizontal,
                            Axis::Vertical => egui::CursorIcon::ResizeVertical,
                        }
                    }
                };
                ui.ctx().set_cursor_icon(cursor);
            }

            // Mouse down: check if clicking on a handle
            if self.rsp_drag_started(response) || self.rsp_clicked(response) {
                let tolerance = 10.0; // Click tolerance in world space

                if let Some(mode) = Self::hit_test_transform_handle(point, bbox, tolerance) {
                // Store original transforms of all selected objects (shape instances and clip instances)
                use std::collections::HashMap;
                let mut original_transforms = HashMap::new();

                if let Some(AnyLayer::Vector(vector_layer)) = shared.action_executor.document().get_layer(&active_layer_id) {
                    // TODO: DCEL - shape instance transform storage disabled during migration
                    // (was: get_shape_in_keyframe for each selected shape instance)

                    // Store clip instance transforms
                    for &clip_id in shared.selection.clip_instances() {
                        if let Some(clip_instance) = vector_layer.clip_instances.iter().find(|ci| ci.id == clip_id) {
                            original_transforms.insert(clip_id, clip_instance.transform.clone());
                        }
                    }
                }

                println!("=== TRANSFORM START ===");
                println!("Mode: {:?}", mode);
                println!("Bbox: x0={:.1}, y0={:.1}, x1={:.1}, y1={:.1}", bbox.x0, bbox.y0, bbox.x1, bbox.y1);
                println!("Start mouse: ({:.1}, {:.1})", point.x, point.y);

                *shared.tool_state = ToolState::Transforming {
                    mode,
                    original_transforms,
                    pivot: bbox.center(),
                    start_mouse: point,
                    current_mouse: point,
                    original_bbox: bbox,  // Store the bbox at start of transform
                };
            }
        }

            // Mouse drag: update current mouse position and apply transforms
            if self.rsp_dragged(response) {
                if let ToolState::Transforming { mode, original_transforms, pivot, start_mouse, original_bbox, .. } = shared.tool_state.clone() {
                    // Update current mouse position
                    *shared.tool_state = ToolState::Transforming {
                        mode,
                        original_transforms: original_transforms.clone(),
                        pivot,
                        start_mouse,
                        current_mouse: point,
                        original_bbox,
                    };

                    // Get mutable access to layer to apply transform preview
                    if let Some(layer) = shared.action_executor.document_mut().get_layer_mut(&active_layer_id) {
                        if let AnyLayer::Vector(vector_layer) = layer {
                            Self::apply_transform_preview(
                                vector_layer,
                                &mode,
                                &original_transforms,
                                pivot,
                                start_mouse,
                                point,
                                original_bbox,
                                *shared.playback_time,
                            );
                        }
                    }
                }
            }

            // Mouse up: finalize transform
            if self.rsp_drag_stopped(response) || (self.rsp_any_released(ui) && matches!(shared.tool_state, ToolState::Transforming { .. })) {
                if let ToolState::Transforming { original_transforms, .. } = shared.tool_state.clone() {
                    use std::collections::HashMap;
                    use lightningbeam_core::actions::TransformClipInstancesAction;

                    let mut clip_instance_transforms = HashMap::new();

                    // Get current transforms and pair with originals
                    if let Some(AnyLayer::Vector(vector_layer)) = shared.action_executor.document().get_layer(&active_layer_id) {
                        for (object_id, original) in original_transforms {
                            if let Some(clip_instance) = vector_layer.clip_instances.iter().find(|ci| ci.id == object_id) {
                                let new_transform = clip_instance.transform.clone();
                                clip_instance_transforms.insert(object_id, (original, new_transform));
                            }
                        }
                    }

                    // Create action for clip instances
                    if !clip_instance_transforms.is_empty() {
                        let action = TransformClipInstancesAction::new(active_layer_id, *shared.playback_time, clip_instance_transforms);
                        shared.pending_actions.push(Box::new(action));
                    }

                    *shared.tool_state = ToolState::Idle;
                }
            }
        } // End of multi-object else block
    }

    /// Handle transform tool for a single object with rotated bounding box
    fn handle_transform_single_object(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        point: vello::kurbo::Point,
        active_layer_id: &uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::tool::ToolState;
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Affine;

        // Get the single selected object (either shape instance or clip instance)
        let object_id = if let Some(&id) = shared.selection.clip_instances().iter().next() {
            id
        } else {
            return; // No selection, shouldn't happen
        };

        // Calculate rotated bounding box corners
        let (local_bbox, world_corners, obj_transform, transform) = {
            if let Some(AnyLayer::Vector(vector_layer)) = shared.action_executor.document().get_layer(&active_layer_id) {
                // TODO: DCEL - shape instance bbox for single-object transform disabled during migration
                // Try clip instance
                if let Some(clip_instance) = vector_layer.clip_instances.iter().find(|ci| ci.id == object_id) {
                    // Calculate clip-local time
                    let start_secs = shared.action_executor.document().tempo_map().beats_to_seconds(clip_instance.timeline_start).seconds_to_f64();
                    let clip_time = ((*shared.playback_time - start_secs) * clip_instance.playback_speed) + clip_instance.trim_start.raw();

                    // Get dynamic clip bounds from content at current time
                    let local_bbox = if let Some(vector_clip) = shared.action_executor.document().get_vector_clip(&clip_instance.clip_id) {
                        vector_clip.calculate_content_bounds(shared.action_executor.document(), clip_time)
                    } else if let Some(video_clip) = shared.action_executor.document().get_video_clip(&clip_instance.clip_id) {
                        vello::kurbo::Rect::new(0.0, 0.0, video_clip.width, video_clip.height)
                    } else {
                        return; // Clip not found or is audio
                    };

                    println!("Single-object clip bbox: clip_id={}, bbox=({:.1}, {:.1}, {:.1}, {:.1}), size={:.1}x{:.1}",
                             clip_instance.clip_id, local_bbox.x0, local_bbox.y0, local_bbox.x1, local_bbox.y1,
                             local_bbox.width(), local_bbox.height());

                    let local_corners = [
                        vello::kurbo::Point::new(local_bbox.x0, local_bbox.y0),
                        vello::kurbo::Point::new(local_bbox.x1, local_bbox.y0),
                        vello::kurbo::Point::new(local_bbox.x1, local_bbox.y1),
                        vello::kurbo::Point::new(local_bbox.x0, local_bbox.y1),
                    ];

                    // Clip instances don't have skew, so transform is simpler
                    let obj_transform = Affine::translate((clip_instance.transform.x, clip_instance.transform.y))
                        * Affine::rotate(clip_instance.transform.rotation.to_radians())
                        * Affine::scale_non_uniform(clip_instance.transform.scale_x, clip_instance.transform.scale_y);

                    let world_corners: Vec<vello::kurbo::Point> = local_corners
                        .iter()
                        .map(|&p| obj_transform * p)
                        .collect();

                    (local_bbox, world_corners, obj_transform, clip_instance.transform.clone())
                } else {
                    return;
                }
            } else if let Some(AnyLayer::Video(video_layer)) = shared.action_executor.document().get_layer(&active_layer_id) {
                // Handle Video layer clip instance
                if let Some(clip_instance) = video_layer.clip_instances.iter().find(|ci| ci.id == object_id) {
                    // Get video clip dimensions for bounding box
                    let local_bbox = if let Some(video_clip) = shared.action_executor.document().get_video_clip(&clip_instance.clip_id) {
                        vello::kurbo::Rect::new(0.0, 0.0, video_clip.width, video_clip.height)
                    } else {
                        return; // Video clip not found
                    };

                    let local_corners = [
                        vello::kurbo::Point::new(local_bbox.x0, local_bbox.y0),
                        vello::kurbo::Point::new(local_bbox.x1, local_bbox.y0),
                        vello::kurbo::Point::new(local_bbox.x1, local_bbox.y1),
                        vello::kurbo::Point::new(local_bbox.x0, local_bbox.y1),
                    ];

                    // Video clip instances use the same transform as vector clip instances
                    let obj_transform = Affine::translate((clip_instance.transform.x, clip_instance.transform.y))
                        * Affine::rotate(clip_instance.transform.rotation.to_radians())
                        * Affine::scale_non_uniform(clip_instance.transform.scale_x, clip_instance.transform.scale_y);

                    let world_corners: Vec<vello::kurbo::Point> = local_corners
                        .iter()
                        .map(|&p| obj_transform * p)
                        .collect();

                    (local_bbox, world_corners, obj_transform, clip_instance.transform.clone())
                } else {
                    return;
                }
            } else {
                return;
            }
        };

        // === Calculate ALL handle positions once (shared by cursor and click logic) ===
        let tolerance = 15.0;

        // Edge midpoints
        let edge_midpoints = [
            vello::kurbo::Point::new((world_corners[0].x + world_corners[1].x) / 2.0, (world_corners[0].y + world_corners[1].y) / 2.0),
            vello::kurbo::Point::new((world_corners[1].x + world_corners[2].x) / 2.0, (world_corners[1].y + world_corners[2].y) / 2.0),
            vello::kurbo::Point::new((world_corners[2].x + world_corners[3].x) / 2.0, (world_corners[2].y + world_corners[3].y) / 2.0),
            vello::kurbo::Point::new((world_corners[3].x + world_corners[0].x) / 2.0, (world_corners[3].y + world_corners[0].y) / 2.0),
        ];

        // Rotation handle position
        let rotation_rad = transform.rotation.to_radians();
        let cos_r = rotation_rad.cos();
        let sin_r = rotation_rad.sin();
        let rotation_handle_offset = 20.0;
        let top_center = edge_midpoints[0];
        let offset_x = -(-rotation_handle_offset) * sin_r;
        let offset_y = -rotation_handle_offset * cos_r;
        let rotation_handle_pos = vello::kurbo::Point::new(top_center.x + offset_x, top_center.y + offset_y);

        // === Set cursor based on hover (using the same handle positions) ===
        if point.distance(rotation_handle_pos) < tolerance {
            ui.ctx().set_cursor_icon(egui::CursorIcon::AllScroll); // 4-way arrows for rotation
        } else {
            let mut hovering_handle = false;

            // Check corner handles with correct diagonal cursors
            for (idx, corner) in world_corners.iter().enumerate() {
                if point.distance(*corner) < tolerance {
                    ui.ctx().set_cursor_icon(corner_resize_cursor(idx));
                    hovering_handle = true;
                    break;
                }
            }

            // Check edge handles (midpoints are ordered top, right, bottom, left)
            if !hovering_handle {
                for (idx, edge_pos) in edge_midpoints.iter().enumerate() {
                    if point.distance(*edge_pos) < tolerance {
                        ui.ctx().set_cursor_icon(edge_resize_cursor(idx));
                        hovering_handle = true;
                        break;
                    }
                }
            }

            // Check for skew (hovering over edge but not near handles)
            if !hovering_handle {
                let skew_tolerance = tolerance * 1.5;

                // Check each edge
                for i in 0..4 {
                    let start = world_corners[i];
                    let end = world_corners[(i + 1) % 4];
                    let edge_midpoint = edge_midpoints[i];

                    // Calculate distance from point to line segment
                    let edge_vec = end - start;
                    let point_vec = point - start;
                    let edge_length = edge_vec.hypot();

                    if edge_length > 0.0 {
                        // Project point onto line segment
                        let t = (point_vec.x * edge_vec.x + point_vec.y * edge_vec.y) / (edge_length * edge_length);

                        // Check if projection is within segment bounds
                        if t > 0.0 && t < 1.0 {
                            let closest_point = start + edge_vec * t;
                            let distance = point.distance(closest_point);

                            // Check if close to edge but not near corner or midpoint handles
                            if distance < skew_tolerance {
                                let near_corner = point.distance(start) < tolerance || point.distance(end) < tolerance;
                                let near_midpoint = point.distance(edge_midpoint) < tolerance;

                                if !near_corner && !near_midpoint {
                                    // Show skew cursor
                                    let cursor = match i {
                                        0 | 2 => egui::CursorIcon::ResizeHorizontal, // Top/Bottom edges
                                        1 | 3 => egui::CursorIcon::ResizeVertical,   // Right/Left edges
                                        _ => egui::CursorIcon::Default,
                                    };
                                    ui.ctx().set_cursor_icon(cursor);
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        // === Mouse down: hit test handles (using the same handle positions and order as cursor logic) ===
        let should_start_transform = (self.rsp_drag_started(response) || self.rsp_clicked(response))
            || (matches!(*shared.tool_state, ToolState::Idle) && self.rsp_primary_down(ui) && response.hovered());

        if should_start_transform && matches!(*shared.tool_state, ToolState::Idle) {
            // Check rotation handle (same as cursor logic)
            if point.distance(rotation_handle_pos) < tolerance {

                // Start rotation around the visual center of the shape
                // Calculate local center
                let local_center = vello::kurbo::Point::new(
                    (local_bbox.x0 + local_bbox.x1) / 2.0,
                    (local_bbox.y0 + local_bbox.y1) / 2.0,
                );

                // Transform to world space to get the visual center
                let visual_center = obj_transform * local_center;

                use std::collections::HashMap;
                let mut original_transforms = HashMap::new();
                original_transforms.insert(object_id, transform.clone());

                *shared.tool_state = ToolState::Transforming {
                    mode: lightningbeam_core::tool::TransformMode::Rotate { center: visual_center },
                    original_transforms,
                    pivot: visual_center,
                    start_mouse: point,
                    current_mouse: point,
                    original_bbox: vello::kurbo::Rect::new(local_bbox.x0, local_bbox.y0, local_bbox.x1, local_bbox.y1),
                };
                return;
            }

            // Check corner handles
            for (idx, corner) in world_corners.iter().enumerate() {
                if point.distance(*corner) < tolerance {
                    // Get opposite corner in local space
                    let opposite_idx = (idx + 2) % 4;

                    use std::collections::HashMap;
                    let mut original_transforms = HashMap::new();
                    original_transforms.insert(object_id, transform.clone());

                    *shared.tool_state = ToolState::Transforming {
                        mode: lightningbeam_core::tool::TransformMode::ScaleCorner {
                            origin: world_corners[opposite_idx],
                        },
                        original_transforms,
                        pivot: world_corners[opposite_idx],
                        start_mouse: point,
                        current_mouse: point,
                        original_bbox: vello::kurbo::Rect::new(local_bbox.x0, local_bbox.y0, local_bbox.x1, local_bbox.y1),
                    };
                    return;
                }
            }

            // Check edge handles
            for (idx, edge_pos) in edge_midpoints.iter().enumerate() {
                if point.distance(*edge_pos) < tolerance {
                    use std::collections::HashMap;
                    use lightningbeam_core::tool::Axis;

                    let mut original_transforms = HashMap::new();
                    original_transforms.insert(object_id, transform.clone());

                    // Determine axis and opposite edge
                    let (axis, opposite_edge) = match idx {
                        0 => (Axis::Vertical, edge_midpoints[2]),   // Top -> opposite is Bottom
                        1 => (Axis::Horizontal, edge_midpoints[3]), // Right -> opposite is Left
                        2 => (Axis::Vertical, edge_midpoints[0]),   // Bottom -> opposite is Top
                        3 => (Axis::Horizontal, edge_midpoints[1]), // Left -> opposite is Right
                        _ => unreachable!(),
                    };

                    *shared.tool_state = ToolState::Transforming {
                        mode: lightningbeam_core::tool::TransformMode::ScaleEdge {
                            axis,
                            origin: opposite_edge,
                        },
                        original_transforms,
                        pivot: opposite_edge,
                        start_mouse: point,
                        current_mouse: point,
                        original_bbox: vello::kurbo::Rect::new(local_bbox.x0, local_bbox.y0, local_bbox.x1, local_bbox.y1),
                    };
                    return;
                }
            }

            // Check for skew (same logic as cursor hover)
            let skew_tolerance = tolerance * 1.5;
            for i in 0..4 {
                let start = world_corners[i];
                let end = world_corners[(i + 1) % 4];
                let edge_midpoint = edge_midpoints[i];

                let edge_vec = end - start;
                let point_vec = point - start;
                let edge_length = edge_vec.hypot();

                if edge_length > 0.0 {
                    let t = (point_vec.x * edge_vec.x + point_vec.y * edge_vec.y) / (edge_length * edge_length);

                    if t > 0.0 && t < 1.0 {
                        let closest_point = start + edge_vec * t;
                        let distance = point.distance(closest_point);

                        if distance < skew_tolerance {
                            let near_corner = point.distance(start) < tolerance || point.distance(end) < tolerance;
                            let near_midpoint = point.distance(edge_midpoint) < tolerance;

                            if !near_corner && !near_midpoint {
                                use std::collections::HashMap;
                                use lightningbeam_core::tool::Axis;

                                let mut original_transforms = HashMap::new();
                                original_transforms.insert(object_id, transform.clone());

                                // Determine skew axis and origin
                                let (axis, opposite_edge) = match i {
                                    0 => (Axis::Horizontal, edge_midpoints[2]), // Top edge
                                    1 => (Axis::Vertical, edge_midpoints[3]),   // Right edge
                                    2 => (Axis::Horizontal, edge_midpoints[0]), // Bottom edge
                                    3 => (Axis::Vertical, edge_midpoints[1]),   // Left edge
                                    _ => unreachable!(),
                                };

                                *shared.tool_state = ToolState::Transforming {
                                    mode: lightningbeam_core::tool::TransformMode::Skew {
                                        axis,
                                        origin: opposite_edge,
                                    },
                                    original_transforms,
                                    pivot: opposite_edge,
                                    start_mouse: point,
                                    current_mouse: point,
                                    original_bbox: vello::kurbo::Rect::new(local_bbox.x0, local_bbox.y0, local_bbox.x1, local_bbox.y1),
                                };
                                return;
                            }
                        }
                    }
                }
            }
        }

        // Mouse drag: apply transform in local space
        if self.rsp_dragged(response) {
            if let ToolState::Transforming { mode, original_transforms, start_mouse, current_mouse: _, .. } = shared.tool_state.clone() {
                // Update current mouse
                if let ToolState::Transforming { mode, original_transforms, pivot, start_mouse, original_bbox, current_mouse: _ } = shared.tool_state.clone() {
                    *shared.tool_state = ToolState::Transforming {
                        mode,
                        original_transforms: original_transforms.clone(),
                        pivot,
                        start_mouse,
                        current_mouse: point,
                        original_bbox,
                    };
                }

                // Apply transform in LOCAL space (much simpler!)
                if let Some(layer) = shared.action_executor.document_mut().get_layer_mut(active_layer_id) {
                    if let AnyLayer::Vector(vector_layer) = layer {
                        if let Some(original) = original_transforms.get(&object_id) {
                            match mode {
                                lightningbeam_core::tool::TransformMode::ScaleCorner { origin } => {
                                    // Use ORIGINAL transform to avoid numerical issues when scale is small
                                    let original_transform = Affine::translate((original.x, original.y))
                                        * Affine::rotate(original.rotation.to_radians())
                                        * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                    let inv_original_transform = original_transform.inverse();

                                    // Transform mouse positions to local space using original transform
                                    let local_start = inv_original_transform * start_mouse;
                                    let local_current = inv_original_transform * point;
                                    let local_origin = inv_original_transform * origin;

                                    // Calculate scale in local space
                                    let start_dx = local_start.x - local_origin.x;
                                    let start_dy = local_start.y - local_origin.y;
                                    let current_dx = local_current.x - local_origin.x;
                                    let current_dy = local_current.y - local_origin.y;

                                    let scale_x = if start_dx.abs() > 0.001 {
                                        current_dx / start_dx
                                    } else {
                                        1.0
                                    };

                                    let scale_y = if start_dy.abs() > 0.001 {
                                        current_dy / start_dy
                                    } else {
                                        1.0
                                    };

                                    // Calculate new scale values
                                    let new_scale_x = original.scale_x * scale_x;
                                    let new_scale_y = original.scale_y * scale_y;

                                    // Clamp to minimum absolute value while preserving sign (for flipping)
                                    const MIN_SCALE: f64 = 0.01;
                                    let new_scale_x = if new_scale_x.abs() < MIN_SCALE {
                                        MIN_SCALE * new_scale_x.signum()
                                    } else {
                                        new_scale_x
                                    };
                                    let new_scale_y = if new_scale_y.abs() < MIN_SCALE {
                                        MIN_SCALE * new_scale_y.signum()
                                    } else {
                                        new_scale_y
                                    };

                                    // To keep the opposite corner fixed, we need to adjust position
                                    // Transform the origin point with OLD transform
                                    let old_transform = Affine::translate((original.x, original.y))
                                        * Affine::rotate(original.rotation.to_radians())
                                        * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                    let world_origin_before = old_transform * local_origin;

                                    // Transform the origin point with NEW transform (new scale)
                                    let new_transform = Affine::translate((original.x, original.y))
                                        * Affine::rotate(original.rotation.to_radians())
                                        * Affine::scale_non_uniform(new_scale_x, new_scale_y);
                                    let world_origin_after = new_transform * local_origin;

                                    // Adjust position to keep origin fixed
                                    let pos_offset_x = world_origin_before.x - world_origin_after.x;
                                    let pos_offset_y = world_origin_before.y - world_origin_after.y;

                                    // Apply scale and position adjustment
                                    vector_layer.modify_object_internal(&object_id, |obj| {
                                        obj.transform.scale_x = new_scale_x;
                                        obj.transform.scale_y = new_scale_y;
                                        obj.transform.x = original.x + pos_offset_x;
                                        obj.transform.y = original.y + pos_offset_y;
                                        obj.transform.rotation = original.rotation;
                                    });
                                }
                                lightningbeam_core::tool::TransformMode::Rotate { center } => {
                                    // Calculate rotation angle change
                                    let start_vec = start_mouse - center;
                                    let current_vec = point - center;

                                    let start_angle = start_vec.y.atan2(start_vec.x);
                                    let current_angle = current_vec.y.atan2(current_vec.x);
                                    let delta_angle = (current_angle - start_angle).to_degrees();

                                    // Calculate the visual center of the shape in world space (before rotation)
                                    let local_center = vello::kurbo::Point::new(
                                        (local_bbox.x0 + local_bbox.x1) / 2.0,
                                        (local_bbox.y0 + local_bbox.y1) / 2.0,
                                    );

                                    // Transform local center to world space with ORIGINAL transform
                                    let original_transform = Affine::translate((original.x, original.y))
                                        * Affine::rotate(original.rotation.to_radians())
                                        * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                    let world_center_before = original_transform * local_center;

                                    // Now with NEW rotation
                                    let new_rotation = original.rotation + delta_angle;
                                    let new_transform = Affine::translate((original.x, original.y))
                                        * Affine::rotate(new_rotation.to_radians())
                                        * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                    let world_center_after = new_transform * local_center;

                                    // Adjust position to keep the center fixed
                                    let pos_offset_x = world_center_before.x - world_center_after.x;
                                    let pos_offset_y = world_center_before.y - world_center_after.y;

                                    vector_layer.modify_object_internal(&object_id, |obj| {
                                        obj.transform.rotation = new_rotation;
                                        obj.transform.x = original.x + pos_offset_x;
                                        obj.transform.y = original.y + pos_offset_y;
                                        obj.transform.scale_x = original.scale_x;
                                        obj.transform.scale_y = original.scale_y;
                                    });
                                }
                                lightningbeam_core::tool::TransformMode::ScaleEdge { axis, origin } => {
                                    // Similar to corner scaling, but only scale along one axis
                                    let original_transform = Affine::translate((original.x, original.y))
                                        * Affine::rotate(original.rotation.to_radians())
                                        * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                    let inv_original_transform = original_transform.inverse();

                                    let local_start = inv_original_transform * start_mouse;
                                    let local_current = inv_original_transform * point;
                                    let local_origin = inv_original_transform * origin;

                                    use lightningbeam_core::tool::Axis;
                                    let (new_scale_x, new_scale_y) = match axis {
                                        Axis::Horizontal => {
                                            // Scale along X axis only
                                            let start_dx = local_start.x - local_origin.x;
                                            let current_dx = local_current.x - local_origin.x;
                                            let scale_x = if start_dx.abs() > 0.001 {
                                                current_dx / start_dx
                                            } else {
                                                1.0
                                            };
                                            let new_scale_x = original.scale_x * scale_x;
                                            const MIN_SCALE: f64 = 0.01;
                                            let new_scale_x = if new_scale_x.abs() < MIN_SCALE {
                                                MIN_SCALE * new_scale_x.signum()
                                            } else {
                                                new_scale_x
                                            };
                                            (new_scale_x, original.scale_y)
                                        }
                                        Axis::Vertical => {
                                            // Scale along Y axis only
                                            let start_dy = local_start.y - local_origin.y;
                                            let current_dy = local_current.y - local_origin.y;
                                            let scale_y = if start_dy.abs() > 0.001 {
                                                current_dy / start_dy
                                            } else {
                                                1.0
                                            };
                                            let new_scale_y = original.scale_y * scale_y;
                                            const MIN_SCALE: f64 = 0.01;
                                            let new_scale_y = if new_scale_y.abs() < MIN_SCALE {
                                                MIN_SCALE * new_scale_y.signum()
                                            } else {
                                                new_scale_y
                                            };
                                            (original.scale_x, new_scale_y)
                                        }
                                    };

                                    // Keep opposite edge fixed
                                    let old_transform = Affine::translate((original.x, original.y))
                                        * Affine::rotate(original.rotation.to_radians())
                                        * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                    let world_origin_before = old_transform * local_origin;

                                    let new_transform = Affine::translate((original.x, original.y))
                                        * Affine::rotate(original.rotation.to_radians())
                                        * Affine::scale_non_uniform(new_scale_x, new_scale_y);
                                    let world_origin_after = new_transform * local_origin;

                                    let pos_offset_x = world_origin_before.x - world_origin_after.x;
                                    let pos_offset_y = world_origin_before.y - world_origin_after.y;

                                    vector_layer.modify_object_internal(&object_id, |obj| {
                                        obj.transform.scale_x = new_scale_x;
                                        obj.transform.scale_y = new_scale_y;
                                        obj.transform.x = original.x + pos_offset_x;
                                        obj.transform.y = original.y + pos_offset_y;
                                        obj.transform.rotation = original.rotation;
                                    });
                                }
                                lightningbeam_core::tool::TransformMode::Skew { axis, origin } => {
                                    // TODO: DCEL - skew transform for shape instances disabled during migration
                                    // (was: get_shape_in_keyframe to get bbox, compute skew angle, modify_object_internal)
                                    let _ = (axis, origin);
                                }
                            }
                        }
                    } else if let AnyLayer::Video(video_layer) = layer {
                        // Handle Video layer clip instances
                        if let Some(clip_instance) = video_layer.clip_instances.iter_mut().find(|ci| ci.id == object_id) {
                            if let Some(original) = original_transforms.get(&object_id) {
                                match mode {
                                    lightningbeam_core::tool::TransformMode::ScaleCorner { origin } => {
                                        let original_transform = Affine::translate((original.x, original.y))
                                            * Affine::rotate(original.rotation.to_radians())
                                            * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                        let inv_original_transform = original_transform.inverse();

                                        let local_start = inv_original_transform * start_mouse;
                                        let local_current = inv_original_transform * point;
                                        let local_origin = inv_original_transform * origin;

                                        let start_dx = local_start.x - local_origin.x;
                                        let start_dy = local_start.y - local_origin.y;
                                        let current_dx = local_current.x - local_origin.x;
                                        let current_dy = local_current.y - local_origin.y;

                                        let scale_x = if start_dx.abs() > 0.001 { current_dx / start_dx } else { 1.0 };
                                        let scale_y = if start_dy.abs() > 0.001 { current_dy / start_dy } else { 1.0 };

                                        let new_scale_x = original.scale_x * scale_x;
                                        let new_scale_y = original.scale_y * scale_y;

                                        const MIN_SCALE: f64 = 0.01;
                                        let new_scale_x = if new_scale_x.abs() < MIN_SCALE { MIN_SCALE * new_scale_x.signum() } else { new_scale_x };
                                        let new_scale_y = if new_scale_y.abs() < MIN_SCALE { MIN_SCALE * new_scale_y.signum() } else { new_scale_y };

                                        let old_transform = Affine::translate((original.x, original.y))
                                            * Affine::rotate(original.rotation.to_radians())
                                            * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                        let world_origin_before = old_transform * local_origin;

                                        let new_transform = Affine::translate((original.x, original.y))
                                            * Affine::rotate(original.rotation.to_radians())
                                            * Affine::scale_non_uniform(new_scale_x, new_scale_y);
                                        let world_origin_after = new_transform * local_origin;

                                        let pos_offset_x = world_origin_before.x - world_origin_after.x;
                                        let pos_offset_y = world_origin_before.y - world_origin_after.y;

                                        clip_instance.transform.scale_x = new_scale_x;
                                        clip_instance.transform.scale_y = new_scale_y;
                                        clip_instance.transform.x = original.x + pos_offset_x;
                                        clip_instance.transform.y = original.y + pos_offset_y;
                                        clip_instance.transform.rotation = original.rotation;
                                    }
                                    lightningbeam_core::tool::TransformMode::Rotate { center } => {
                                        let start_vec = start_mouse - center;
                                        let current_vec = point - center;
                                        let start_angle = start_vec.y.atan2(start_vec.x);
                                        let current_angle = current_vec.y.atan2(current_vec.x);
                                        let delta_angle = (current_angle - start_angle).to_degrees();

                                        let local_center = vello::kurbo::Point::new(
                                            (local_bbox.x0 + local_bbox.x1) / 2.0,
                                            (local_bbox.y0 + local_bbox.y1) / 2.0,
                                        );

                                        let original_transform = Affine::translate((original.x, original.y))
                                            * Affine::rotate(original.rotation.to_radians())
                                            * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                        let world_center_before = original_transform * local_center;

                                        let new_rotation = original.rotation + delta_angle;
                                        let new_transform = Affine::translate((original.x, original.y))
                                            * Affine::rotate(new_rotation.to_radians())
                                            * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                        let world_center_after = new_transform * local_center;

                                        let pos_offset_x = world_center_before.x - world_center_after.x;
                                        let pos_offset_y = world_center_before.y - world_center_after.y;

                                        clip_instance.transform.rotation = new_rotation;
                                        clip_instance.transform.x = original.x + pos_offset_x;
                                        clip_instance.transform.y = original.y + pos_offset_y;
                                        clip_instance.transform.scale_x = original.scale_x;
                                        clip_instance.transform.scale_y = original.scale_y;
                                    }
                                    lightningbeam_core::tool::TransformMode::ScaleEdge { axis, origin } => {
                                        let original_transform = Affine::translate((original.x, original.y))
                                            * Affine::rotate(original.rotation.to_radians())
                                            * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                        let inv_original_transform = original_transform.inverse();

                                        let local_start = inv_original_transform * start_mouse;
                                        let local_current = inv_original_transform * point;
                                        let local_origin = inv_original_transform * origin;

                                        use lightningbeam_core::tool::Axis;
                                        let (new_scale_x, new_scale_y) = match axis {
                                            Axis::Horizontal => {
                                                let start_dx = local_start.x - local_origin.x;
                                                let current_dx = local_current.x - local_origin.x;
                                                let scale_x = if start_dx.abs() > 0.001 { current_dx / start_dx } else { 1.0 };
                                                let new_scale_x = original.scale_x * scale_x;
                                                const MIN_SCALE: f64 = 0.01;
                                                let new_scale_x = if new_scale_x.abs() < MIN_SCALE { MIN_SCALE * new_scale_x.signum() } else { new_scale_x };
                                                (new_scale_x, original.scale_y)
                                            }
                                            Axis::Vertical => {
                                                let start_dy = local_start.y - local_origin.y;
                                                let current_dy = local_current.y - local_origin.y;
                                                let scale_y = if start_dy.abs() > 0.001 { current_dy / start_dy } else { 1.0 };
                                                let new_scale_y = original.scale_y * scale_y;
                                                const MIN_SCALE: f64 = 0.01;
                                                let new_scale_y = if new_scale_y.abs() < MIN_SCALE { MIN_SCALE * new_scale_y.signum() } else { new_scale_y };
                                                (original.scale_x, new_scale_y)
                                            }
                                        };

                                        let old_transform = Affine::translate((original.x, original.y))
                                            * Affine::rotate(original.rotation.to_radians())
                                            * Affine::scale_non_uniform(original.scale_x, original.scale_y);
                                        let world_origin_before = old_transform * local_origin;

                                        let new_transform = Affine::translate((original.x, original.y))
                                            * Affine::rotate(original.rotation.to_radians())
                                            * Affine::scale_non_uniform(new_scale_x, new_scale_y);
                                        let world_origin_after = new_transform * local_origin;

                                        let pos_offset_x = world_origin_before.x - world_origin_after.x;
                                        let pos_offset_y = world_origin_before.y - world_origin_after.y;

                                        clip_instance.transform.scale_x = new_scale_x;
                                        clip_instance.transform.scale_y = new_scale_y;
                                        clip_instance.transform.x = original.x + pos_offset_x;
                                        clip_instance.transform.y = original.y + pos_offset_y;
                                        clip_instance.transform.rotation = original.rotation;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
            }
        }

        // Mouse up: finalize
        if self.rsp_drag_stopped(response) || (self.rsp_any_released(ui) && matches!(shared.tool_state, ToolState::Transforming { .. })) {
            if let ToolState::Transforming { original_transforms, .. } = shared.tool_state.clone() {
                use std::collections::HashMap;
                use lightningbeam_core::actions::TransformClipInstancesAction;

                let mut clip_instance_transforms = HashMap::new();

                if let Some(AnyLayer::Vector(vector_layer)) = shared.action_executor.document().get_layer(&active_layer_id) {
                    for (obj_id, original) in original_transforms {
                        if let Some(clip_instance) = vector_layer.clip_instances.iter().find(|ci| ci.id == obj_id) {
                            clip_instance_transforms.insert(obj_id, (original, clip_instance.transform.clone()));
                        }
                    }
                } else if let Some(AnyLayer::Video(video_layer)) = shared.action_executor.document().get_layer(&active_layer_id) {
                    for (obj_id, original) in original_transforms {
                        if let Some(clip_instance) = video_layer.clip_instances.iter().find(|ci| ci.id == obj_id) {
                            clip_instance_transforms.insert(obj_id, (original, clip_instance.transform.clone()));
                        }
                    }
                }

                // Create action for clip instances
                if !clip_instance_transforms.is_empty() {
                    let action = TransformClipInstancesAction::new(*active_layer_id, *shared.playback_time, clip_instance_transforms);
                    shared.pending_actions.push(Box::new(action));
                }

                *shared.tool_state = ToolState::Idle;
            }
        }
    }

    /// Transform a whole layer via its own `Layer::transform` (position / rotation / scale),
    /// pivoting about the document centre to match the renderer. Draws a bounding box with corner
    /// (scale) and rotation handles, previews the drag live, and commits a `TransformLayerAction`
    /// on release. Skew isn't exposed here yet; an existing non-zero skew is preserved.
    fn handle_transform_layer(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        layer_id: uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        let point = Point::new(world_pos.x as f64, world_pos.y as f64);
        let time = *shared.playback_time;

        // Content bbox (raster uses its keyframe dims; everything else the document bounds) and
        // the layer's current transform.
        let (doc_w, doc_h) = {
            let d = shared.action_executor.document();
            (d.width, d.height)
        };
        let (content_w, content_h, cur_transform, raster_keyframe_id) = {
            let doc = shared.action_executor.document();
            let Some(layer) = doc.get_layer(&layer_id) else { return };
            match layer {
                // Raster: transform the active cel (per-keyframe) — its dims and its transform.
                AnyLayer::Raster(rl) => match rl.keyframe_at(time) {
                    Some(kf) => (kf.width as f64, kf.height as f64, kf.transform.clone(), Some(kf.id)),
                    None => (doc_w, doc_h, layer.layer().transform.clone(), None),
                },
                _ => (doc_w, doc_h, layer.layer().transform.clone(), None),
            }
        };

        // Tween lock: don't edit a transform mid-tween (the handles would show the interpolated
        // pose but writes would hit the start cel / a spurious keyframe). Raster locks inside a
        // motion-tween span; other layers lock on a curve in-between frame.
        if let Some(layer) = shared.action_executor.document().get_layer(&layer_id) {
            let locked = match layer {
                AnyLayer::Raster(rl) => rl.is_transform_tweened_at(time),
                _ => layer.layer().animation_data.is_object_tweened_at(layer_id, time),
            };
            if locked {
                return;
            }
        }

        let cx = doc_w / 2.0;
        let cy = doc_h / 2.0;
        let obj_affine = cur_transform.to_affine_about_center(cx, cy);
        let corners: Vec<Point> = [
            Point::new(0.0, 0.0),
            Point::new(content_w, 0.0),
            Point::new(content_w, content_h),
            Point::new(0.0, content_h),
        ]
        .iter()
        .map(|&p| obj_affine * p)
        .collect();
        let visual_center = obj_affine * Point::new(content_w / 2.0, content_h / 2.0);
        let top_mid = corners[0].midpoint(corners[1]);
        let up = {
            let d = top_mid - visual_center;
            let l = d.hypot();
            if l > 1e-6 { d / l } else { Point::new(0.0, -1.0) - Point::ZERO }
        };
        let rot_offset = 30.0 / self.zoom.max(0.1) as f64;
        let rot_handle = top_mid + up * rot_offset;

        // --- Draw handles (foreground painter so they sit over the GPU canvas) ---
        if let Some(rect) = self.last_viewport_rect {
            let mut painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                ui.id().with(("layer_transform_handles", layer_id)),
            ));
            painter.set_clip_rect(rect);
            let w2s = |p: Point| {
                egui::pos2(
                    rect.min.x + self.pan_offset.x + p.x as f32 * self.zoom,
                    rect.min.y + self.pan_offset.y + p.y as f32 * self.zoom,
                )
            };
            let blue = egui::Color32::from_rgb(0, 120, 255);
            let s: Vec<egui::Pos2> = corners.iter().map(|&p| w2s(p)).collect();
            for i in 0..4 {
                painter.line_segment([s[i], s[(i + 1) % 4]], egui::Stroke::new(1.5, blue));
            }
            for &c in &s {
                painter.rect_filled(egui::Rect::from_center_size(c, egui::vec2(8.0, 8.0)), 1.0, blue);
                painter.rect_stroke(egui::Rect::from_center_size(c, egui::vec2(8.0, 8.0)), 1.0, egui::Stroke::new(1.0, egui::Color32::WHITE), egui::StrokeKind::Middle);
            }
            let rh = w2s(rot_handle);
            painter.line_segment([w2s(top_mid), rh], egui::Stroke::new(1.5, blue));
            painter.circle_filled(rh, 5.0, blue);
            painter.circle_stroke(rh, 5.0, egui::Stroke::new(1.0, egui::Color32::WHITE));
        }

        let tol = 12.0 / self.zoom.max(0.1) as f64;

        // --- Cursor feedback: open hand over the layer, closed hand while dragging, resize on the
        // corners, four-way over the rotate handle. Setting a non-default icon here takes priority
        // over the tool's own cursor.
        let cursor = if let Some(drag) = self.layer_transform_drag.as_ref().filter(|d| d.layer_id == layer_id) {
            match drag.handle {
                LayerTransformHandle::Rotate => egui::CursorIcon::AllScroll,
                _ => egui::CursorIcon::Grabbing,
            }
        } else if point.distance(rot_handle) < tol {
            egui::CursorIcon::AllScroll
        } else if let Some((i, _)) = corners.iter().enumerate().find(|(_, c)| point.distance(**c) < tol) {
            corner_resize_cursor(i)
        } else if point_in_quad(&corners, point) {
            egui::CursorIcon::Grab
        } else {
            egui::CursorIcon::Grab // still transform mode: keep the open hand, not an arrow
        };
        ui.ctx().set_cursor_icon(cursor);

        // --- Active drag: preview live, commit on release ---
        if self.layer_transform_drag.as_ref().map(|d| d.layer_id) == Some(layer_id) {
            let drag = self.layer_transform_drag.as_ref().unwrap();
            let kf_id = drag.raster_keyframe_id;
            let new_t = Self::compute_layer_transform(drag, point, cx, cy);
            Self::apply_layer_or_cel_transform(shared, layer_id, kf_id, &new_t);
            if self.rsp_any_released(ui) || response.drag_stopped() {
                let drag = self.layer_transform_drag.take().unwrap();
                if new_t != drag.original {
                    // Restore the original so the action's execute is the single source of truth.
                    Self::apply_layer_or_cel_transform(shared, layer_id, kf_id, &drag.original);
                    let action: Box<dyn lightningbeam_core::action::Action> = if let Some(kf_id) = kf_id {
                        Box::new(lightningbeam_core::actions::SetRasterKeyframeTransformAction::new(
                            layer_id, kf_id, drag.original.clone(), new_t,
                        ))
                    } else {
                        Box::new(lightningbeam_core::actions::TransformLayerAction::new(
                            layer_id, time, drag.original.clone(), new_t,
                        ))
                    };
                    shared.pending_actions.push(action);
                }
            }
            return;
        }

        // --- Begin a drag on mouse-down over a handle ---
        let start = self.rsp_drag_started(response)
            || (self.rsp_primary_down(ui) && response.hovered()
                && matches!(*shared.tool_state, lightningbeam_core::tool::ToolState::Idle));
        if start {
            let handle = if point.distance(rot_handle) < tol {
                Some((LayerTransformHandle::Rotate, visual_center))
            } else if let Some((i, _)) = corners.iter().enumerate().find(|(_, c)| point.distance(**c) < tol) {
                Some((LayerTransformHandle::Corner(i), corners[(i + 2) % 4]))
            } else if point_in_quad(&corners, point) {
                Some((LayerTransformHandle::Move, visual_center))
            } else {
                None
            };
            if let Some((handle, pivot)) = handle {
                self.layer_transform_drag = Some(LayerTransformDrag {
                    layer_id,
                    raster_keyframe_id,
                    handle,
                    start_mouse: point,
                    original: cur_transform,
                    pivot,
                });
            }
        }
    }

    /// Create + pose bones on the active armature group (Bone tool). Draws the skeleton overlay,
    /// hit-tests joints/tips/bodies, and drives a self-contained drag lifecycle:
    /// - drag from empty space → create a **root** bone (joint = press point, tip follows mouse);
    /// - `Shift`+drag from a bone's tip → extrude a **child** bone;
    /// - drag from a bone (tip or body) → **pose** it (rotate about its joint), which keyframes at
    ///   the current time via `TransformBoneAction`.
    ///
    /// Phase 2a: bones only draw + animate; they don't deform the layers inside the group yet.
    fn handle_bone_tool(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::object::Transform;
        use lightningbeam_core::skeleton::Bone;
        use std::collections::HashMap;
        use vello::kurbo::{Affine, Point};

        let point = Point::new(world_pos.x as f64, world_pos.y as f64);
        let time = *shared.playback_time;

        // The Bone tool operates on the active layer, which must be a group (the armature). A plain
        // group with no skeleton is fine — the first bone auto-creates one.
        let Some(group_id) = *shared.active_layer_id else { return };
        let has_skeleton = {
            let doc = shared.action_executor.document();
            match doc.get_layer(&group_id) {
                Some(AnyLayer::Group(_)) => true,
                _ => return,
            }
        };
        let _ = has_skeleton;

        // Snapshot the bones and their posed world transforms this frame.
        let (bones, world): (Vec<Bone>, HashMap<uuid::Uuid, Affine>) = {
            let doc = shared.action_executor.document();
            match doc.get_layer(&group_id) {
                Some(AnyLayer::Group(g)) => match &g.skeleton {
                    Some(skel) => (
                        skel.bones.clone(),
                        skel.compute_world(time, &g.layer.animation_data),
                    ),
                    None => (Vec::new(), HashMap::new()),
                },
                _ => (Vec::new(), HashMap::new()),
            }
        };

        let joint_of = |b: &Bone| world.get(&b.id).map(|w| *w * Point::ZERO).unwrap_or(Point::ZERO);
        let tip_of = |b: &Bone| world.get(&b.id).map(|w| *w * b.local_tip()).unwrap_or(Point::ZERO);
        let tol = 10.0 / self.zoom.max(0.1) as f64;

        // Corner hints (drawn by the stage). Content depends on whether the armature has bones yet.
        self.stage_hints = if bones.is_empty() {
            vec!["Drag: new root bone".to_string()]
        } else {
            vec![
                "Drag empty: new root bone".to_string(),
                "Drag bone: pose (rotate)".to_string(),
                "Shift + drag tip: new child bone".to_string(),
            ]
        };

        // The overlay (skeleton, previews) is drawn every frame from the persistent render path in
        // `render_bone_overlay`, so it stays visible even with the cursor off-stage.

        // --- Active drag: preview above; commit on release ---
        if self.bone_drag.as_ref().map(|d| d.group_id) == Some(group_id) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            if self.rsp_any_released(ui) || response.drag_stopped() {
                let drag = self.bone_drag.take().unwrap();
                match drag.kind {
                    BoneDragKind::CreateRoot => {
                        let v = point - drag.joint;
                        let len = v.hypot();
                        if len >= tol {
                            let rest = Transform {
                                x: drag.joint.x,
                                y: drag.joint.y,
                                rotation: v.y.atan2(v.x).to_degrees(),
                                ..Transform::default()
                            };
                            let bone = Bone::new("Bone", None, rest, len);
                            let action = lightningbeam_core::actions::BoneCreateAction::new(group_id, bone);
                            self.selected_bone = Some((group_id, action.bone_id()));
                            shared.pending_actions.push(Box::new(action));
                        }
                    }
                    BoneDragKind::CreateChild { parent_id } => {
                        let v = point - drag.joint;
                        let len = v.hypot();
                        if len >= tol {
                            // Parent world angle (so the child's rest is relative to the parent joint).
                            let parent_world_angle = world
                                .get(&parent_id)
                                .map(|w| { let c = w.as_coeffs(); c[1].atan2(c[0]) })
                                .unwrap_or(0.0);
                            let parent_len =
                                bones.iter().find(|b| b.id == parent_id).map(|b| b.length).unwrap_or(0.0);
                            let world_angle = v.y.atan2(v.x);
                            let rest = Transform {
                                // Child joint sits at the parent's tip: (parent_len, 0) in parent space.
                                x: parent_len,
                                y: 0.0,
                                rotation: (world_angle - parent_world_angle).to_degrees(),
                                ..Transform::default()
                            };
                            let bone = Bone::new("Bone", Some(parent_id), rest, len);
                            let action = lightningbeam_core::actions::BoneCreateAction::new(group_id, bone);
                            self.selected_bone = Some((group_id, action.bone_id()));
                            shared.pending_actions.push(Box::new(action));
                        }
                    }
                    BoneDragKind::Pose { bone_id, old_local, start_angle } => {
                        let cur_angle = (point.y - drag.joint.y).atan2(point.x - drag.joint.x);
                        let delta_deg = (cur_angle - start_angle).to_degrees();
                        if delta_deg.abs() > 1e-3 {
                            let mut new_local = old_local.clone();
                            new_local.rotation = old_local.rotation + delta_deg;
                            let action = lightningbeam_core::actions::TransformBoneAction::new(
                                group_id, bone_id, time, old_local, new_local,
                            );
                            shared.pending_actions.push(Box::new(action));
                        }
                    }
                }
            }
            return;
        }

        // --- Cursor feedback + begin a drag on mouse-down ---
        // Nearest bone tip (for pose / child-extrude) and nearest bone body (for pose).
        let hit_tip = bones.iter().find(|b| point.distance(tip_of(b)) < tol).map(|b| b.id);
        let hit_body = bones.iter().find(|b| {
            let j = joint_of(b);
            let t = tip_of(b);
            point.distance(j) < tol || dist_point_segment(point, j, t) < tol
        }).map(|b| b.id);

        let shift_held = ui.input(|i| i.modifiers.shift);
        let over_bone = hit_tip.is_some() || hit_body.is_some();
        ui.ctx().set_cursor_icon(if over_bone && shift_held {
            // Shift over a bone → extrude a child bone.
            egui::CursorIcon::Copy
        } else if over_bone {
            egui::CursorIcon::Grab
        } else {
            egui::CursorIcon::Crosshair
        });

        let start = self.rsp_drag_started(response)
            || (self.rsp_primary_down(ui)
                && response.hovered()
                && matches!(*shared.tool_state, lightningbeam_core::tool::ToolState::Idle));
        if !start {
            return;
        }

        if shift_held {
            // Extrude a child bone from a tip (falls back to the nearest bone's tip).
            if let Some(parent_id) = hit_tip.or(hit_body) {
                let parent_tip = bones.iter().find(|b| b.id == parent_id).map(|b| tip_of(b)).unwrap_or(point);
                self.bone_drag = Some(BoneDrag {
                    group_id,
                    joint: parent_tip,
                    kind: BoneDragKind::CreateChild { parent_id },
                });
                return;
            }
        }

        if let Some(bone_id) = hit_body.or(hit_tip) {
            // Pose the bone: rotate it about its joint. Guard against posing an in-between (tweened)
            // frame, which would splice a spurious keyframe into the tween.
            let tweened = {
                let doc = shared.action_executor.document();
                matches!(doc.get_layer(&group_id), Some(AnyLayer::Group(g))
                    if g.layer.animation_data.is_object_tweened_at(bone_id, time))
            };
            self.selected_bone = Some((group_id, bone_id));
            if tweened {
                return;
            }
            let joint = bones.iter().find(|b| b.id == bone_id).map(|b| joint_of(b)).unwrap_or(point);
            let old_local = {
                let doc = shared.action_executor.document();
                match doc.get_layer(&group_id) {
                    Some(AnyLayer::Group(g)) => g
                        .skeleton
                        .as_ref()
                        .map(|s| s.local_posed(bone_id, time, &g.layer.animation_data))
                        .unwrap_or_default(),
                    _ => Transform::default(),
                }
            };
            let start_angle = (point.y - joint.y).atan2(point.x - joint.x);
            self.bone_drag = Some(BoneDrag {
                group_id,
                joint,
                kind: BoneDragKind::Pose { bone_id, old_local, start_angle },
            });
        } else {
            // Empty space: start a root bone.
            self.bone_drag = Some(BoneDrag {
                group_id,
                joint: point,
                kind: BoneDragKind::CreateRoot,
            });
        }
    }

    /// Draw the bone-tool overlay every frame from the persistent render path (so it stays visible
    /// with the cursor off-stage): the skeleton (bones coloured by depth — root, level 1, level 2…),
    /// and the in-progress create/pose preview. The corner hint box is drawn separately by
    /// `render_stage_hints`. Only shown when the Bone tool is active on an armature group.
    fn render_bone_overlay(&self, ui: &mut egui::Ui, rect: egui::Rect, shared: &mut SharedPaneState) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::skeleton::Bone;
        use std::collections::HashMap;
        use vello::kurbo::{Affine, Point};

        // Show the skeleton with the Bone tool (active layer is the armature group) OR while
        // weight-painting (active layer is a raster child) so you can see the bones you're
        // painting influence for.
        let show = *shared.selected_tool == lightningbeam_core::tool::Tool::Bone
            || shared.raster_settings.weight_paint;
        if !show {
            return;
        }
        let Some(active_id) = *shared.active_layer_id else { return };
        let Some(group_id) = self.armature_group_id(shared, active_id) else { return };
        let time = *shared.playback_time;

        // Snapshot bones + posed world transforms. If a pose drag is active, override the dragged
        // bone's local so the whole chain previews the in-progress rotation without touching curves.
        let (bones, world): (Vec<Bone>, HashMap<uuid::Uuid, Affine>) = {
            let doc = shared.action_executor.document();
            let Some(AnyLayer::Group(g)) = doc.get_layer(&group_id) else { return };
            let Some(skel) = &g.skeleton else { return };

            let mut overrides: HashMap<uuid::Uuid, lightningbeam_core::object::Transform> = HashMap::new();
            if let Some((gid, bone_id, posed)) = self.live_bone_pose(ui, rect) {
                if gid == group_id {
                    overrides.insert(bone_id, posed);
                }
            }
            (skel.bones.clone(), skel.compute_world_with(time, &g.layer.animation_data, &overrides))
        };

        // Depth of each bone (root = 0) for depth-coloured drawing.
        let by_id: HashMap<uuid::Uuid, &Bone> = bones.iter().map(|b| (b.id, b)).collect();
        let mut depth: HashMap<uuid::Uuid, usize> = HashMap::new();
        for b in &bones {
            let mut d = 0usize;
            let mut cur = b.parent;
            while let Some(pid) = cur {
                d += 1;
                if d > bones.len() { break; } // cyclic guard
                cur = by_id.get(&pid).and_then(|p| p.parent);
            }
            depth.insert(b.id, d);
        }

        let mut painter = ui.ctx().layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            ui.id().with(("bone_overlay", group_id)),
        ));
        painter.set_clip_rect(rect);
        let w2s = |p: Point| {
            egui::pos2(
                rect.min.x + self.pan_offset.x + p.x as f32 * self.zoom,
                rect.min.y + self.pan_offset.y + p.y as f32 * self.zoom,
            )
        };
        let joint_of = |b: &Bone| world.get(&b.id).map(|w| *w * Point::ZERO).unwrap_or(Point::ZERO);
        let tip_of = |b: &Bone| world.get(&b.id).map(|w| *w * b.local_tip()).unwrap_or(Point::ZERO);

        for b in &bones {
            let (js, ts) = (w2s(joint_of(b)), w2s(tip_of(b)));
            let selected = self.selected_bone == Some((group_id, b.id));
            let col = bone_depth_color(*depth.get(&b.id).unwrap_or(&0));
            // Selected bone: a white halo under the segment to distinguish it from its depth colour.
            if selected {
                painter.line_segment([js, ts], egui::Stroke::new(5.0, egui::Color32::WHITE));
            }
            painter.line_segment([js, ts], egui::Stroke::new(2.5, col));
            painter.circle_filled(js, 4.0, col);
            painter.circle_stroke(js, 4.0, egui::Stroke::new(1.0, egui::Color32::WHITE));
            painter.circle_stroke(ts, 3.0, egui::Stroke::new(1.5, col));
        }

        // In-progress create preview: a line from the anchor joint to the cursor.
        if let Some(drag) = self.bone_drag.as_ref().filter(|d| d.group_id == group_id) {
            if matches!(drag.kind, BoneDragKind::CreateRoot | BoneDragKind::CreateChild { .. }) {
                if let Some(mouse) = self.pointer_world(ui, rect) {
                    let green = egui::Color32::from_rgb(120, 230, 120);
                    painter.line_segment([w2s(drag.joint), w2s(mouse)], egui::Stroke::new(2.0, green));
                    painter.circle_filled(w2s(drag.joint), 4.0, green);
                }
            }
        }
    }

    /// The armature group governing `layer_id`: the layer itself if it is a group with a skeleton,
    /// otherwise the nearest ancestor group with a skeleton that contains it. `None` if neither.
    fn armature_group_id(&self, shared: &SharedPaneState, layer_id: uuid::Uuid) -> Option<uuid::Uuid> {
        use lightningbeam_core::layer::AnyLayer;
        let doc = shared.action_executor.document();
        if let Some(AnyLayer::Group(g)) = doc.get_layer(&layer_id) {
            if g.skeleton.is_some() {
                return Some(layer_id);
            }
        }
        for layer in doc.all_layers() {
            if let AnyLayer::Group(g) = layer {
                if g.skeleton.is_some() && group_subtree_contains(g, layer_id) {
                    return Some(g.layer.id);
                }
            }
        }
        None
    }

    /// The depth colour of `bone_id` (matching the skeleton overlay), found by scanning armature
    /// groups for the skeleton that owns it. `None` if no skeleton contains the bone.
    fn skeleton_bone_color(&self, shared: &SharedPaneState, bone_id: uuid::Uuid) -> Option<egui::Color32> {
        use lightningbeam_core::layer::AnyLayer;
        let doc = shared.action_executor.document();
        for layer in doc.all_layers() {
            if let AnyLayer::Group(g) = layer {
                if let Some(skel) = &g.skeleton {
                    if skel.bone(bone_id).is_some() {
                        let mut depth = 0usize;
                        let mut cur = skel.bone(bone_id).and_then(|b| b.parent);
                        while let Some(pid) = cur {
                            depth += 1;
                            if depth > skel.bones.len() {
                                break;
                            }
                            cur = skel.bone(pid).and_then(|b| b.parent);
                        }
                        return Some(bone_depth_color(depth));
                    }
                }
            }
        }
        None
    }

    /// Draw the weight-paint heatmap overlay: the selected bone's influence on the active raster
    /// cel, tinted red (opaque = full influence). Only while weight-paint mode is on. The heatmap
    /// texture is rebuilt only when the target cel/bone changes or a stroke is editing it.
    fn render_weight_overlay(&mut self, ui: &mut egui::Ui, rect: egui::Rect, shared: &mut SharedPaneState) {
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        if !shared.raster_settings.weight_paint {
            self.weight_overlay_tex = None;
            self.weight_overlay_key = None;
            return;
        }
        let Some(layer_id) = *shared.active_layer_id else { return };
        let Some(bone_id) = shared.raster_settings.weight_paint_bone else { return };
        let time = *shared.playback_time;

        // Pull the cel dims, weight map, and cel→document affine.
        let built = {
            let doc = shared.action_executor.document();
            let (dw, dh) = (doc.width, doc.height);
            match doc.get_layer(&layer_id) {
                Some(AnyLayer::Raster(rl)) => rl.keyframe_at(time).and_then(|kf| {
                    kf.weight_map(bone_id).map(|map| {
                        let aff = kf.transform.to_affine_about_center(dw / 2.0, dh / 2.0);
                        (kf.id, kf.width as usize, kf.height as usize, map.to_vec(), aff)
                    })
                }),
                _ => None,
            }
        };
        let Some((kf_id, cw, ch, map, cel_affine)) = built else { return };
        if cw == 0 || ch == 0 || map.len() != cw * ch {
            return;
        }

        // Tint the heatmap with the bone's own depth colour (matches the skeleton overlay).
        let tint = self.skeleton_bone_color(shared, bone_id).unwrap_or(egui::Color32::from_rgb(255, 40, 40));

        // Rebuild the heatmap texture only when needed (target changed or actively painting).
        let key = (layer_id, bone_id, kf_id);
        let painting = self.weight_paint_stroke.is_some();
        if self.weight_overlay_tex.is_none() || self.weight_overlay_key != Some(key) || painting {
            let mut pixels = Vec::with_capacity(cw * ch);
            for &w in &map {
                // Transparent at 0 influence → the bone's colour at full influence.
                let a = ((w as f32 / 255.0) * 0.6 * 255.0) as u8;
                pixels.push(egui::Color32::from_rgba_unmultiplied(tint.r(), tint.g(), tint.b(), a));
            }
            let image = egui::ColorImage::new([cw, ch], pixels);
            let handle = self.weight_overlay_tex.get_or_insert_with(|| {
                ui.ctx().load_texture("weight_overlay", egui::ColorImage::example(), egui::TextureOptions::LINEAR)
            });
            handle.set(image, egui::TextureOptions::LINEAR);
            self.weight_overlay_key = Some(key);
        }
        let Some(tex) = &self.weight_overlay_tex else { return };

        // Map the cel's four corners to screen and draw the texture as a quad mesh.
        let w2s = |p: Point| {
            egui::pos2(
                rect.min.x + self.pan_offset.x + p.x as f32 * self.zoom,
                rect.min.y + self.pan_offset.y + p.y as f32 * self.zoom,
            )
        };
        let corners = [
            (Point::new(0.0, 0.0), egui::pos2(0.0, 0.0)),
            (Point::new(cw as f64, 0.0), egui::pos2(1.0, 0.0)),
            (Point::new(cw as f64, ch as f64), egui::pos2(1.0, 1.0)),
            (Point::new(0.0, ch as f64), egui::pos2(0.0, 1.0)),
        ];
        let mut mesh = egui::epaint::Mesh::with_texture(tex.id());
        for (cp, uv) in corners {
            mesh.vertices.push(egui::epaint::Vertex {
                pos: w2s(cel_affine * cp),
                uv,
                color: egui::Color32::WHITE,
            });
        }
        mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);

        let mut painter = ui.ctx().layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            ui.id().with(("weight_overlay", layer_id)),
        ));
        painter.set_clip_rect(rect);
        painter.add(egui::Shape::mesh(mesh));
    }

    /// Draw the per-frame stage hints (`self.stage_hints`) as a GIMP-style translucent box in the
    /// bottom-left corner. A shared facility: any tool can push hint lines during input handling.
    fn render_stage_hints(&self, ui: &egui::Ui, rect: egui::Rect) {
        if self.stage_hints.is_empty() {
            return;
        }
        let mut painter = ui.ctx().layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            ui.id().with("stage_hints"),
        ));
        painter.set_clip_rect(rect);
        let font = egui::FontId::proportional(12.0);
        let (pad, line_h) = (6.0_f32, 16.0_f32);
        let width = self
            .stage_hints
            .iter()
            .map(|l| painter.layout_no_wrap(l.clone(), font.clone(), egui::Color32::WHITE).size().x)
            .fold(0.0_f32, f32::max)
            + pad * 2.0;
        let box_h = line_h * self.stage_hints.len() as f32 + pad * 2.0;
        let box_rect = egui::Rect::from_min_size(
            egui::pos2(rect.min.x + 8.0, rect.max.y - box_h - 8.0),
            egui::vec2(width, box_h),
        );
        painter.rect_filled(box_rect, 4.0, egui::Color32::from_black_alpha(160));
        for (i, line) in self.stage_hints.iter().enumerate() {
            painter.text(
                egui::pos2(box_rect.min.x + pad, box_rect.min.y + pad + i as f32 * line_h),
                egui::Align2::LEFT_TOP,
                line,
                font.clone(),
                egui::Color32::from_rgb(230, 230, 230),
            );
        }
    }

    /// Weight-paint mode: paint the selected bone's per-pixel skinning influence into the active
    /// raster cel by reusing the brush tools (paint tools add, Erase removes). CPU soft-brush into
    /// the cel's single-channel weight map; the whole stroke commits as one undoable action.
    fn handle_weight_paint_stroke(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        world_pos: egui::Vec2,
        add: bool,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Point;

        let Some(layer_id) = *shared.active_layer_id else { return };
        let time = *shared.playback_time;

        // Active layer must be a raster layer with a cel at this time. Grab the cel id/dims and the
        // cel→document affine (renderer convention: pivot about the document centre).
        let (kf_id, cw, ch, cel_affine) = {
            let doc = shared.action_executor.document();
            let (dw, dh) = (doc.width, doc.height);
            match doc.get_layer(&layer_id) {
                Some(AnyLayer::Raster(rl)) => match rl.keyframe_at(time) {
                    Some(kf) => (
                        kf.id,
                        kf.width as usize,
                        kf.height as usize,
                        kf.transform.to_affine_about_center(dw / 2.0, dh / 2.0),
                    ),
                    None => return,
                },
                _ => return,
            }
        };
        if cw == 0 || ch == 0 {
            return;
        }

        // A target bone is required.
        let Some(bone_id) = shared.raster_settings.weight_paint_bone else {
            self.stage_hints = vec!["Weight paint: pick a bone (Bone tool → click a bone)".to_string()];
            ui.ctx().set_cursor_icon(egui::CursorIcon::NotAllowed);
            return;
        };
        self.stage_hints = vec![
            "Paint tools: add influence".to_string(),
            "Erase: remove influence".to_string(),
        ];

        let kind = if add { crate::tools::BrushKind::Paint } else { crate::tools::BrushKind::Erase };
        let slot = shared.raster_settings.brush(kind);
        let radius = (slot.radius as f64).max(1.0);
        let hardness = slot.hardness.clamp(0.0, 1.0) as f64;
        let alpha = (slot.strength.clamp(0.05, 1.0) as f64) * 0.35; // per-dab build toward target

        // Document point → cel pixel.
        let cel_pt = cel_affine.inverse() * Point::new(world_pos.x as f64, world_pos.y as f64);

        let pressed = self.rsp_primary_pressed(ui) && response.hovered();
        let down = self.rsp_primary_down(ui);
        let released = self.rsp_any_released(ui) || response.drag_stopped();

        // Start of stroke: snapshot the prior weight map for undo.
        if pressed && self.weight_paint_stroke.is_none() {
            let before = match shared.action_executor.document().get_layer(&layer_id) {
                Some(AnyLayer::Raster(rl)) => rl
                    .keyframes
                    .iter()
                    .find(|k| k.id == kf_id)
                    .and_then(|k| k.weight_map(bone_id).map(|m| m.to_vec())),
                _ => None,
            };
            self.weight_paint_stroke = Some(WeightPaintStroke {
                layer_id,
                keyframe_id: kf_id,
                bone_id,
                before,
                last_pixel: None,
            });
        }

        if self.weight_paint_stroke.is_some() {
            if down {
                // Interpolate dabs from the last stamped pixel to the current one.
                let from = self
                    .weight_paint_stroke
                    .as_ref()
                    .and_then(|s| s.last_pixel)
                    .unwrap_or(cel_pt);
                if let Some(AnyLayer::Raster(rl)) =
                    shared.action_executor.document_mut().get_layer_mut(&layer_id)
                {
                    if let Some(kf) = rl.keyframes.iter_mut().find(|k| k.id == kf_id) {
                        let map = kf.weight_map_mut(bone_id);
                        let dist = (cel_pt - from).hypot();
                        let step = (radius * 0.4).max(1.0);
                        let n = (dist / step).ceil().max(1.0) as usize;
                        for i in 0..=n {
                            let t = if n == 0 { 0.0 } else { i as f64 / n as f64 };
                            let p = from.lerp(cel_pt, t);
                            stamp_weight_dab(map, cw, ch, p.x, p.y, radius, hardness, alpha, add);
                        }
                        kf.dirty = true;
                    }
                }
                if let Some(s) = self.weight_paint_stroke.as_mut() {
                    s.last_pixel = Some(cel_pt);
                }
                ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                ui.ctx().request_repaint();
            }
            if released {
                let stroke = self.weight_paint_stroke.take().unwrap();
                let after = match shared.action_executor.document().get_layer(&stroke.layer_id) {
                    Some(AnyLayer::Raster(rl)) => rl
                        .keyframes
                        .iter()
                        .find(|k| k.id == stroke.keyframe_id)
                        .and_then(|k| k.weight_map(stroke.bone_id).map(|m| m.to_vec())),
                    _ => None,
                };
                if let Some(after) = after {
                    if stroke.before.as_ref() != Some(&after) {
                        // Restore the pre-stroke map so the action's execute is the single source of
                        // truth for the change (keeps redo correct).
                        if let Some(AnyLayer::Raster(rl)) =
                            shared.action_executor.document_mut().get_layer_mut(&stroke.layer_id)
                        {
                            if let Some(kf) = rl.keyframes.iter_mut().find(|k| k.id == stroke.keyframe_id) {
                                match &stroke.before {
                                    Some(b) => { kf.bone_weights.insert(stroke.bone_id, b.clone()); }
                                    None => { kf.bone_weights.remove(&stroke.bone_id); }
                                }
                            }
                        }
                        shared.pending_actions.push(Box::new(
                            lightningbeam_core::actions::WeightPaintAction::new(
                                stroke.layer_id,
                                stroke.keyframe_id,
                                stroke.bone_id,
                                stroke.before,
                                after,
                            ),
                        ));
                    }
                }
            }
        } else {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
        }
    }

    /// The in-progress bone-pose drag as `(armature group, bone, posed local transform)`, or `None`
    /// when no pose drag is active. Previewed live by the skeleton overlay and the skinned art
    /// without touching the animation curves (the drag commits one action on release).
    fn live_bone_pose(
        &self,
        ui: &egui::Ui,
        rect: egui::Rect,
    ) -> Option<(uuid::Uuid, uuid::Uuid, lightningbeam_core::object::Transform)> {
        let BoneDrag { group_id, joint, kind: BoneDragKind::Pose { bone_id, old_local, start_angle } } =
            self.bone_drag.as_ref()?
        else {
            return None;
        };
        let mouse = self.pointer_world(ui, rect)?;
        let cur_angle = (mouse.y - joint.y).atan2(mouse.x - joint.x);
        let mut posed = old_local.clone();
        posed.rotation = old_local.rotation + (cur_angle - start_angle).to_degrees();
        Some((*group_id, *bone_id, posed))
    }

    /// The current pointer position in document/world space, or `None` if the pointer is unknown.
    fn pointer_world(&self, ui: &egui::Ui, rect: egui::Rect) -> Option<vello::kurbo::Point> {
        let p = ui.input(|i| i.pointer.interact_pos())?;
        let c = p - rect.min - self.pan_offset;
        Some(vello::kurbo::Point::new(
            (c.x / self.zoom) as f64,
            (c.y / self.zoom) as f64,
        ))
    }

    /// Write `t` to the raster cel `kf_id` (if given) or the layer's own transform, for the live
    /// drag preview.
    fn apply_layer_or_cel_transform(
        shared: &mut SharedPaneState,
        layer_id: uuid::Uuid,
        kf_id: Option<uuid::Uuid>,
        t: &lightningbeam_core::object::Transform,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        let doc = shared.action_executor.document_mut();
        if let Some(kf_id) = kf_id {
            if let Some(AnyLayer::Raster(rl)) = doc.get_layer_mut(&layer_id) {
                if let Some(kf) = rl.keyframes.iter_mut().find(|k| k.id == kf_id) {
                    kf.transform = t.clone();
                }
            }
        } else if let Some(layer) = doc.get_layer_mut(&layer_id) {
            layer.layer_mut().transform = t.clone();
        }
    }

    /// Compute the new layer transform for an in-progress drag. `cx`/`cy` are the document-centre
    /// pivot the transform is expressed about.
    fn compute_layer_transform(
        drag: &LayerTransformDrag,
        current_mouse: vello::kurbo::Point,
        cx: f64,
        cy: f64,
    ) -> lightningbeam_core::object::Transform {
        use lightningbeam_core::object::Transform;
        use vello::kurbo::Affine;

        let orig = &drag.original;
        match drag.handle {
            LayerTransformHandle::Move => {
                let d = current_mouse - drag.start_mouse;
                Transform { x: orig.x + d.x, y: orig.y + d.y, ..orig.clone() }
            }
            LayerTransformHandle::Rotate => {
                let a0 = (drag.start_mouse.y - drag.pivot.y).atan2(drag.start_mouse.x - drag.pivot.x);
                let a1 = (current_mouse.y - drag.pivot.y).atan2(current_mouse.x - drag.pivot.x);
                let world_delta = Affine::translate((drag.pivot.x, drag.pivot.y))
                    * Affine::rotate(a1 - a0)
                    * Affine::translate((-drag.pivot.x, -drag.pivot.y));
                decompose_transform(world_delta * orig.to_affine_about_center(cx, cy), orig)
            }
            LayerTransformHandle::Corner(_) => {
                let sv = drag.start_mouse - drag.pivot;
                let cv = current_mouse - drag.pivot;
                let sx = if sv.x.abs() > 1e-3 { cv.x / sv.x } else { 1.0 };
                let sy = if sv.y.abs() > 1e-3 { cv.y / sv.y } else { 1.0 };
                let world_delta = Affine::translate((drag.pivot.x, drag.pivot.y))
                    * Affine::scale_non_uniform(sx, sy)
                    * Affine::translate((-drag.pivot.x, -drag.pivot.y));
                decompose_transform(world_delta * orig.to_affine_about_center(cx, cy), orig)
            }
        }
    }

    fn handle_transform_video_clip(
        &mut self,
        ui: &mut egui::Ui,
        response: &egui::Response,
        point: vello::kurbo::Point,
        layer_id: &uuid::Uuid,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;

        // Find the visible clip instance at playback time
        let playback_time = *shared.playback_time;

        let visible_clip_id = {
            let document = shared.action_executor.document();
            if let Some(AnyLayer::Video(video_layer)) = document.get_layer(layer_id) {
                video_layer.clip_instances.iter().find(|inst| {
                    let clip_duration = ClipDuration::Seconds(
                        document.get_clip_duration(&inst.clip_id).unwrap_or(Seconds::ZERO),
                    );
                    let tempo_map = document.tempo_map();
                    let start_secs = tempo_map.beats_to_seconds(inst.timeline_start).seconds_to_f64();
                    let end_secs = tempo_map.beats_to_seconds(inst.timeline_start + inst.effective_duration(clip_duration, tempo_map)).seconds_to_f64();
                    playback_time >= start_secs && playback_time < end_secs
                }).map(|inst| inst.id)
            } else {
                None
            }
        };

        // If we found a visible clip, ensure it's selected and handle transform
        if let Some(clip_id) = visible_clip_id {
            // Keep the visible clip selected for video layers
            // (unlike vector layers where user manually selects)
            if !shared.selection.contains_clip_instance(&clip_id) {
                shared.selection.clear();
                shared.selection.add_clip_instance(clip_id);
            }

            // Handle transform with the selected clip
            self.handle_transform_single_object(ui, response, point, layer_id, shared);
        } else {
            // No visible clip at playback time, clear selection
            shared.selection.clear();
        }
    }

    /// True if a clip instance or vector geometry is under `point` (clip-local) on the active layer.
    /// Used by the double-tap-drag marquee gesture to decide "empty vs object".
    fn point_hits_object(&self, point: vello::kurbo::Point, shared: &SharedPaneState) -> bool {
        use lightningbeam_core::hit_test;
        use lightningbeam_core::layer::AnyLayer;
        use vello::kurbo::Affine;
        let Some(active_layer_id) = *shared.active_layer_id else {
            return false;
        };
        let document = shared.action_executor.document();
        let Some(AnyLayer::Vector(vl)) = document.get_layer(&active_layer_id) else {
            return false;
        };
        if hit_test::hit_test_clip_instances(&vl.clip_instances, document, point, Affine::IDENTITY, *shared.playback_time).is_some() {
            return true;
        }
        hit_test::hit_test_layer(vl, *shared.playback_time, point, 5.0, Affine::IDENTITY).is_some()
    }

    /// Delete the currently-selected DCEL edges on the active vector layer (snapshot-based undo).
    /// Shared by the Delete/Backspace key and the long-press context menu.
    fn delete_selected_geometry(&self, shared: &mut SharedPaneState) {
        let Some(active_layer_id) = *shared.active_layer_id else {
            return;
        };
        let time = *shared.playback_time;
        let selected_edges: Vec<lightningbeam_core::vector_graph::EdgeId> =
            shared.selection.selected_edges().iter().copied().collect();
        let selected_fills: Vec<lightningbeam_core::vector_graph::FillId> =
            shared.selection.selected_fills().iter().copied().collect();
        if selected_edges.is_empty() && selected_fills.is_empty() {
            return;
        }
        let graph_before = match shared.action_executor.document().get_layer(&active_layer_id) {
            Some(lightningbeam_core::layer::AnyLayer::Vector(vl)) => vl.graph_at_time(time).cloned(),
            _ => None,
        };
        let Some(graph_before) = graph_before else {
            return;
        };
        {
            let document = shared.action_executor.document_mut();
            if let Some(lightningbeam_core::layer::AnyLayer::Vector(vl)) = document.get_layer_mut(&active_layer_id) {
                if let Some(graph) = vl.graph_at_time_mut(time) {
                    // Free fills first so their boundary edges become unreferenced and are GC'd.
                    for fid in &selected_fills {
                        if !graph.fill(*fid).deleted {
                            graph.free_fill(*fid);
                        }
                    }
                    for eid in &selected_edges {
                        graph.remove_edge(*eid);
                    }
                    graph.gc_isolated_vertices();
                }
            }
        }
        let graph_after = match shared.action_executor.document().get_layer(&active_layer_id) {
            Some(lightningbeam_core::layer::AnyLayer::Vector(vl)) => vl.graph_at_time(time).cloned(),
            _ => None,
        };
        if let Some(graph_after) = graph_after {
            use lightningbeam_core::actions::ModifyGraphAction;
            let action = ModifyGraphAction::new(active_layer_id, time, graph_before, graph_after, "Delete");
            shared.pending_actions.push(Box::new(action));
        }
        shared.selection.clear_geometry_selection();
    }

    fn handle_input(&mut self, ui: &mut egui::Ui, rect: egui::Rect, shared: &mut SharedPaneState) {
        let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());

        // Per-frame stage hints (bottom-left corner); tools repopulate them below.
        self.stage_hints.clear();

        // Check for mouse release to complete drag operations (even if mouse is offscreen)
        use lightningbeam_core::tool::ToolState;
        use vello::kurbo::Point;

        // When replaying, skip ALL real mouse/scroll input — only synthetic events drive state
        #[cfg(debug_assertions)]
        let is_replaying = matches!(shared.test_mode.mode, crate::test_mode::TestModeOp::Playing(_));
        #[cfg(not(debug_assertions))]
        let is_replaying = false;

        // Store current input as a pending event for panic capture.
        // If processing panics, the panic hook appends this to the saved test case.
        #[cfg(debug_assertions)]
        if !is_replaying {
            if let Some(mouse_pos) = ui.input(|i| i.pointer.interact_pos()) {
                use lightningbeam_core::test_mode::{SerPoint, TestEventKind};
                let mouse_canvas_pos = mouse_pos - rect.min;
                let world_pos_doc = (mouse_canvas_pos - self.pan_offset) / self.zoom;
                let wp = self.doc_to_clip_local(world_pos_doc, shared);
                let pos = SerPoint { x: wp.x as f64, y: wp.y as f64 };
                let kind = if ui.input(|i| i.pointer.any_released()) {
                    TestEventKind::MouseUp { pos }
                } else if ui.input(|i| i.pointer.primary_pressed()) && response.hovered() {
                    TestEventKind::MouseDown { pos }
                } else if response.dragged() || response.drag_started() {
                    TestEventKind::MouseDrag { pos }
                } else {
                    TestEventKind::MouseMove { pos }
                };
                shared.test_mode.set_pending_event(kind);
            }
        }

        if !is_replaying && ui.input(|i| i.pointer.any_released()) {
            match shared.tool_state.clone() {
                ToolState::DraggingSelection { start_mouse, original_positions, .. } => {
                    // Get last known mouse position (will be at edge if offscreen)
                    if let Some(mouse_pos) = ui.input(|i| i.pointer.interact_pos()) {
                        let mouse_canvas_pos = mouse_pos - rect.min;
                        let world_pos_doc = (mouse_canvas_pos - self.pan_offset) / self.zoom;
                        let world_pos = self.doc_to_clip_local(world_pos_doc, shared);
                        let point = Point::new(world_pos.x as f64, world_pos.y as f64);

                        let delta = point - start_mouse;

                        if delta.x.abs() > 0.01 || delta.y.abs() > 0.01 {
                            if let Some(active_layer_id) = shared.active_layer_id {
                                use std::collections::HashMap;

                                let mut clip_instance_transforms = HashMap::new();

                                // Process clip instances from drag
                                for (object_id, original_pos) in original_positions {
                                    let new_pos = Point::new(
                                        original_pos.x + delta.x,
                                        original_pos.y + delta.y,
                                    );

                                    if shared.selection.contains_clip_instance(&object_id) {
                                        // For clip instances, get the full transform
                                        if let Some(layer) = shared.action_executor.document().get_layer(active_layer_id) {
                                            if let lightningbeam_core::layer::AnyLayer::Vector(vector_layer) = layer {
                                                if let Some(clip_inst) = vector_layer.clip_instances.iter().find(|ci| ci.id == object_id) {
                                                    let mut old_transform = clip_inst.transform.clone();
                                                    old_transform.x = original_pos.x;
                                                    old_transform.y = original_pos.y;

                                                    let mut new_transform = clip_inst.transform.clone();
                                                    new_transform.x = new_pos.x;
                                                    new_transform.y = new_pos.y;

                                                    clip_instance_transforms.insert(object_id, (old_transform, new_transform));
                                                }
                                            }
                                        }
                                    }
                                }

                                // Create action for clip instances
                                if !clip_instance_transforms.is_empty() {
                                    use lightningbeam_core::actions::TransformClipInstancesAction;
                                    let action = TransformClipInstancesAction::new(*active_layer_id, *shared.playback_time, clip_instance_transforms);
                                    shared.pending_actions.push(Box::new(action));
                                }
                            }
                        }
                    }
                    *shared.tool_state = ToolState::Idle;
                }
                ToolState::MarqueeSelecting { start, current } => {
                    // Complete marquee selection (even if mouse is offscreen)
                    // Get active layer
                    if let Some(active_layer_id) = shared.active_layer_id {
                        use lightningbeam_core::layer::AnyLayer;
                        use lightningbeam_core::hit_test;
                        use vello::kurbo::{Rect as KurboRect, Affine};

                        if let Some(AnyLayer::Vector(vector_layer)) = shared.action_executor.document().get_layer(&active_layer_id) {
                            // Create selection rectangle
                            let min_x = start.x.min(current.x);
                            let min_y = start.y.min(current.y);
                            let max_x = start.x.max(current.x);
                            let max_y = start.y.max(current.y);

                            let selection_rect = KurboRect::new(min_x, min_y, max_x, max_y);

                            // Hit test clip instances in rectangle
                            let document = shared.action_executor.document();
                            let clip_hits = hit_test::hit_test_clip_instances_in_rect(
                                &vector_layer.clip_instances,
                                document,
                                selection_rect,
                                Affine::IDENTITY,
                                *shared.playback_time,
                            );

                            // Hit test DCEL elements in rectangle
                            let graph_hits = hit_test::hit_test_graph_in_rect(
                                vector_layer,
                                *shared.playback_time,
                                selection_rect,
                                Affine::IDENTITY,
                            );

                            // Add clip instances to selection
                            for clip_id in clip_hits {
                                shared.selection.add_clip_instance(clip_id);
                            }

                            // Add graph elements to selection
                            if let Some(graph) = vector_layer.graph_at_time(*shared.playback_time) {
                                for edge_id in graph_hits.edges {
                                    shared.selection.select_edge(edge_id, graph);
                                }
                                for fill_id in graph_hits.fills {
                                    shared.selection.select_fill(fill_id, graph);
                                }
                            }
                        }
                    }

                    // Update focus based on what was selected
                    if shared.selection.has_geometry_selection() {
                        if let Some(layer_id) = *shared.active_layer_id {
                            *shared.focus = lightningbeam_core::selection::FocusSelection::Geometry { layer_id, time: *shared.playback_time };
                        }
                    } else if !shared.selection.clip_instances().is_empty() {
                        *shared.focus = lightningbeam_core::selection::FocusSelection::ClipInstances(shared.selection.clip_instances().to_vec());
                    }

                    *shared.tool_state = ToolState::Idle;
                }
                _ => {}
            }
        }

        // Check for synthetic input from test mode replay (debug builds only)
        #[cfg(debug_assertions)]
        let synthetic_input = shared.synthetic_input.take();

        // Only process input if mouse is over the stage pane (or synthetic input is active)
        #[cfg(debug_assertions)]
        let has_synthetic = synthetic_input.is_some();
        #[cfg(not(debug_assertions))]
        let has_synthetic = false;

        // From the tool's settings, so the pointer isn't over the stage
        if shared.raster_settings.tool_request.is_some() {
            use lightningbeam_core::tool::Tool;
            match *shared.selected_tool {
                Tool::Warp => self.handle_raster_warp_tool(ui, &response, egui::Vec2::ZERO, shared),
                Tool::Liquify => self.handle_raster_liquify_tool(ui, &response, egui::Vec2::ZERO, shared),
                Tool::Transform if shared.selection.raster_floating.is_some() => {
                    self.handle_raster_transform_tool(ui, &response, egui::Vec2::ZERO, shared)
                }
                _ => {}
            }
            shared.raster_settings.tool_request = None;
            // What it does on the GPU is picked up in the next frame
            ui.ctx().request_repaint();
            return;
        }

        let tool_uses_source = crate::tools::raster_tool_def(shared.selected_tool).is_some_and(|d| d.uses_alt_click());
        if !tool_uses_source || (shared.raster_settings.source_pick == SourcePick::Picked && !ui.input(|i| i.pointer.any_down() || i.pointer.any_released())) {
            shared.raster_settings.source_pick = SourcePick::Off;
        }

        // Two fingers zoom rather than draw. The first finger lands a moment before the second, so
        // its stroke has begun: end it now, and undo it once the fingers are off and it's stored.
        if ui.input(|i| i.pointer.primary_pressed()) {
            self.press_epoch = shared.action_executor.epoch();
        }
        self.pinch_stop = false;
        if !self.pinching && ui.input(|i| i.multi_touch().is_some()) {
            self.pinching = true;
            self.pinch_stop = response.dragged();
        }
        if self.pinching && !self.pinch_stop {
            let now = ui.input(|i| i.time);
            if ui.input(|i| i.pointer.any_down() || i.any_touches()) {
                self.pinch_lifted = None;
            } else {
                let lifted = *self.pinch_lifted.get_or_insert(now);
                // A painted stroke is stored once the GPU hands it back, a frame or two later
                if self.pending_undo_before.is_none() || now - lifted > 0.5 {
                    self.pinching = false;
                    self.pinch_lifted = None;
                    if shared.action_executor.epoch() != self.press_epoch {
                        shared.pending_menu_actions.push(crate::menu::MenuAction::Undo);
                    }
                } else {
                    ui.ctx().request_repaint();
                }
            }
        }
        if !response.hovered() && !has_synthetic {
            self.is_panning = false;
            self.last_pan_pos = None;
            // Touchscreens have no hovering, so keep the warp grid's points visible to drag
            if shared.is_mobile
                && matches!(*shared.selected_tool, lightningbeam_core::tool::Tool::Warp)
                && !response.dragged()
                && !response.drag_stopped()
            {
                self.handle_raster_warp_tool(ui, &response, egui::Vec2::splat(-1e6), shared);
            }
            return;
        }

        // During replay with no synthetic event this frame, skip all input processing
        #[cfg(debug_assertions)]
        if is_replaying && !has_synthetic {
            return;
        }

        // Source input from synthetic (replay) or real UI
        #[cfg(debug_assertions)]
        let (world_pos, alt_held, ctrl_held, shift_held, drag_started, dragged, drag_stopped) = if let Some(syn) = &synthetic_input {
            let wp = egui::Vec2::new(syn.world_pos.x as f32, syn.world_pos.y as f32);
            (wp, syn.alt, syn.ctrl, syn.shift, syn.drag_started, syn.dragged, syn.drag_stopped)
        } else {
            let alt_held = ui.input(|i| i.modifiers.alt);
            let ctrl_held = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
            let shift_held = ui.input(|i| i.modifiers.shift);
            let mouse_pos = super::pointer_pos(&response).unwrap_or(rect.center());
            let mouse_canvas_pos = mouse_pos - rect.min;
            let world_pos_doc = (mouse_canvas_pos - self.pan_offset) / self.zoom;
            let wp = self.doc_to_clip_local(world_pos_doc, shared);
            (wp, alt_held, ctrl_held, shift_held, response.drag_started(), response.dragged(), response.drag_stopped())
        };

        #[cfg(not(debug_assertions))]
        let (world_pos, alt_held, ctrl_held, shift_held, _drag_started, _dragged, _drag_stopped) = {
            let alt_held = ui.input(|i| i.modifiers.alt);
            let ctrl_held = ui.input(|i| i.modifiers.ctrl || i.modifiers.command);
            let shift_held = ui.input(|i| i.modifiers.shift);
            let mouse_pos = super::pointer_pos(&response).unwrap_or(rect.center());
            let mouse_canvas_pos = mouse_pos - rect.min;
            let world_pos_doc = (mouse_canvas_pos - self.pan_offset) / self.zoom;
            let wp = self.doc_to_clip_local(world_pos_doc, shared);
            (wp, alt_held, ctrl_held, shift_held, response.drag_started(), response.dragged(), response.drag_stopped())
        };

        // Record mouse events for test mode (debug builds only) — skip during replay
        //
        // IMPORTANT: We use `primary_pressed` (fires immediately on button down) for MouseDown
        // instead of `drag_started` (fires after egui's drag threshold, ~6-10px of movement).
        // The select tool hit-tests on `primary_pressed`, so we must record the position at
        // that moment. The `drag_started` frame is recorded as MouseDrag since the press
        // was already captured.
        #[cfg(debug_assertions)]
        if !is_replaying {
            use lightningbeam_core::test_mode::{SerPoint, TestEventKind};
            let pos = SerPoint { x: world_pos.x as f64, y: world_pos.y as f64 };
            let primary_just_pressed = response.hovered() && ui.input(|i| i.pointer.primary_pressed());
            if primary_just_pressed {
                shared.test_mode.record_event(TestEventKind::MouseDown { pos });
            } else if drag_stopped {
                // Emit a final MouseDrag at the release position to close the gap
                // between the last drag frame and the release (the mouse moves between frames)
                shared.test_mode.record_event(TestEventKind::MouseDrag { pos });
                shared.test_mode.record_event(TestEventKind::MouseUp { pos });
            } else if drag_started || dragged {
                // drag_started after primary_pressed is just the first drag motion
                shared.test_mode.record_event(TestEventKind::MouseDrag { pos });
            } else if response.hovered() {
                shared.test_mode.record_event(TestEventKind::MouseMove { pos });
            }
        }

        // Get mouse position for zoom-to-cursor (needed for pan/zoom handling below)
        let mouse_pos = super::pointer_pos(&response).unwrap_or(rect.center());
        let mouse_canvas_pos = mouse_pos - rect.min;

        // Set replay override so wrapper methods return synthetic drag state
        #[cfg(debug_assertions)]
        if synthetic_input.is_some() {
            self.replay_override = Some(ReplayDragState {
                drag_started,
                dragged,
                drag_stopped,
            });
        }

        // Alt+click, or a click after "Set Source": set source point for clone/healing tools.
        let picking_source = shared.raster_settings.source_pick != SourcePick::Off;
        {
            if tool_uses_source
                && (alt_held || picking_source)
                && self.rsp_primary_pressed(ui)
                && response.hovered()
            {
                eprintln!("[clone/healing] set clone source to ({:.1}, {:.1})", world_pos.x, world_pos.y);
                shared.raster_settings.clone_source = Some(world_pos);
                if picking_source {
                    shared.raster_settings.source_pick = SourcePick::Picked;
                }
            }
        }

        // P5 gesture (mobile): double-tap-drag on empty space → transient marquee, regardless of the
        // active tool. The second tap arms it; a drag then drives ToolState::MarqueeSelecting (resolved
        // by the release handler above). While armed we suppress the normal tool dispatch so a
        // brush/etc. doesn't paint during the gesture. A double-tap without a drag falls through
        // (Select tool handles zoom-to-fit). Mobile-only so it can't hijack a desktop Brush/Draw drag.
        if shared.is_mobile && !is_replaying && !alt_held && !picking_source {
            use vello::kurbo::Point;
            let point = Point::new(world_pos.x as f64, world_pos.y as f64);
            let press_pos = mouse_canvas_pos.to_pos2();
            if self.rsp_primary_pressed(ui) {
                let now = ui.input(|i| i.time);
                let is_double = self
                    .last_tap
                    .map_or(false, |(t, p)| now - t < 0.3 && p.distance(press_pos) < 12.0);
                let hits = self.point_hits_object(point, shared);
                self.marquee_gesture_armed = is_double && !hits;
                self.last_tap = Some((now, press_pos));
            }
            if self.marquee_gesture_armed && self.rsp_dragged(&response) {
                self.marquee_gesture_active = true;
                match shared.tool_state {
                    ToolState::MarqueeSelecting { start, .. } => {
                        *shared.tool_state = ToolState::MarqueeSelecting { start: *start, current: point };
                    }
                    _ => {
                        if !shift_held {
                            shared.selection.clear();
                            *shared.focus = lightningbeam_core::selection::FocusSelection::None;
                        }
                        *shared.tool_state = ToolState::MarqueeSelecting { start: point, current: point };
                    }
                }
            }
            if ui.input(|i| i.pointer.any_released()) {
                self.marquee_gesture_armed = false;
                self.marquee_gesture_active = false;
            }
        }

        // P5 gesture (mobile): double-tap semantics, in priority order and regardless of the active
        // tool. (double_clicked() fires on double-tap and, on desktop, double-click — so testable.)
        //   1. object under the tap → enter it (movie clip or group — go a level deeper)
        //   2. empty, inside a clip → exit one level
        //   3. empty, at the top level → zoom to fit
        // The desktop equivalent lives in handle_select_tool (gated to !is_mobile below).
        if shared.is_mobile && response.double_clicked() {
            use lightningbeam_core::layer::AnyLayer;
            use vello::kurbo::{Affine, Point};
            let point = Point::new(world_pos.x as f64, world_pos.y as f64);
            let hit = (*shared.active_layer_id).and_then(|layer_id| {
                let document = shared.action_executor.document();
                if let Some(AnyLayer::Vector(vl)) = document.get_layer(&layer_id) {
                    lightningbeam_core::hit_test::hit_test_clip_instances(
                        &vl.clip_instances, document, point, Affine::IDENTITY, *shared.playback_time,
                    )
                    .and_then(|iid| vl.clip_instances.iter().find(|c| c.id == iid).map(|c| (c.clip_id, iid, layer_id)))
                } else {
                    None
                }
            });
            if let Some((clip_id, instance_id, layer_id)) = hit {
                *shared.pending_enter_clip = Some((clip_id, instance_id, layer_id));
            } else if shared.editing_clip_id.is_some() {
                *shared.pending_exit_clip = true;
            } else {
                self.zoom_to_fit(shared);
            }
        }

        // A new press is the tool's again. Cleared here rather than on release, because this isn't
        // reached once a finger has lifted and nothing is hovered.
        if ui.input(|i| i.pointer.any_pressed()) {
            self.menu_took_press = false;
        }

        // P5 gesture (mobile only): long-press on an object opens its actions menu. In the egui fork
        // `secondary_clicked()` fires on long-press (and right-click) and `context_menu()` opens on
        // the same — so the menu must be attached UNCONDITIONALLY for egui to register it. Desktop
        // (flag off) has no Stage context menu.
        if shared.is_mobile {
            use lightningbeam_core::layer::AnyLayer;
            use lightningbeam_core::selection::FocusSelection;
            use vello::kurbo::{Affine, Point};
            // Long-press selects the object under the press (clip instance first, else geometry).
            if response.secondary_clicked() {
                if let Some(layer_id) = *shared.active_layer_id {
                    let point = Point::new(world_pos.x as f64, world_pos.y as f64);
                    let time = *shared.playback_time;
                    let clip_hit = {
                        let document = shared.action_executor.document();
                        if let Some(AnyLayer::Vector(vl)) = document.get_layer(&layer_id) {
                            lightningbeam_core::hit_test::hit_test_clip_instances(&vl.clip_instances, document, point, Affine::IDENTITY, time)
                        } else {
                            None
                        }
                    };
                    if let Some(instance_id) = clip_hit {
                        if !shared.selection.contains_clip_instance(&instance_id) {
                            shared.selection.select_only_clip_instance(instance_id);
                            *shared.focus = FocusSelection::ClipInstances(shared.selection.clip_instances().to_vec());
                        }
                    } else {
                        // No clip — try vector geometry (edge/fill).
                        let graph_hit = {
                            let document = shared.action_executor.document();
                            if let Some(AnyLayer::Vector(vl)) = document.get_layer(&layer_id) {
                                lightningbeam_core::hit_test::hit_test_layer(vl, time, point, 5.0, Affine::IDENTITY)
                            } else {
                                None
                            }
                        };
                        if let Some(gh) = graph_hit {
                            if let Some(AnyLayer::Vector(vl)) = shared.action_executor.document().get_layer(&layer_id) {
                                if let Some(graph) = vl.graph_at_time(time) {
                                    shared.selection.clear_geometry_selection();
                                    match gh {
                                        lightningbeam_core::hit_test::GraphHitResult::Edge(eid) => shared.selection.select_edge(eid, graph),
                                        lightningbeam_core::hit_test::GraphHitResult::Fill(fid) => shared.selection.select_fill(fid, graph),
                                    }
                                }
                            }
                            *shared.focus = FocusSelection::Geometry { layer_id, time };
                        }
                    }
                }
            }

            // Build the menu items for the current selection and hand them to the shell to render
            // as a persistent popup (stays open until an item or the backdrop is tapped).
            if response.secondary_clicked() {
                use crate::menu::MenuAction;
                let mut items: Vec<(String, MenuAction)> = Vec::new();
                let on_raster = shared.active_layer_id
                    .and_then(|id| shared.action_executor.document().get_layer(&id))
                    .is_some_and(|l| matches!(l, AnyLayer::Raster(_)));
                if on_raster && (shared.selection.raster_selection.is_some() || shared.selection.raster_floating.is_some()) {
                    items.push(("Cut".into(), MenuAction::Cut));
                    items.push(("Copy".into(), MenuAction::Copy));
                    items.push(("Paste".into(), MenuAction::Paste));
                    items.push(("Delete".into(), MenuAction::Delete));
                    // egui also treats a long press as the start of a drag, which these tools would
                    // take as a new selection, dropping the one the menu is for.
                    use lightningbeam_core::tool::Tool;
                    self.menu_took_press =
                        matches!(*shared.selected_tool, Tool::Select | Tool::SelectLasso | Tool::MagicWand);
                } else if !shared.selection.clip_instances().is_empty() {
                    // A clip instance is already a clip — no "convert" here.
                    items.push(("Cut".into(), MenuAction::Cut));
                    items.push(("Copy".into(), MenuAction::Copy));
                    items.push(("Paste".into(), MenuAction::Paste));
                    items.push(("Duplicate".into(), MenuAction::DuplicateClip));
                    items.push(("Delete".into(), MenuAction::Delete));
                    items.push(("Send to back".into(), MenuAction::SendToBack));
                    items.push(("Bring to front".into(), MenuAction::BringToFront));
                } else if shared.selection.has_geometry_selection() {
                    // Geometry can be gathered up into a movie clip.
                    items.push(("Cut".into(), MenuAction::Cut));
                    items.push(("Copy".into(), MenuAction::Copy));
                    items.push(("Paste".into(), MenuAction::Paste));
                    items.push(("Convert to movie clip".into(), MenuAction::ConvertToMovieClip));
                    items.push(("Delete".into(), MenuAction::Delete));
                    items.push(("Send to back".into(), MenuAction::SendToBack));
                    items.push(("Bring to front".into(), MenuAction::BringToFront));
                } else {
                    // Nothing selected — offer paste onto the stage.
                    items.push(("Paste".into(), MenuAction::Paste));
                }
                if !items.is_empty() {
                    if let Some(pos) = ui.input(|i| i.pointer.interact_pos()) {
                        *shared.mobile_context_menu = Some(crate::panes::MobileContextMenu { pos, items });
                    }
                }
            }
        }

        // Handle tool input (only if not using Alt modifier for panning, and not while a
        // double-tap-drag marquee is actively dragging so the tool doesn't act during the gesture).
        // A pen barrel button bound to Pan suppresses the tool the same way Alt does — the pen
        // tip is still down while panning, so without this the brush would paint as you pan.
        let pen_panning = crate::tablet::active_button_action()
            == Some(crate::config::TabletButtonAction::Pan);
        if !alt_held && !picking_source && !pen_panning && !self.marquee_gesture_active && !self.menu_took_press
            && (!self.pinching || self.pinch_stop)
        {
            use lightningbeam_core::tool::Tool;

            // On a shape-tween in-between frame the active vector layer's geometry is an
            // interpolated preview, not a real keyframe — lock out the editing tools.
            let vector_inbetween = shared.active_layer_id.and_then(|id| {
                match shared.action_executor.document().get_layer(&id) {
                    Some(lightningbeam_core::layer::AnyLayer::Vector(vl)) => {
                        Some(vl.is_tween_inbetween(*shared.playback_time))
                    }
                    _ => None,
                }
            }).unwrap_or(false);

            // Weight-paint mode: the raster brush tools paint a bone's skinning influence instead of
            // RGBA. Intercept before normal tool dispatch — paint tools ADD influence, Erase REMOVES
            // it; non-brush tools (select/transform/…) still work normally.
            let weight_brush_add = if shared.raster_settings.weight_paint {
                match *shared.selected_tool {
                    Tool::Draw | Tool::Pencil | Tool::Pen | Tool::Airbrush => Some(true),
                    Tool::Erase => Some(false),
                    _ => None,
                }
            } else {
                None
            };
            if let Some(add) = weight_brush_add {
                self.handle_weight_paint_stroke(ui, &response, world_pos, add, shared);
            } else {
            match *shared.selected_tool {
                Tool::Select => {
                    let active = shared.active_layer_id.and_then(|id| {
                        shared.action_executor.document().get_layer(&id)
                    });
                    let is_raster = matches!(active, Some(lightningbeam_core::layer::AnyLayer::Raster(_)));
                    let is_text = matches!(active, Some(lightningbeam_core::layer::AnyLayer::Text(_)));
                    if is_text && self.handle_text_box_resize(ui, &response, world_pos, shared) {
                        // Consumed by a resize-handle drag.
                    } else if is_text && response.double_clicked() {
                        // Double-click a selected text layer to edit it in place.
                        if let Some(id) = *shared.active_layer_id {
                            self.begin_text_edit(id);
                        }
                    } else if is_raster {
                        self.handle_raster_select_tool(ui, &response, world_pos, shared);
                    } else {
                        self.handle_select_tool(ui, &response, world_pos, shift_held, shared);
                    }
                }
                Tool::BezierEdit if !vector_inbetween => {
                    self.handle_bezier_edit_tool(ui, &response, world_pos, shift_held, shared);
                }
                Tool::Rectangle if !vector_inbetween => {
                    self.handle_rectangle_tool(ui, &response, world_pos, shift_held, ctrl_held, shared);
                }
                Tool::Ellipse if !vector_inbetween => {
                    self.handle_ellipse_tool(ui, &response, world_pos, shift_held, ctrl_held, shared);
                }
                Tool::Draw => {
                    // Dispatch to raster or vector draw handler based on active layer type
                    let is_raster = shared.active_layer_id.and_then(|id| {
                        shared.action_executor.document().get_layer(&id)
                    }).map_or(false, |l| matches!(l, lightningbeam_core::layer::AnyLayer::Raster(_)));
                    if is_raster {
                        self.handle_unified_raster_stroke_tool(ui, &response, world_pos, &crate::tools::paint::PAINT, shared);
                    } else if !vector_inbetween {
                        self.handle_draw_tool(ui, &response, world_pos, shared);
                    }
                }
                tool if crate::tools::raster_tool_def(&tool).is_some() => {
                    let def = crate::tools::raster_tool_def(&tool).unwrap();
                    self.handle_raster_stroke_tool(ui, &response, world_pos, def, shared);
                }
                Tool::SelectLasso => {
                    self.handle_raster_lasso_tool(ui, &response, world_pos, shared);
                }
                Tool::MagicWand => {
                    self.handle_magic_wand_tool(&response, world_pos, shared);
                }
                Tool::QuickSelect => {
                    self.handle_quick_select_tool(ui, &response, world_pos, shared);
                }
                Tool::Transform => {
                    self.handle_transform_tool(ui, &response, world_pos, shared);
                }
                Tool::Bone => {
                    self.handle_bone_tool(ui, &response, world_pos, shared);
                }
                Tool::PaintBucket if !vector_inbetween => {
                    self.handle_paint_bucket_tool(&response, world_pos, shared);
                }
                Tool::Line if !vector_inbetween => {
                    self.handle_line_tool(ui, &response, world_pos, shift_held, ctrl_held, shared);
                }
                Tool::Polygon if !vector_inbetween => {
                    self.handle_polygon_tool(ui, &response, world_pos, shift_held, ctrl_held, shared);
                }
                Tool::Eyedropper => {
                    self.handle_eyedropper_tool(ui, &response, mouse_pos, shared);
                }
                Tool::RegionSelect if !vector_inbetween => {
                    self.handle_region_select_tool(ui, &response, world_pos, shift_held, shared);
                }
                Tool::Warp => {
                    self.handle_raster_warp_tool(ui, &response, world_pos, shared);
                }
                Tool::Liquify => {
                    self.handle_raster_liquify_tool(ui, &response, world_pos, shared);
                }
                Tool::Gradient => {
                    self.handle_raster_gradient_tool(ui, &response, world_pos, shared);
                }
                Tool::Text => {
                    self.handle_text_tool(ui, &response, world_pos, shared);
                }
                _ => {
                    // Other tools not implemented yet
                }
            }
            }
        }

        // Clear replay override after tool dispatch
        #[cfg(debug_assertions)]
        { self.replay_override = None; }

        // Delete/Backspace: remove selected DCEL elements
        if ui.input(|i| shared.keymap.action_pressed_with_backspace(crate::keymap::AppAction::StageDelete, i)) {
            if shared.selection.has_geometry_selection() {
                self.delete_selected_geometry(shared);
            }
        }

        // Skip real scroll/zoom/pan input during replay
        if !is_replaying {
            // Pinch or Ctrl/Cmd+scroll zooms. `apply_zoom_at_point` wants an additive delta.
            let zoom_factor = super::scroll_zoom_factor(ui);
            if (zoom_factor - 1.0).abs() > f32::EPSILON {
                let center = ui
                    .input(|i| i.multi_touch().map(|m| m.center_pos))
                    .map(|p| p - rect.min)
                    .unwrap_or(mouse_canvas_pos);
                self.apply_zoom_at_point(zoom_factor - 1.0, center);
            }
            let (at_most, at_least) = (self.zoom >= 10.0, self.zoom <= 0.1);
            self.zoom_limit.update(ui, (at_most && zoom_factor > 1.0) || (at_least && zoom_factor < 1.0), at_most || at_least);

            // Plain scrolling pans
            self.pan_offset += super::scroll_pan_delta(ui);

            // Middle-mouse drag pans, independent of the stage's own drag sense.
            let middle_down = ui.input(|i| i.pointer.middle_down());
            if middle_down {
                let delta = ui.input(|i| i.pointer.delta());
                self.pan_offset += delta;
                self.is_panning = true;
            }

            // Holding a pen barrel button bound to Pan turns the pen drag into a pan instead of
            // a stroke (the tip is still down, so this is a normal primary drag).
            let pen_pan = crate::tablet::active_button_action()
                == Some(crate::config::TabletButtonAction::Pan);

            // Handle panning with Alt+Drag (or a pan-bound pen button)
            if (alt_held || pen_pan) && response.dragged() {
                if let Some(last_pos) = self.last_pan_pos {
                    if let Some(current_pos) = response.interact_pointer_pos() {
                        let delta = current_pos - last_pos;
                        self.pan_offset += delta;
                    }
                }
                self.last_pan_pos = response.interact_pointer_pos();
                self.is_panning = true;
            } else {
                if !response.dragged() && !middle_down {
                    self.is_panning = false;
                    self.last_pan_pos = None;
                }
            }
        }
    }

    /// Render vector editing overlays (vertices, control points, handles)
    fn render_vector_editing_overlays(
        &self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        shared: &SharedPaneState,
    ) {
        use lightningbeam_core::layer::AnyLayer;
        use lightningbeam_core::tool::Tool;
        use lightningbeam_core::hit_test::{hit_test_vector_editing, EditingHitTolerance, VectorEditHit};
        use vello::kurbo::{Affine, Point};

        // Only show overlays for Select and BezierEdit tools
        let is_bezier_edit_mode = matches!(*shared.selected_tool, Tool::BezierEdit);
        let show_overlays = matches!(*shared.selected_tool, Tool::Select | Tool::BezierEdit);

        if !show_overlays {
            return;
        }

        // Get active layer
        let active_layer_id = match *shared.active_layer_id {
            Some(id) => id,
            None => return,
        };

        let layer = match shared.action_executor.document().get_layer(&active_layer_id) {
            Some(AnyLayer::Vector(layer)) => layer,
            _ => return,
        };

        // Get mouse position in world coordinates (clip-local when inside a clip)
        let mouse_screen_pos = ui.input(|i| i.pointer.interact_pos()).unwrap_or(rect.center());
        let mouse_canvas_pos = mouse_screen_pos - rect.min;
        let mouse_doc_pos = egui::vec2(
            (mouse_canvas_pos.x - self.pan_offset.x) / self.zoom,
            (mouse_canvas_pos.y - self.pan_offset.y) / self.zoom,
        );
        let mouse_local = self.doc_to_clip_local(mouse_doc_pos, shared);
        let mouse_world_pos = Point::new(mouse_local.x as f64, mouse_local.y as f64);

        // Helper to convert world coordinates (clip-local) to screen coordinates
        let world_to_screen = |world_pos: Point| -> egui::Pos2 {
            // When inside a clip, first transform from clip-local to document space
            let doc_pos = self.clip_local_to_doc(world_pos, shared);
            let screen_x = (doc_pos.x as f32 * self.zoom) + self.pan_offset.x + rect.min.x;
            let screen_y = (doc_pos.y as f32 * self.zoom) + self.pan_offset.y + rect.min.y;
            egui::pos2(screen_x, screen_y)
        };

        let painter = ui.painter_at(rect);

        // Perform hit testing to find what's under the mouse
        let tolerance = EditingHitTolerance::scaled_by_zoom(self.zoom as f64);
        let hit = hit_test_vector_editing(
            layer,
            *shared.playback_time,
            mouse_world_pos,
            &tolerance,
            Affine::IDENTITY,
            is_bezier_edit_mode,
        );

        // Get the DCEL for drawing overlays
        let graph = match layer.graph_at_time(*shared.playback_time) {
            Some(d) => d,
            None => return,
        };

        // Visual constants
        let vertex_radius = 4.0_f32;
        let vertex_hover_radius = 6.0_f32;
        let cp_radius = 3.0_f32;
        let cp_hover_radius = 5.0_f32;
        let vertex_color = egui::Color32::WHITE;
        let vertex_stroke = egui::Stroke::new(1.5, egui::Color32::from_rgb(40, 100, 220));
        let vertex_hover_stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(60, 140, 255));
        let cp_color = egui::Color32::from_rgba_premultiplied(180, 180, 255, 200);
        let cp_hover_color = egui::Color32::from_rgb(100, 160, 255);
        let cp_line_stroke = egui::Stroke::new(1.0, egui::Color32::from_rgba_premultiplied(120, 120, 200, 150));

        // Determine what's hovered (suppress during active editing to avoid flicker)
        let is_editing = matches!(
            *shared.tool_state,
            lightningbeam_core::tool::ToolState::EditingCurve { .. }
            | lightningbeam_core::tool::ToolState::EditingVertex { .. }
            | lightningbeam_core::tool::ToolState::EditingControlPoint { .. }
            | lightningbeam_core::tool::ToolState::PendingCurveInteraction { .. }
        );
        let hover_vertex = if is_editing { None } else {
            match hit {
                Some(VectorEditHit::Vertex { vertex_id }) => Some(vertex_id),
                _ => None,
            }
        };
        let hover_cp = if is_editing { None } else {
            match hit {
                Some(VectorEditHit::ControlPoint { edge_id, point_index }) => Some((edge_id, point_index)),
                _ => None,
            }
        };

        if is_bezier_edit_mode {
            // BezierEdit mode: Draw all vertices, control points, and tangent lines

            // Draw control point tangent lines and control points for all edges
            for (i, edge) in graph.edges.iter().enumerate() {
                if edge.deleted { continue; }
                let edge_id = lightningbeam_core::vector_graph::EdgeId(i as u32);
                let curve = &edge.curve;

                // Tangent lines from endpoints to control points
                let p0_screen = world_to_screen(curve.p0);
                let p1_screen = world_to_screen(curve.p1);
                let p2_screen = world_to_screen(curve.p2);
                let p3_screen = world_to_screen(curve.p3);

                painter.line_segment([p0_screen, p1_screen], cp_line_stroke);
                painter.line_segment([p3_screen, p2_screen], cp_line_stroke);

                // Draw control point p1
                let is_hover_p1 = hover_cp == Some((edge_id, 1));
                if is_hover_p1 {
                    painter.circle_filled(p1_screen, cp_hover_radius, cp_hover_color);
                } else {
                    painter.circle_filled(p1_screen, cp_radius, cp_color);
                }

                // Draw control point p2
                let is_hover_p2 = hover_cp == Some((edge_id, 2));
                if is_hover_p2 {
                    painter.circle_filled(p2_screen, cp_hover_radius, cp_hover_color);
                } else {
                    painter.circle_filled(p2_screen, cp_radius, cp_color);
                }
            }

            // Draw vertices on top of everything
            for (i, vertex) in graph.vertices.iter().enumerate() {
                if vertex.deleted { continue; }
                let vid = lightningbeam_core::vector_graph::VertexId(i as u32);
                let screen_pos = world_to_screen(vertex.position);
                let is_hovered = hover_vertex == Some(vid);
                if is_hovered {
                    painter.circle(screen_pos, vertex_hover_radius, vertex_color, vertex_hover_stroke);
                } else {
                    painter.circle(screen_pos, vertex_radius, vertex_color, vertex_stroke);
                }
            }
        } else {
            // Select mode: Only show hover highlight for the element under the mouse
            if let Some(vid) = hover_vertex {
                let pos = graph.vertex(vid).position;
                let screen_pos = world_to_screen(pos);
                painter.circle(screen_pos, vertex_hover_radius, vertex_color, vertex_hover_stroke);
            }

            // Note: curve hover highlight is now rendered via Vello stipple in the scene

            if let Some((eid, pidx)) = hover_cp {
                let curve = &graph.edge(eid).curve;
                let cp_pos = if pidx == 1 { curve.p1 } else { curve.p2 };
                let screen_pos = world_to_screen(cp_pos);
                painter.circle_filled(screen_pos, cp_hover_radius, cp_hover_color);
            }
        }
    }

    /// Render raster selection overlays:
    ///   - Animated "marching ants" around the active raster selection (marquee or lasso)
    ///   - (Float pixels are rendered through the Vello HDR pipeline in prepare(), not here)
    fn render_raster_selection_overlays(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        shared: &mut SharedPaneState,
    ) {
        use lightningbeam_core::selection::RasterSelection;

        // Don't show marching ants during raster transform — the handles show the bbox outline.
        if self.raster_transform_state.is_some() { return; }

        let has_sel = shared.selection.raster_selection.is_some();
        if !has_sel { return; }

        let time = ui.input(|i| i.time) as f32;
        // 8px/s scroll rate → repeating every 1 s
        let phase = (time * 8.0).rem_euclid(8.0);
        let painter = ui.painter_at(rect);
        let pan = self.pan_offset;
        let zoom = self.zoom;

        // ── Marching ants ─────────────────────────────────────────────────────
        if let Some(sel) = &shared.selection.raster_selection {
            match sel {
                RasterSelection::Rect(x0, y0, x1, y1) => {
                    Self::draw_marching_ants_rect(
                        &painter, rect.min,
                        *x0, *y0, *x1, *y1,
                        zoom, pan, phase,
                    );
                }
                RasterSelection::Lasso(pts) => {
                    Self::draw_marching_ants_lasso(&painter, rect.min, pts, zoom, pan, phase);
                }
                RasterSelection::Mask { data, width, height, origin_x, origin_y } => {
                    Self::draw_marching_ants_mask(
                        &painter, rect.min,
                        data, *width, *height, *origin_x, *origin_y,
                        zoom, pan, phase,
                    );
                }
            }
        }

        // Keep animating while a selection is visible
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(80));
    }

    /// Render snap indicator when snap is active (works for all vector-editing tools).
    /// Also computes hover snap when idle (no active drag snap) so the user can
    /// preview snap targets before clicking.
    fn render_snap_indicator(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        shared: &SharedPaneState,
    ) {
        use lightningbeam_core::snap::SnapTarget;
        use lightningbeam_core::tool::Tool;

        if !*shared.snap_enabled {
            return;
        }

        let is_vector_tool = matches!(
            *shared.selected_tool,
            Tool::Select | Tool::BezierEdit | Tool::Draw | Tool::Rectangle
            | Tool::Ellipse | Tool::Line | Tool::Polygon
        );

        // Recompute hover snap every frame when idle (not actively editing/drawing)
        let is_idle = matches!(*shared.tool_state, lightningbeam_core::tool::ToolState::Idle);
        if is_vector_tool && is_idle {
            if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
                if rect.contains(pos) {
                    let canvas_pos = pos - rect.min;
                    let doc_pos = egui::vec2(
                        (canvas_pos.x - self.pan_offset.x) / self.zoom,
                        (canvas_pos.y - self.pan_offset.y) / self.zoom,
                    );
                    let local = self.doc_to_clip_local(doc_pos, shared);
                    let point = vello::kurbo::Point::new(local.x as f64, local.y as f64);
                    self.snap_point(point, shared);
                } else {
                    self.current_snap = None;
                }
            } else {
                self.current_snap = None;
            }
        }

        let snap_result = match &self.current_snap {
            Some(r) => r,
            None => return,
        };

        let world_to_screen = |world_pos: vello::kurbo::Point| -> egui::Pos2 {
            let doc_pos = self.clip_local_to_doc(world_pos, shared);
            let screen_x = (doc_pos.x as f32 * self.zoom) + self.pan_offset.x + rect.min.x;
            let screen_y = (doc_pos.y as f32 * self.zoom) + self.pan_offset.y + rect.min.y;
            egui::pos2(screen_x, screen_y)
        };

        let painter = ui.painter_at(rect);
        let screen_pos = world_to_screen(snap_result.position);

        // Reuse existing vertex visual constants
        let vertex_hover_radius = 6.0_f32;
        let vertex_color = egui::Color32::WHITE;
        let vertex_hover_stroke = egui::Stroke::new(2.0, egui::Color32::from_rgb(60, 140, 255));

        match snap_result.target {
            SnapTarget::Vertex { .. } => {
                // Same circle as the existing vertex hover indicator
                painter.circle(screen_pos, vertex_hover_radius, vertex_color, vertex_hover_stroke);
            }
            SnapTarget::Midpoint { .. } => {
                // Square indicator, same style as vertex but square
                let s = vertex_hover_radius;
                painter.rect(
                    egui::Rect::from_center_size(screen_pos, egui::vec2(s * 2.0, s * 2.0)),
                    0.0,
                    vertex_color,
                    vertex_hover_stroke,
                    egui::StrokeKind::Middle,
                );
            }
            SnapTarget::Curve { edge_id, .. } => {
                // Stipple highlight on the snapped edge (matching existing curve hover)
                use lightningbeam_core::layer::AnyLayer;
                if let Some(layer_id) = *shared.active_layer_id {
                    if let Some(AnyLayer::Vector(vl)) = shared.action_executor.document().get_layer(&layer_id) {
                        if let Some(graph) = vl.graph_at_time(*shared.playback_time) {
                            let edge = graph.edge(edge_id);
                            if !edge.deleted {
                                // Draw a small circle at the snap point on the curve
                                painter.circle(screen_pos, 4.0, egui::Color32::TRANSPARENT, vertex_hover_stroke);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Draw the brush-size outline cursor for raster paint tools.
    ///
    /// Renders an alternating black/white dashed ellipse (marching-ants style) centred on
    /// `pos` (screen space). The ellipse shape reflects the brush's `elliptical_dab_ratio`
    /// and angle; for brushes with position jitter (`offset_by_random`) the radius is
    /// expanded so the outline marks the full extent where paint can land.
    fn draw_brush_cursor(
        &self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        pos: egui::Pos2,
        shared: &SharedPaneState,
    ) {
        use lightningbeam_core::tool::Tool;

        // Compute semi-axes (world pixels) and dab rotation angle.
        let (a_world, b_world, dab_angle_rad) = if matches!(*shared.selected_tool, Tool::QuickSelect) {
            let r = shared.raster_settings.quick_select_radius;
            (r, r, 0.0_f32)
        } else if let Some(def) = crate::tools::raster_tool_def(shared.selected_tool) {
            // Every brush tool can carry an elliptical library brush, so shape the cursor from
            // whichever slot the active tool paints with.
            let slot = shared.raster_settings.brush(def.brush_kind());
            let r = def.cursor_radius(shared.raster_settings);
            let bs = &slot.settings;
            let ratio = bs.elliptical_dab_ratio.max(1.0);
            let expand = 1.0 + bs.offset_by_random;
            let angle = (bs.elliptical_dab_angle + slot.angle_offset).to_radians();
            (r * expand, r * expand / ratio, angle)
        } else {
            let slot = shared.raster_settings.brush(crate::tools::BrushKind::Paint);
            let bs = &slot.settings;
            let ratio = bs.elliptical_dab_ratio.max(1.0);
            let expand = 1.0 + bs.offset_by_random;
            let angle = (bs.elliptical_dab_angle + slot.angle_offset).to_radians();
            (slot.radius * expand, slot.radius * expand / ratio, angle)
        };

        let a = a_world * self.zoom; // major semi-axis in screen pixels
        let b = b_world * self.zoom; // minor semi-axis in screen pixels
        if a < 1.0 { return; }

        let painter = ui.painter_at(rect);
        let cos_a = dab_angle_rad.cos();
        let sin_a = dab_angle_rad.sin();

        // Approximate ellipse perimeter (Ramanujan) to decide how many dashes to draw.
        let h = ((a - b) / (a + b)).powi(2);
        let perimeter = std::f32::consts::PI * (a + b)
            * (1.0 + 3.0 * h / (10.0 + (4.0 - 3.0 * h).sqrt()));
        let dash_px = 4.0_f32;
        let n = ((perimeter / dash_px).ceil() as usize).max(8);

        let pt = |i: usize| -> egui::Pos2 {
            let t = i as f32 / n as f32 * std::f32::consts::TAU;
            let ex = a * t.cos();
            let ey = b * t.sin();
            pos + egui::vec2(ex * cos_a - ey * sin_a, ex * sin_a + ey * cos_a)
        };

        // Alternating black/white 1-px segments.
        for i in 0..n {
            let color = if i % 2 == 0 { egui::Color32::BLACK } else { egui::Color32::WHITE };
            painter.line_segment([pt(i), pt(i + 1)], egui::Stroke::new(1.0, color));
        }

        // Small crosshair at centre.
        let arm = 3.0_f32.min(a * 0.3).max(1.0);
        for (color, width) in [(egui::Color32::BLACK, 2.0_f32), (egui::Color32::WHITE, 1.0_f32)] {
            let s = egui::Stroke::new(width, color);
            painter.line_segment([pos - egui::vec2(arm, 0.0), pos + egui::vec2(arm, 0.0)], s);
            painter.line_segment([pos - egui::vec2(0.0, arm), pos + egui::vec2(0.0, arm)], s);
        }
    }
}



impl StagePane {
    /// Say over videos that haven't arrived yet that they're still loading, so that they don't look frozen
    fn show_placeholders(&self, ui: &egui::Ui, rect: egui::Rect, shared: &SharedPaneState) {
        use lightningbeam_core::layer::{AnyLayer, LayerTrait};

        fn find(
            layers: &[&AnyLayer],
            document: &lightningbeam_core::document::Document,
            videos: &lightningbeam_core::video::VideoManager,
            time: f64,
            found: &mut Vec<(kurbo::Point, Option<f32>)>,
        ) {
            for layer in layers.iter().filter(|layer| layer.visible()) {
                let AnyLayer::Video(video) = layer else {
                    find(&layer.children().iter().collect::<Vec<_>>(), document, videos, time, found);
                    continue;
                };
                for instance in &video.clip_instances {
                    let Some(progress) = videos.placeholder(&instance.clip_id) else { continue };
                    let Some(clip) = document.video_clips.get(&instance.clip_id) else { continue };
                    let length = ClipDuration::Seconds(Seconds(clip.duration));
                    if instance.remap_time(Seconds(time), length, document.tempo_map()).is_some() {
                        let center = kurbo::Point::new(clip.width / 2.0, clip.height / 2.0);
                        found.push((instance.transform.to_affine_about_center(center.x, center.y) * center, progress));
                    }
                }
            }
        }

        let document = shared.action_executor.document();
        let mut found = Vec::new();
        let layers = document.context_layers(shared.editing_clip_id.as_ref());
        find(&layers, document, &shared.video_manager.lock().unwrap(), *shared.playback_time, &mut found);

        let painter = ui.painter_at(rect);
        for (center, progress) in found {
            let at = rect.min + self.pan_offset + egui::vec2(center.x as f32, center.y as f32) * self.zoom;
            let at = rect.shrink2(egui::vec2(80.0, 50.0).min(rect.size() / 2.0)).clamp(at);
            let text = match progress {
                Some(done) => {
                    // A few steps a second look alive without redrawing the stage constantly
                    const DOTS: usize = 8;
                    let step = (ui.input(|i| i.time) * 8.0) as usize % DOTS;
                    for dot in 0..DOTS {
                        let angle = dot as f32 / DOTS as f32 * std::f32::consts::TAU;
                        let brightness = 255 - (step + DOTS - dot) % DOTS * 28;
                        let position = at - egui::vec2(0.0, 14.0) + egui::Vec2::angled(angle) * 13.0;
                        painter.circle_filled(position, 2.8, egui::Color32::from_white_alpha(brightness as u8));
                    }
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(125));
                    if done > 0.0 { format!("Loading video… {:.0}%", done * 100.0) } else { "Loading video…".to_string() }
                }
                None if shared.is_mobile => "Video not loaded\nHold its clip for options".to_string(),
                None => "Video not loaded\nRight-click its clip for options".to_string(),
            };
            let mut text = egui::text::LayoutJob::simple(text, egui::FontId::proportional(15.0), egui::Color32::WHITE, rect.width());
            text.halign = egui::Align::Center;
            painter.galley(at + egui::vec2(0.0, 10.0), painter.layout_job(text), egui::Color32::WHITE);
        }
    }
}

impl PaneRenderer for StagePane {
    fn render_header(&mut self, ui: &mut egui::Ui, shared: &mut SharedPaneState) -> bool {
        // Fill most of the 40px header so the buttons are a comfortable tablet-sized target
        // rather than the ~20px egui default.
        const BTN_H: f32 = 27.0;
        let btn_size = egui::vec2(32.0, BTN_H);

        // Lay the row out in a full-width band of exactly BTN_H centred in the header, so the
        // buttons sit vertically centred instead of dropping to the bottom of the taller header
        // rect. Horizontally they still start at the left, as before.
        let avail = ui.max_rect();
        let band = egui::Rect::from_min_size(
            egui::pos2(avail.min.x, avail.center().y - BTN_H / 2.0),
            egui::vec2(avail.width(), BTN_H),
        );

        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(band)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
            // Undo / redo — duplicated here so tablet users don't need the keyboard.
            let can_undo = shared.can_undo();
            let can_redo = shared.can_redo();
            let icon_btn = |glyph: &str| {
                egui::Button::new(
                    egui::RichText::new(glyph).font(crate::mobile::icons::font(16.0)),
                )
                .min_size(btn_size)
            };

            if ui
                .add_enabled(can_undo, icon_btn(crate::mobile::icons::UNDO_2))
                .on_hover_text("Undo")
                .clicked()
            {
                shared.pending_menu_actions.push(crate::menu::MenuAction::Undo);
            }
            if ui
                .add_enabled(can_redo, icon_btn(crate::mobile::icons::REDO_2))
                .on_hover_text("Redo")
                .clicked()
            {
                shared.pending_menu_actions.push(crate::menu::MenuAction::Redo);
            }

            ui.separator();

            // Zoom to fit: Lucide "maximize" glyph followed by the label. Two fonts in one
            // button means building the layout job by hand.
            let fit_label = {
                let mut job = egui::text::LayoutJob::default();
                let color = ui.visuals().widgets.inactive.fg_stroke.color;
                job.append(
                    crate::mobile::icons::MAXIMIZE,
                    0.0,
                    egui::TextFormat {
                        font_id: crate::mobile::icons::font(15.0),
                        color,
                        valign: egui::Align::Center,
                        ..Default::default()
                    },
                );
                job.append(
                    "Fit",
                    6.0,
                    egui::TextFormat {
                        font_id: egui::TextStyle::Button.resolve(ui.style()),
                        color,
                        valign: egui::Align::Center,
                        ..Default::default()
                    },
                );
                job
            };
            if ui
                .add(egui::Button::new(fit_label).min_size(egui::vec2(0.0, BTN_H)))
                .on_hover_text("Zoom to fit canvas in view")
                .clicked()
            {
                self.zoom_to_fit(shared);
            }

            ui.separator();

            // Zoom level display
            let text_style = shared.theme.style(".text-primary", ui.ctx());
            let text_color = text_style.text_color.unwrap_or(egui::Color32::from_gray(200));
            ui.colored_label(text_color, format!("Zoom: {:.0}%", self.zoom * 100.0));
        },
        );
        true
    }

    fn render_content(
        &mut self,
        ui: &mut egui::Ui,
        rect: egui::Rect,
        _path: &NodePath,
        shared: &mut SharedPaneState,
    ) {
        if !RENDERER_PREPARED.load(Ordering::Acquire) {
            // Draws again when it's ready
            let spinner = egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(32.0));
            egui::Spinner::new().paint_at(ui, spinner);
            return;
        }

        let (rect, scrollbars) = crate::widgets::CanvasScrollbars::reserve(rect, shared.is_mobile);

        // Store viewport rect for zoom-to-fit calculation
        self.last_viewport_rect = Some(rect);

        // Center the document in the viewport on first render
        if self.needs_initial_center {
            self.needs_initial_center = false;
            let document = shared.action_executor.document();
            let doc_width = document.width as f32;
            let doc_height = document.height as f32;
            let viewport_size = rect.size();
            let canvas_center = egui::vec2(doc_width / 2.0, doc_height / 2.0) * self.zoom;
            let viewport_center = viewport_size / 2.0;
            self.pan_offset = viewport_center - canvas_center;
        }
        *shared.visible_canvas = Some(egui::Rect::from_min_size((-self.pan_offset / self.zoom).to_pos2(), rect.size() / self.zoom));

        // Check for completed raster stroke readbacks and create undo actions
        if let Ok(mut results) = RASTER_READBACK_RESULTS
            .get_or_init(|| Arc::new(Mutex::new(std::collections::HashMap::new())))
            .lock() {
            if let Some(readback) = results.remove(&self.instance_id) {
                if self.painting_float {
                    // Float stroke: update float.pixels, don't create a layer RasterStrokeAction.
                    if let Some((_, _, w, h, buffer_before)) = self.pending_undo_before.take() {
                        if let Some(ref mut float) = shared.selection.raster_floating {
                            // Apply float-local selection mask: restore pixels outside C to
                            // pre-stroke values so the stroke only affects the selected area.
                            let mut pixels = readback.pixels;
                            if let Some(ref sel) = self.stroke_clip_selection {
                                for fy in 0..h {
                                    for fx in 0..w {
                                        if !sel.contains_pixel(float.x + fx as i32, float.y + fy as i32) {
                                            let i = ((fy * w + fx) * 4) as usize;
                                            pixels[i..i + 4].copy_from_slice(&buffer_before[i..i + 4]);
                                        }
                                    }
                                }
                            }
                            float.pixels = std::sync::Arc::new(pixels);
                            // Invalidate the float's GPU canvas so the lazy-init
                            // in prepare() re-uploads the fresh pixels next frame.
                            self.pending_canvas_removals.push(float.canvas_id);
                        }
                    }
                    self.stroke_clip_selection = None;
                    self.painting_float = false;
                    // Keep float GPU canvas alive for the next stroke on the float.
                    // Don't schedule canvas_removal — just clear painting_canvas.
                    self.painting_canvas = None;
                } else {
                    // Layer stroke: existing behavior — create RasterStrokeAction on raw_pixels.
                    if let Some((layer_id, time, w, h, buffer_before)) = self.pending_undo_before.take() {
                        use lightningbeam_core::actions::RasterStrokeAction;
                        // If a selection was active at stroke-start, restore any pixels
                        // outside the selection outline to their pre-stroke values.
                        let unmasked = self.stroke_clip_selection.is_none();
                        let canvas_after = match self.stroke_clip_selection.take() {
                            None => readback.pixels,
                            Some(sel) => {
                                let mut masked = readback.pixels;
                                for y in 0..h {
                                    for x in 0..w {
                                        if !sel.contains_pixel(x as i32, y as i32) {
                                            let i = ((y * w + x) * 4) as usize;
                                            masked[i..i + 4].copy_from_slice(&buffer_before[i..i + 4]);
                                        }
                                    }
                                }
                                masked
                            }
                        };
                        let action = RasterStrokeAction::new(
                            layer_id,
                            time,
                            buffer_before,
                            canvas_after,
                            w,
                            h,
                        );
                        // execute() sets raw_pixels = buffer_after so future Vello renders
                        // and file saves see the completed stroke.
                        let committed = shared.action_executor.execute(Box::new(action)).is_ok();
                        // Unmasked, the keyframe now holds exactly the tool's B canvas
                        if committed && unmasked && self.active_tool_awaiting_readback {
                            if let Some((_, ws)) = &self.active_raster_tool {
                                let doc = shared.action_executor.document();
                                let kf = doc.get_layer(&layer_id).and_then(|l| match l {
                                    lightningbeam_core::layer::AnyLayer::Raster(rl) => rl.keyframe_at(time).map(|kf| kf.id),
                                    _ => None,
                                });
                                self.pending_layer_texture_adoption = kf.map(|kf| (kf, ws.b_canvas_id));
                            }
                        }
                    }
                    // raw_pixels is now up to date; switch compositing back to the Vello
                    // scene.  Schedule the GPU canvas for removal at the start of the next
                    // prepare() — keeping it alive for this frame's composite avoids a
                    // one-frame flash of the stale Vello scene.
                    if let Some((_, kf_id)) = self.painting_canvas.take() {
                        self.pending_canvas_removal = Some(kf_id);
                    }
                }
                // Unified tool cleanup: clear active_raster_tool and queue A/B/C for removal.
                // Runs after both the float and layer branches.
                if self.active_tool_awaiting_readback {
                    self.active_tool_awaiting_readback = false;
                    if let Some((_, ws)) = self.active_raster_tool.take() {
                        self.pending_canvas_removals.extend(ws.canvas_ids());
                    }
                }
            }
        }

        // Check for completed eyedropper samples from GPU readback and apply them
        if let Ok(mut results) = EYEDROPPER_RESULTS
            .get_or_init(|| Arc::new(Mutex::new(std::collections::HashMap::new())))
            .lock() {
            if let Some((color, color_mode)) = results.remove(&self.instance_id) {
                // Apply the sampled color to the appropriate mode
                match color_mode {
                    super::ColorMode::Fill => {
                        *shared.fill_color = color;
                    }
                    super::ColorMode::Stroke => {
                        *shared.stroke_color = color;
                    }
                }
                // Clear the pending request since we've processed it
                self.pending_eyedropper_sample = None;
            }
        }

        // Consume transform readback results: swap display canvas in as the new float canvas.
        if let Ok(mut results) = TRANSFORM_READBACK_RESULTS
            .get_or_init(|| Arc::new(Mutex::new(std::collections::HashMap::new())))
            .lock()
        {
            if let Some(rb) = results.remove(&self.instance_id) {
                if let Some(ref mut float) = shared.selection.raster_floating {
                    self.pending_canvas_removal = Some(float.canvas_id);
                    float.canvas_id = rb.display_canvas_id;
                    float.pixels = std::sync::Arc::new(rb.pixels);
                    float.width     = rb.width;
                    float.height    = rb.height;
                    float.x         = rb.x;
                    float.y         = rb.y;
                }
                // Update the selection border to match the new (transformed) float bounds,
                // so marching ants appear around the result after switching tools / Enter.
                // This also replaces the stale pre-transform rect so commit masking is correct.
                shared.selection.raster_selection = Some(
                    lightningbeam_core::selection::RasterSelection::Rect(
                        rb.x, rb.y,
                        rb.x + rb.width  as i32,
                        rb.y + rb.height as i32,
                    )
                );
                // Readback complete — clear transform state. The new pixels are uploaded for the next frame.
                ui.ctx().request_repaint();
                self.raster_transform_state = None;
            }
        }

        // Consume warp/liquify readback results: create RasterFillAction and clean up.
        if let Ok(mut results) = WARP_READBACK_RESULTS
            .get_or_init(|| Arc::new(Mutex::new(std::collections::HashMap::new())))
            .lock()
        {
            if let Some(rb) = results.remove(&self.instance_id) {
                // The changed pixels are uploaded for the next frame
                ui.ctx().request_repaint();
                if rb.is_float_warp {
                    // Float warp: update the floating selection's pixel data and GPU canvas.
                    // Do NOT write to kf.raw_pixels (it belongs to the full-canvas keyframe).
                    if let Some(float_sel) = shared.selection.raster_floating.as_mut() {
                        float_sel.pixels = std::sync::Arc::new(rb.after_pixels);
                        float_sel.canvas_id = rb.display_canvas_id;
                    }
                    // Release the old anchor canvas (float's original canvas_id, now replaced).
                    self.pending_canvas_removal = Some(rb.anchor_canvas_id);
                } else {
                    use lightningbeam_core::actions::raster_fill::RasterFillAction;
                    let action = RasterFillAction::new(
                        rb.layer_id, rb.time,
                        rb.before_pixels, rb.after_pixels,
                        rb.width, rb.height,
                    ).with_description("Warp");
                    let _ = shared.action_executor.execute(Box::new(action));

                    // Clean up display canvas (deferred: keep alive this frame to avoid flash).
                    self.pending_canvas_removal = Some(rb.display_canvas_id);
                    self.pending_canvas_removals.push(rb.anchor_canvas_id);
                }

                self.painting_canvas = None;
                // Clear tool state.
                if let Some(ws) = self.warp_state.take() {
                    let _ = (ws.anchor_canvas_id, ws.disp_buf_id);
                }
                if let Some(ls) = self.liquify_state.take() {
                    let _ = (ls.anchor_canvas_id, ls.disp_buf_id);
                }
            }
        }

        // Clear transform state if the float was committed externally (by another tool),
        // or if the user switched away from the Transform tool without finishing.
        {
            use lightningbeam_core::tool::Tool;
            let float_gone  = shared.selection.raster_floating.is_none();
            let not_transform = !matches!(*shared.selected_tool, Tool::Transform);
            if (float_gone || not_transform) && self.raster_transform_state.is_some() {
                // If a transform was applied but not yet committed, queue the final dispatch now.
                let needs_dispatch = self.raster_transform_state.as_ref()
                    .map_or(false, |ts| ts.transform_applied && !ts.wants_apply);
                if needs_dispatch {
                    let dispatch = {
                        let ts = self.raster_transform_state.as_ref().unwrap();
                        let (new_w, new_h, new_x, new_y, a00, a01, a10, a11, b0, b1) =
                            Self::compute_transform_params(ts.anchor_w, ts.anchor_h, ts.cx, ts.cy, ts.scale_x, ts.scale_y, ts.angle);
                        PendingTransformDispatch {
                            anchor_canvas_id: ts.anchor_canvas_id,
                            anchor_pixels:    ts.anchor_pixels.clone(),
                            anchor_w: ts.anchor_w, anchor_h: ts.anchor_h,
                            display_canvas_id: ts.display_canvas_id,
                            new_x, new_y, new_w, new_h,
                            a00, a01, a10, a11, b0, b1,
                            is_final_commit: true,
                        }
                    };
                    self.pending_transform_dispatch = Some(dispatch);
                    self.raster_transform_state.as_mut().unwrap().wants_apply = true;
                    // Don't clear state yet — wait for readback (handles stay visible 1 frame).
                } else if !self.raster_transform_state.as_ref().map_or(false, |ts| ts.wants_apply) {
                    // No pending dispatch — just clear.
                    self.raster_transform_state = None;
                }
            }
        }

        // Clear warp/liquify state if user switched away without committing.
        {
            use lightningbeam_core::tool::Tool;
            let not_warp    = !matches!(*shared.selected_tool, Tool::Warp);
            let not_liquify = !matches!(*shared.selected_tool, Tool::Liquify);

            if not_warp && self.warp_state.is_some() {
                if let Some(ws) = self.warp_state.take() {
                    if ws.warp_applied && !ws.wants_commit {
                        // Queue final commit so work isn't lost.
                        let disp_data = Self::extract_grid_disps(&ws.control_points);
                        self.pending_warp_ops.push(PendingWarpOp::WarpApply {
                            anchor_canvas_id: ws.anchor_canvas_id,
                            disp_buf_id: ws.disp_buf_id,
                            display_canvas_id: ws.display_canvas_id,
                            disp_data: Some(disp_data),
                            grid_cols: ws.grid_cols,
                            grid_rows: ws.grid_rows,
                            final_commit: true,
                            layer_id: ws.layer_id,
                            time: ws.time,
                            is_float_warp: ws.float_offset.is_some(),
                        });
                    } else {
                        // No changes or already committing — just discard.
                        self.pending_canvas_removal = Some(ws.display_canvas_id);
                        self.painting_canvas = None;
                    }
                }
            }

            if not_liquify && self.liquify_state.is_some() {
                if let Some(ls) = self.liquify_state.take() {
                    if ls.liquify_applied && !ls.wants_commit {
                        self.pending_warp_ops.push(PendingWarpOp::LiquifyApply {
                            anchor_canvas_id: ls.anchor_canvas_id,
                            disp_buf_id: ls.disp_buf_id,
                            display_canvas_id: ls.display_canvas_id,
                            final_commit: true,
                            layer_id: ls.layer_id,
                            time: ls.time,
                            is_float_warp: ls.float_offset.is_some(),
                        });
                    } else {
                        self.pending_canvas_removal = Some(ls.display_canvas_id);
                        self.painting_canvas = None;
                    }
                }
            }
        }

        // Handle input for pan/zoom and tool controls
        self.handle_input(ui, rect, shared);

        // Drive the in-place text editor (hidden egui field → Vello caret).
        self.update_text_editing(ui, rect, shared);

        // Handle asset drag-and-drop from Asset Library
        if let Some(dragging) = shared.dragging_asset.clone() {
            if let Some(pointer_pos) = ui.ctx().pointer_interact_pos() {
                // Check if pointer is over the stage
                if rect.contains(pointer_pos) {
                    // Visual feedback: draw ghost preview at cursor
                    let preview_size = egui::vec2(60.0, 40.0);
                    let preview_rect = egui::Rect::from_center_size(pointer_pos, preview_size);
                    ui.painter().rect_filled(
                        preview_rect,
                        4.0,
                        egui::Color32::from_rgba_unmultiplied(100, 150, 255, 100),
                    );
                    ui.painter().rect_stroke(
                        preview_rect,
                        4.0,
                        egui::Stroke::new(2.0, egui::Color32::WHITE),
                        egui::StrokeKind::Middle,
                    );
                    ui.painter().text(
                        preview_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        &dragging.name,
                        egui::FontId::proportional(10.0),
                        egui::Color32::WHITE,
                    );

                    // Handle drop on mouse release
                    if self.rsp_any_released(ui) {
                        eprintln!("DEBUG STAGE DROP: Dropping clip type {:?}, linked_audio: {:?}",
                            dragging.clip_type, dragging.linked_audio_clip_id);

                        // Convert screen position to world coordinates
                        let canvas_pos = pointer_pos - rect.min;
                        let world_pos = (canvas_pos - self.pan_offset) / self.zoom;

                        // Use playhead time (seconds); the beats placement position for clips.
                        let drop_time = *shared.playback_time;
                        let drop_beats = shared.action_executor.document().tempo_map().seconds_to_beats(Seconds(drop_time));
                        // 5-second default effect duration as a beats span at the drop point.
                        let effect_dur_beats = {
                            let tmap = shared.action_executor.document().tempo_map();
                            tmap.seconds_to_beats(tmap.beats_to_seconds(drop_beats) + Seconds(5.0)) - drop_beats
                        };

                        // Find or create a compatible layer
                        let document = shared.action_executor.document();
                        let mut target_layer_id = None;

                        // Check if active layer is compatible
                        if let Some(active_id) = shared.active_layer_id {
                            if let Some(layer) = document.get_layer(active_id) {
                                if super::layer_matches_clip_type(layer, dragging.clip_type) {
                                    target_layer_id = Some(*active_id);
                                }
                            }
                        }

                        // If no compatible active layer, we need to create a new layer
                        if target_layer_id.is_none() {
                            // Create new layer
                            let layer_name = format!("{} Layer", match dragging.clip_type {
                                DragClipType::Vector => "Vector",
                                DragClipType::Video => "Video",
                                DragClipType::AudioSampled => "Audio",
                                DragClipType::AudioMidi => "MIDI",
                                DragClipType::Image => "Image",
                                DragClipType::Effect => "Effect",
                            });
                            let new_layer = super::create_layer_for_clip_type(dragging.clip_type, &layer_name);

                            // Create add layer action
                            let mut add_layer_action = lightningbeam_core::actions::AddLayerAction::new(new_layer);

                            // Execute immediately to get the layer ID
                            let _ = add_layer_action.execute(shared.action_executor.document_mut());
                            target_layer_id = add_layer_action.created_layer_id();

                            // Update active layer to the new layer
                            if let Some(layer_id) = target_layer_id {
                                *shared.active_layer_id = Some(layer_id);
                            }
                        }

                        // Add clip instance or shape to the target layer
                        if let Some(layer_id) = target_layer_id {
                            // For images, create a shape with image fill instead of a clip instance
                            if dragging.clip_type == DragClipType::Image {
                                // Image-filled rectangle at the drop point (centered), native size.
                                let dims = shared.action_executor.document()
                                    .get_image_asset(&dragging.clip_id)
                                    .map(|a| (a.width as f64, a.height as f64));
                                if let Some((img_w, img_h)) = dims {
                                    let x = world_pos.x as f64 - img_w / 2.0;
                                    let y = world_pos.y as f64 - img_h / 2.0;
                                    let action = lightningbeam_core::actions::AddShapeAction::image_rect(
                                        layer_id, drop_time, x, y, img_w, img_h, dragging.clip_id,
                                    );
                                    let _ = shared.action_executor.execute(Box::new(action));
                                }
                            } else if dragging.clip_type == DragClipType::Effect {
                                // Handle effect drops specially
                                // Get effect definition from registry or document
                                let effect_def = lightningbeam_core::effect_registry::EffectRegistry::get_by_id(&dragging.clip_id)
                                    .or_else(|| shared.action_executor.document().get_effect_definition(&dragging.clip_id).cloned());

                                if let Some(def) = effect_def {
                                    // Ensure effect definition is in document (copy from registry if built-in)
                                    if shared.action_executor.document().get_effect_definition(&def.id).is_none() {
                                        shared.action_executor.document_mut().add_effect_definition(def.clone());
                                    }

                                    // Create clip instance for effect with 5 second default duration
                                    let clip_instance = ClipInstance::new(def.id)
                                        .with_timeline_start(drop_beats)
                                        .with_timeline_duration(effect_dur_beats);

                                    // Use AddEffectAction for effect layers
                                    let action = lightningbeam_core::actions::AddEffectAction::new(
                                        layer_id,
                                        clip_instance,
                                    );
                                    shared.pending_actions.push(Box::new(action));
                                }
                            } else {
                                // For clips, create a clip instance
                                let mut clip_instance = ClipInstance::new(dragging.clip_id)
                                    .with_timeline_start(drop_beats);

                                // For video clips, scale to fit and center in document
                                if dragging.clip_type == DragClipType::Video {
                                    if let Some((video_width, video_height)) = dragging.dimensions {
                                        let doc_width = shared.action_executor.document().width;
                                        let doc_height = shared.action_executor.document().height;

                                        // Calculate scale to fit (use minimum to preserve aspect ratio)
                                        let scale_x = doc_width / video_width;
                                        let scale_y = doc_height / video_height;
                                        let uniform_scale = scale_x.min(scale_y);

                                        clip_instance.transform.scale_x = uniform_scale;
                                        clip_instance.transform.scale_y = uniform_scale;

                                        // Center the video in the document
                                        let scaled_width = video_width * uniform_scale;
                                        let scaled_height = video_height * uniform_scale;
                                        let center_x = (doc_width - scaled_width) / 2.0;
                                        let center_y = (doc_height - scaled_height) / 2.0;

                                        clip_instance.transform.x = center_x;
                                        clip_instance.transform.y = center_y;
                                    }
                                } else {
                                    // Audio clips use mouse drop position
                                    clip_instance.transform.x = world_pos.x as f64;
                                    clip_instance.transform.y = world_pos.y as f64;
                                }

                                // Save instance ID for potential grouping
                                let video_instance_id = clip_instance.id;

                                // Create and queue action for video
                                let action = lightningbeam_core::actions::AddClipInstanceAction::new(
                                    layer_id,
                                    clip_instance,
                                );
                                shared.pending_actions.push(Box::new(action));

                                // If video has linked audio, auto-place it and create group
                                if let Some(linked_audio_clip_id) = dragging.linked_audio_clip_id {
                                    eprintln!("DEBUG STAGE: Video has linked audio clip: {}", linked_audio_clip_id);

                                    // Find or create sampled audio track
                                    let audio_layer_id = {
                                        let doc = shared.action_executor.document();
                                        let result = super::find_sampled_audio_track(doc);
                                        if let Some(id) = result {
                                            eprintln!("DEBUG STAGE: Found existing audio track: {}", id);
                                        } else {
                                            eprintln!("DEBUG STAGE: No existing audio track found");
                                        }
                                        result
                                    }.unwrap_or_else(|| {
                                        eprintln!("DEBUG STAGE: Creating new audio track");
                                        // Create new sampled audio layer
                                        let audio_layer = AudioLayer::new_sampled("Audio Track");
                                        let layer_id = shared.action_executor.document_mut().root.add_child(
                                            AnyLayer::Audio(audio_layer)
                                        );
                                        eprintln!("DEBUG STAGE: Created audio layer with ID: {}", layer_id);
                                        layer_id
                                    });

                                    eprintln!("DEBUG STAGE: Using audio layer ID: {}", audio_layer_id);

                                    // Create audio clip instance at same timeline position
                                    let audio_instance = ClipInstance::new(linked_audio_clip_id)
                                        .with_timeline_start(drop_beats);
                                    let audio_instance_id = audio_instance.id;

                                    eprintln!("DEBUG STAGE: Created audio instance: {} for clip: {}", audio_instance_id, linked_audio_clip_id);

                                    // Queue audio action
                                    let audio_action = lightningbeam_core::actions::AddClipInstanceAction::new(
                                        audio_layer_id,
                                        audio_instance,
                                    );
                                    shared.pending_actions.push(Box::new(audio_action));
                                    eprintln!("DEBUG STAGE: Queued audio action, total pending: {}", shared.pending_actions.len());

                                    // Create instance group linking video and audio
                                    let mut group = lightningbeam_core::instance_group::InstanceGroup::new();
                                    group.add_member(layer_id, video_instance_id);
                                    group.add_member(audio_layer_id, audio_instance_id);
                                    shared.action_executor.document_mut().add_instance_group(group);
                                    eprintln!("DEBUG STAGE: Created instance group");
                                } else {
                                    eprintln!("DEBUG STAGE: Video has NO linked audio clip!");
                                }
                            }
                        }

                        // Clear drag state
                        *shared.dragging_asset = None;
                    }
                }
            }
        }

        // Register handler for pending view actions (two-phase dispatch)
        // Priority: Mouse-over (0-99) > Fallback Stage(1000) > Fallback Timeline(1001) etc.
        const STAGE_MOUSE_OVER_PRIORITY: u32 = 0;
        const STAGE_FALLBACK_PRIORITY: u32 = 1000;

        let mouse_over = ui.rect_contains_pointer(rect);

        // Determine our priority for this action
        let our_priority = if mouse_over {
            STAGE_MOUSE_OVER_PRIORITY  // High priority - mouse is over this pane
        } else {
            STAGE_FALLBACK_PRIORITY    // Low priority - just a fallback option
        };

        // Check if we should register as a handler (better priority than current best)
        let should_register = shared.pending_view_action.is_some() &&
            shared.fallback_pane_priority.map_or(true, |p| our_priority < p);

        if should_register {
            // Update fallback priority tracker
            *shared.fallback_pane_priority = Some(our_priority);

            // Register as a handler (don't execute yet - that happens after all panes render)
            if let Some(action) = &shared.pending_view_action {
                use crate::menu::MenuAction;

                // Determine zoom center point
                let center = if mouse_over {
                    // Use mouse position for zoom-to-cursor
                    let mouse_pos = ui.input(|i| i.pointer.hover_pos()).unwrap_or(rect.center());
                    mouse_pos - rect.min
                } else {
                    // Use center of viewport for fallback
                    rect.size() / 2.0
                };

                // Only register for actions we can handle
                match action {
                    MenuAction::ZoomIn | MenuAction::ZoomOut |
                    MenuAction::ActualSize | MenuAction::RecenterView => {
                        shared.pending_handlers.push(super::ViewActionHandler {
                            priority: our_priority,
                            pane_path: _path.clone(),
                            zoom_center: center,
                        });
                    }
                    _ => {
                        // Not a view action we handle - reset priority so others can try
                        *shared.fallback_pane_priority = None;
                    }
                }
            }
        }

        // Calculate drag delta for preview rendering (clip-local space)
        let drag_delta = if let lightningbeam_core::tool::ToolState::DraggingSelection { ref start_mouse, .. } = shared.tool_state {
            // Get current mouse position in clip-local coordinates (matching start_mouse)
            if let Some(mouse_pos) = ui.input(|i| i.pointer.hover_pos()) {
                let mouse_canvas_pos = mouse_pos - rect.min;
                let world_mouse_doc = (mouse_canvas_pos - self.pan_offset) / self.zoom;
                let world_mouse = self.doc_to_clip_local(world_mouse_doc, shared);

                let delta_x = world_mouse.x as f64 - start_mouse.x;
                let delta_y = world_mouse.y as f64 - start_mouse.y;

                Some(vello::kurbo::Vec2::new(delta_x, delta_y))
            } else {
                None
            }
        } else {
            None
        };

        // Compute mouse world position for hover hit testing in the Vello callback
        let mouse_world_pos = ui.input(|i| i.pointer.hover_pos())
            .filter(|pos| rect.contains(*pos))
            .map(|pos| {
                let canvas_pos = pos - rect.min;
                let doc_pos = (canvas_pos - self.pan_offset) / self.zoom;
                let local = self.doc_to_clip_local(doc_pos, shared);
                vello::kurbo::Point::new(local.x as f64, local.y as f64)
            });

        // Compute transform_display for the VelloCallback.
        // Only override the float blit once the display canvas has actual content
        // (transform_applied = true). Before the first drag, show the regular float canvas.
        let transform_display = self.raster_transform_state.as_ref()
            .filter(|ts| ts.transform_applied)
            .map(|ts| {
                let (new_w, new_h, new_x, new_y, ..) = Self::compute_transform_params(
                    ts.anchor_w, ts.anchor_h, ts.cx, ts.cy, ts.scale_x, ts.scale_y, ts.angle,
                );
                TransformDisplayInfo {
                    display_canvas_id: ts.display_canvas_id,
                    x: new_x, y: new_y, w: new_w, h: new_h,
                }
            });

        // A skin mesh is being built on a worker thread and the render callback collects it, so
        // keep frames coming until it lands.
        if crate::gpu_brush::SKIN_BUILDS_PENDING.load(std::sync::atomic::Ordering::Relaxed) {
            ui.ctx().request_repaint();
        }

        // Compute warp_display: show the warp/liquify display canvas in place of the layer
        // (for full-layer warp) or as float blit override (for float warp via transform_display).
        let warp_display = self.warp_state.as_ref()
            .filter(|ws| ws.warp_applied && ws.float_offset.is_none())
            .map(|ws| (ws.layer_id, ws.display_canvas_id))
            .or_else(|| self.liquify_state.as_ref()
                .filter(|ls| ls.liquify_applied && ls.float_offset.is_none())
                .map(|ls| (ls.layer_id, ls.display_canvas_id)));

        // For float warp/liquify: override the float blit with the display canvas.
        let transform_display = transform_display.or_else(|| {
            self.warp_state.as_ref()
                .and_then(|ws| ws.float_offset.map(|(ox, oy)| TransformDisplayInfo {
                    display_canvas_id: ws.display_canvas_id,
                    x: ox, y: oy, w: ws.anchor_w, h: ws.anchor_h,
                }))
        }).or_else(|| {
            self.liquify_state.as_ref()
                .and_then(|ls| ls.float_offset.map(|(ox, oy)| TransformDisplayInfo {
                    display_canvas_id: ls.display_canvas_id,
                    x: ox, y: oy, w: ls.anchor_w, h: ls.anchor_h,
                }))
        });

        // Scan for raster keyframes whose texture_dirty flag was set since last frame
        // (e.g. by undo/redo or a stroke action execute/rollback). Must run BEFORE
        // document_arc() is called below so that Arc::make_mut does not clone the document.
        {
            let doc = shared.action_executor.document_mut();
            fn collect_dirty(layers: &mut [lightningbeam_core::layer::AnyLayer], out: &mut Vec<uuid::Uuid>) {
                for layer in layers.iter_mut() {
                    match layer {
                        lightningbeam_core::layer::AnyLayer::Raster(rl) => {
                            for kf in &mut rl.keyframes {
                                if kf.texture_dirty {
                                    out.push(kf.id);
                                    kf.texture_dirty = false;
                                }
                            }
                        }
                        // Recurse into groups: a raster nested in a group dirties its keyframe on
                        // commit/undo just like a top-level one, and its GPU cache must be
                        // invalidated too, or the committed stroke never re-uploads.
                        lightningbeam_core::layer::AnyLayer::Group(g) => {
                            collect_dirty(&mut g.children, out);
                        }
                        _ => {}
                    }
                }
            }
            collect_dirty(&mut doc.root.children, &mut self.pending_layer_cache_removals);
        }

        // Use egui's custom painting callback for Vello
        // document_arc() returns Arc<Document> - cheap pointer copy, not deep clone
        let callback = VelloCallback { ctx: VelloRenderContext {
            rect,
            pan_offset: self.pan_offset,
            zoom: self.zoom,
            instance_id: self.instance_id,
            document: shared.action_executor.document_arc(),
            tool_state: shared.tool_state.clone(),
            onion: shared.onion,
            container_path: shared.container_path.clone(),
            is_playing: *shared.is_playing,
            active_layer_id: *shared.active_layer_id,
            text_edit: self.text_edit_layer.and_then(|id| {
                self.text_edit_cursor.map(|(s, e)| (id, s, e))
            }),
            drag_delta,
            selection: shared.selection.clone(),
            fill_color: *shared.fill_color,
            stroke_color: *shared.stroke_color,
            stroke_width: *shared.stroke_width,
            selected_tool: *shared.selected_tool,
            fill_enabled: *shared.fill_enabled,
            eyedropper_request: self.pending_eyedropper_sample,
            playback_time: *shared.playback_time,
            video_manager: shared.video_manager.clone(),
            target_format: shared.target_format,
            editing_clip_id: shared.editing_clip_id,
            editing_instance_id: shared.editing_instance_id,
            editing_parent_layer_id: shared.editing_parent_layer_id,
            mouse_world_pos,
            webcam_frame: shared.webcam_frame.clone(),
            pending_raster_dabs: self.pending_raster_dabs.take(),
            pending_transform_dispatch: self.pending_transform_dispatch.take(),
            transform_display,
            pending_warp_ops: std::mem::take(&mut self.pending_warp_ops),
            warp_display,
            bone_pose_preview: self.live_bone_pose(ui, rect),
            pending_gradient_op: self.pending_gradient_op.take(),
            instance_id_for_readback: self.instance_id,
            painting_canvas: self.painting_canvas,
            pending_canvas_removal: self.pending_canvas_removal.take(),
            painting_float: self.painting_float,
            brush_preview_pixels: shared.brush_preview_pixels.clone(),
            active_tool_render: self.active_raster_tool.as_ref().map(|(_, ws)| {
                crate::raster_tool::ActiveToolRender {
                    b_canvas_id: ws.b_canvas_id,
                    x: ws.x, y: ws.y,
                    width: ws.width, height: ws.height,
                    layer_id: match &ws.source {
                        crate::raster_tool::WorkspaceSource::Layer { layer_id, .. } => Some(*layer_id),
                        crate::raster_tool::WorkspaceSource::Float => None,
                    },
                }
            }),
            pending_canvas_removals: std::mem::take(&mut self.pending_canvas_removals),
            pending_workspace_init: self.pending_workspace_init.take(),
            pending_tool_gpu_work: self.active_raster_tool.as_mut()
                .and_then(|(tool, _)| tool.take_pending_gpu_work()),
            pending_layer_cache_removals: std::mem::take(&mut self.pending_layer_cache_removals),
            pending_tool_readback_b: self.pending_tool_readback_b.take(),
            pending_layer_texture_adoption: self.pending_layer_texture_adoption.take(),
            raster_fault_requests: std::sync::Arc::clone(shared.raster_fault_requests),
        }};

        let cb = egui_wgpu::Callback::new_paint_callback(
            rect,
            callback,
        );

        ui.painter().add(cb);

        self.show_placeholders(ui, rect, shared);

        // Gradient direction arrow overlay for vector gradient drags.
        if matches!(*shared.selected_tool, lightningbeam_core::tool::Tool::Gradient) {
            if let Some(ref gs) = self.vector_gradient_state {
                let mut painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::new("vgrad_arrow"),
                ));
                painter.set_clip_rect(rect);
                let w2s = |w: egui::Vec2| -> egui::Pos2 {
                    rect.min + self.pan_offset + w * self.zoom
                };
                let p0 = w2s(gs.start);
                let p1 = w2s(gs.end);
                painter.line_segment([p0, p1], egui::Stroke::new(2.0, egui::Color32::WHITE));
                painter.circle_stroke(p0, 5.0, egui::Stroke::new(1.5, egui::Color32::WHITE));
                painter.circle_filled(p1, 4.0, egui::Color32::WHITE);
            }
        }

        // Render breadcrumb navigation showing the full editing path (root → … → current clip).
        if !shared.editing_clip_path.is_empty() {
            let font = egui::FontId::proportional(13.0);
            let sep = " > ";
            // Segments: "Scene 1" (root) + each clip name. `target` = depth to exit to when clicked
            // (root → 0; clip at path index k → k+1); the current (last) level isn't clickable.
            let segments: Vec<(String, Option<usize>)> = {
                let document = shared.action_executor.document();
                let n = shared.editing_clip_path.len();
                let mut segs: Vec<(String, Option<usize>)> = vec![("Scene 1".to_string(), Some(0))];
                for (k, cid) in shared.editing_clip_path.iter().enumerate() {
                    let name = document
                        .get_vector_clip(cid)
                        .map(|c| c.name.clone())
                        .unwrap_or_else(|| "Unknown".to_string());
                    segs.push((name, if k + 1 == n { None } else { Some(k + 1) }));
                }
                segs
            };

            let bx = rect.min.x + 10.0;
            let by = rect.min.y + 10.0;

            // Background pill sized to the whole path.
            let full: String = segments
                .iter()
                .enumerate()
                .map(|(i, (s, _))| if i == 0 { s.clone() } else { format!("{sep}{s}") })
                .collect();
            let full_galley = ui.painter().layout_no_wrap(full, font.clone(), egui::Color32::WHITE);
            let pill = egui::Rect::from_min_size(egui::pos2(bx, by), full_galley.size() + egui::vec2(16.0, 8.0));
            ui.painter().rect_filled(pill, 4.0, egui::Color32::from_rgba_unmultiplied(0, 0, 0, 180));

            // Draw segments left → right; clickable ancestors in blue.
            let mut x = bx + 8.0;
            let y = by + 4.0;
            let mut clicked_target: Option<usize> = None;
            for (i, (name, target)) in segments.iter().enumerate() {
                if i > 0 {
                    let sg = ui.painter().layout_no_wrap(sep.to_string(), font.clone(), egui::Color32::from_gray(160));
                    let sw = sg.size().x;
                    ui.painter().galley(egui::pos2(x, y), sg, egui::Color32::from_gray(160));
                    x += sw;
                }
                let color = if target.is_some() {
                    egui::Color32::from_rgb(120, 180, 255)
                } else {
                    egui::Color32::WHITE
                };
                let g = ui.painter().layout_no_wrap(name.clone(), font.clone(), color);
                let seg_rect = egui::Rect::from_min_size(egui::pos2(x, y), g.size());
                if let Some(depth) = target {
                    let resp = ui.allocate_rect(seg_rect, egui::Sense::click());
                    if resp.clicked() {
                        clicked_target = Some(*depth);
                    }
                    if resp.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                }
                ui.painter().galley(seg_rect.min, g, color);
                x += seg_rect.width();
            }
            if let Some(depth) = clicked_target {
                *shared.pending_exit_to_depth = Some(depth);
            }
        }

        // Render vector editing overlays (vertices, control points, etc.)
        self.render_vector_editing_overlays(ui, rect, shared);

        // Raster selection overlays: marching ants + floating selection texture
        self.render_raster_selection_overlays(ui, rect, shared);

        // Raster transform handles (drawn after Vello scene so they appear on top)
        if let Some(ref ts) = self.raster_transform_state {
            let zoom = self.zoom;
            let pan  = self.pan_offset;
            Self::draw_raster_transform_handles_static(ui, rect, ts, zoom, pan);
        }

        // Weight-paint heatmap (under the skeleton overlay so bones stay visible on top)
        self.render_weight_overlay(ui, rect, shared);

        // Bone-tool skeleton overlay (drawn here so it persists regardless of pointer position)
        self.render_bone_overlay(ui, rect, shared);

        // Render snap indicator (works for all tools, not just Select/BezierEdit)
        self.render_snap_indicator(ui, rect, shared);

        // Shared stage hint box (bottom-left), populated by tools during input handling
        self.render_stage_hints(ui, rect);

        // Draw ghost cursor during test mode replay
        #[cfg(debug_assertions)]
        if let Some((wx, wy)) = shared.test_mode.replay_cursor_pos {
            // Convert world-space position to screen-space
            let screen_pos = rect.min + self.pan_offset + egui::vec2(wx as f32, wy as f32) * self.zoom;
            let painter = ui.painter_at(rect);
            // Crosshair
            let arm = 10.0;
            let stroke = egui::Stroke::new(1.5, egui::Color32::from_rgba_unmultiplied(255, 100, 100, 200));
            painter.line_segment(
                [screen_pos - egui::vec2(arm, 0.0), screen_pos + egui::vec2(arm, 0.0)],
                stroke,
            );
            painter.line_segment(
                [screen_pos - egui::vec2(0.0, arm), screen_pos + egui::vec2(0.0, arm)],
                stroke,
            );
            // Circle
            painter.circle_stroke(
                screen_pos,
                6.0,
                egui::Stroke::new(1.5, egui::Color32::from_rgba_unmultiplied(255, 100, 100, 200)),
            );
        }

        // Draw clone source indicator when clone stamp or healing brush tool is selected.
        let tool_uses_alt = crate::tools::raster_tool_def(shared.selected_tool)
            .map_or(false, |d| d.uses_alt_click());
        if tool_uses_alt {
            if shared.raster_settings.source_pick == SourcePick::Waiting {
                let text = ui.painter().layout_no_wrap(
                    "Touch where to copy from".to_owned(),
                    egui::TextStyle::Body.resolve(ui.style()),
                    egui::Color32::WHITE,
                );
                let at = egui::Rect::from_center_size(rect.center_top() + egui::vec2(0.0, 28.0), text.size());
                let painter = ui.painter_at(rect);
                painter.rect_filled(at.expand2(egui::vec2(12.0, 6.0)), 6.0, egui::Color32::from_black_alpha(180));
                painter.galley(at.min, text, egui::Color32::WHITE);
            }
            if let Some(src_world) = shared.raster_settings.clone_source {
                let src_canvas = egui::vec2(
                    src_world.x * self.zoom + self.pan_offset.x,
                    src_world.y * self.zoom + self.pan_offset.y,
                );
                let src_screen = rect.min + src_canvas;
                let painter = ui.painter_at(rect);
                let r = 8.0_f32;    // circle radius
                let arm = 14.0_f32; // arm half-length (extends past the circle)
                let gap = r + 2.0;  // gap between circle edge and arm start
                for (width, color) in [
                    (3.0_f32, egui::Color32::BLACK),
                    (1.5_f32, egui::Color32::WHITE),
                ] {
                    let s = egui::Stroke::new(width, color);
                    painter.circle_stroke(src_screen, r, s);
                    painter.line_segment([src_screen - egui::vec2(arm, 0.0), src_screen - egui::vec2(gap, 0.0)], s);
                    painter.line_segment([src_screen + egui::vec2(gap, 0.0), src_screen + egui::vec2(arm, 0.0)], s);
                    painter.line_segment([src_screen - egui::vec2(0.0, arm), src_screen - egui::vec2(0.0, gap)], s);
                    painter.line_segment([src_screen + egui::vec2(0.0, gap), src_screen + egui::vec2(0.0, arm)], s);
                }
            }
        }

        let (doc_width, doc_height) = {
            let document = shared.action_executor.document();
            (document.width, document.height)
        };
        if !shared.action_executor.document().has_visual_layers() {
            // Where the canvas would be, and why it isn't
            let canvas = egui::Rect::from_min_size(
                rect.min + self.pan_offset,
                egui::vec2(doc_width as f32, doc_height as f32) * self.zoom,
            );
            let painter = ui.painter_at(rect);
            let color = ui.visuals().weak_text_color();
            let stroke = egui::Stroke::new(1.5, color);
            let corners = [canvas.left_top(), canvas.right_top(), canvas.right_bottom(), canvas.left_bottom(), canvas.left_top()];
            for side in corners.windows(2) {
                painter.extend(egui::Shape::dashed_line(side, stroke, 8.0, 6.0));
            }
            painter.text(
                // In the middle of as much of it as is in view
                Some(canvas.intersect(rect)).filter(|r| r.is_positive()).unwrap_or(rect).center(),
                egui::Align2::CENTER_CENTER,
                "No visual layers",
                egui::FontId::proportional(16.0),
                color,
            );
        }
        let axis = |doc_size: f64, pan: f32, visible: f32| {
            crate::widgets::ScrollAxis::with_margin((0.0, doc_size * self.zoom as f64), -pan as f64, visible as f64)
        };
        let (new_x, new_y) = scrollbars.show(
            ui,
            ui.id().with((_path, "stage")),
            rect,
            axis(doc_width, self.pan_offset.x, rect.width()),
            axis(doc_height, self.pan_offset.y, rect.height()),
        );
        if let Some(x) = new_x {
            self.pan_offset.x = -x as f32;
        }
        if let Some(y) = new_y {
            self.pan_offset.y = -y as f32;
        }

        // How big the size is that's being changed in the tool's settings. High up, where the mobile UI's
        // settings don't cover it.
        if let Some(radius) = shared.raster_settings.size_preview.take() {
            let at = egui::pos2(rect.center().x, rect.top() + rect.height() * 0.3);
            let on_raster = shared.active_layer_id
                .and_then(|id| shared.action_executor.document().get_layer(&id))
                .is_some_and(|l| matches!(l, lightningbeam_core::layer::AnyLayer::Raster(_)));
            if on_raster && crate::tools::raster_tool_def(shared.selected_tool).is_some() {
                self.draw_brush_cursor(ui, rect, at, shared);
            } else {
                for (width, color) in [(3.0, egui::Color32::BLACK), (1.5, egui::Color32::WHITE)] {
                    ui.painter_at(rect).circle_stroke(at, (radius * self.zoom).max(1.0), egui::Stroke::new(width, color));
                }
            }
        }

        // Set custom tool cursor when pointer is over the stage canvas.
        // Raster paint tools get a brush-size outline; everything else uses the SVG cursor.
        if let Some(pos) = ui.input(|i| i.pointer.hover_pos()) {
            if rect.contains(pos) {
                use lightningbeam_core::tool::Tool;
                let is_raster_paint = matches!(
                    *shared.selected_tool,
                    Tool::Draw | Tool::Pencil | Tool::Pen | Tool::Airbrush
                    | Tool::Erase | Tool::Smudge
                    | Tool::CloneStamp | Tool::HealingBrush | Tool::PatternStamp
                    | Tool::DodgeBurn | Tool::Sponge | Tool::BlurSharpen
                    | Tool::QuickSelect
                ) && shared.active_layer_id.and_then(|id| {
                    shared.action_executor.document().get_layer(&id)
                }).map_or(false, |l| matches!(l, lightningbeam_core::layer::AnyLayer::Raster(_)));

                // Only override the cursor when no higher-order layer (e.g. a modal dialog)
                // is covering the canvas at this position.
                let canvas_is_topmost = ui.ctx()
                    .layer_id_at(pos)
                    .map_or(true, |l| l == ui.layer_id());

                if is_raster_paint && canvas_is_topmost {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::None);
                    self.draw_brush_cursor(ui, rect, pos, shared);
                } else if is_raster_paint {
                    // A modal is covering the canvas — let the system cursor show normally.
                } else {
                    crate::custom_cursor::set(
                        ui.ctx(),
                        crate::custom_cursor::CustomCursor::from_tool(*shared.selected_tool),
                    );
                }
            }
        }
    }

    fn name(&self) -> &str {
        "Stage"
    }
}

/// The color the paint bucket fills with. Like the brush, the bucket chooses between the
/// foreground (stroke) and background (fill) swatch — see `RasterToolSettings::fill_use_fg`.
fn bucket_color(shared: &SharedPaneState) -> egui::Color32 {
    if shared.raster_settings.fill_use_fg {
        *shared.stroke_color
    } else {
        *shared.fill_color
    }
}

#[cfg(test)]
mod skin_integration_tests {
    //! The glue between a rigged document and the skinning mesh, on a real GPU: the armature lookup,
    //! each bone's rest→posed affine, and the cel's own transform. Skips if no GPU adapter exists.

    use super::*;
    use crate::gpu_brush::{gpu_test_support::headless_gpu, GpuBrushEngine};
    use lightningbeam_core::action::Action;
    use lightningbeam_core::actions::TransformBoneAction;
    use lightningbeam_core::document::Document;
    use lightningbeam_core::layer::{AnyLayer, GroupLayer};
    use lightningbeam_core::object::Transform;
    use lightningbeam_core::raster_layer::{RasterKeyframe, RasterLayer};
    use lightningbeam_core::skeleton::{Bone, Skeleton};
    use uuid::Uuid;

    const W: u32 = 128;
    const H: u32 = 64;

    struct Rig {
        doc: Document,
        group_id: Uuid,
        layer_id: Uuid,
        bone_id: Uuid,
        bone_rest: Transform,
    }

    /// A group with one bone whose joint is at `joint` (document space) and one raster layer holding
    /// a 16 px-tall green bar through the joint's row, weighted to the bone to the right of the
    /// joint. `cel` positions the cel in the document; `joint_in_cel` is where the joint falls in
    /// the cel's own pixels, which is where the bar and the weights are put.
    fn rig(joint: (f64, f64), cel: Transform, joint_in_cel: (u32, u32)) -> Rig {
        let (jx, jy) = joint_in_cel;
        let mut pixels = vec![0u8; (W * H * 4) as usize];
        for y in jy - 8..jy + 8 {
            for x in 0..W {
                let i = ((y * W + x) * 4) as usize;
                pixels[i..i + 4].copy_from_slice(&[0, 255, 0, 255]);
            }
        }
        let bone_rest = Transform { x: joint.0, y: joint.1, ..Transform::default() };
        let bone = Bone::new("arm", None, bone_rest.clone(), 64.0);
        let bone_id = bone.id;

        let mut weights = vec![0u8; (W * H) as usize];
        for y in 0..H {
            for x in jx..W {
                weights[(y * W + x) as usize] = 255;
            }
        }
        let mut kf = RasterKeyframe::new(0.0, W, H);
        kf.raw_pixels = pixels;
        kf.transform = cel;
        kf.bone_weights.insert(bone_id, weights);
        let mut layer = RasterLayer::new("art");
        layer.keyframes.push(kf);
        let layer_id = layer.layer.id;

        let mut group = GroupLayer::new("rig");
        group.add_child(AnyLayer::Raster(layer));
        group.skeleton = Some(Skeleton { bones: vec![bone] });
        let group_id = group.layer.id;
        let mut doc = Document::new("t");
        doc.root.add_child(AnyLayer::Group(group));
        Rig { doc, group_id, layer_id, bone_id, bone_rest }
    }

    fn pose(rig: &mut Rig, time: f64, rotation_degrees: f64) {
        let new = Transform { rotation: rotation_degrees, ..rig.bone_rest.clone() };
        TransformBoneAction::new(rig.group_id, rig.bone_id, time, rig.bone_rest.clone(), new)
            .execute(&mut rig.doc)
            .unwrap();
    }

    fn render(rig: &Rig, gpu: &(wgpu::Device, wgpu::Queue), engine: &mut GpuBrushEngine, time: f64) -> Option<Vec<u8>> {
        let id = skin_display_for_layer(&rig.doc, time, engine, &gpu.0, &gpu.1, rig.layer_id, None)?;
        engine.readback_canvas(&gpu.0, &gpu.1, id)
    }

    fn px(buf: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * W + x) * 4) as usize;
        [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
    }
    fn green(p: [u8; 4]) -> bool {
        p[3] >= 250 && p[1] >= 250 && p[0] <= 8 && p[2] <= 8
    }
    fn empty(p: [u8; 4]) -> bool {
        p[3] <= 4
    }

    /// Swing the arm 90° about the joint: the bar to the right of the joint ends up pointing
    /// down from it, and the half to the left (no weights) stays where it was.
    #[test]
    fn a_posed_bone_swings_its_art_about_the_joint() {
        let Some(gpu) = headless_gpu() else { return eprintln!("no GPU adapter: skipping") };
        let mut rig = rig((64.0, 32.0), Transform::default(), (64, 32));
        pose(&mut rig, 1.0, 90.0);
        let mut engine = GpuBrushEngine::new(&gpu.0);
        engine.skin_build_inline = true;

        assert!(render(&rig, &gpu, &mut engine, 0.0).is_none(), "at rest there is nothing to skin");

        let out = render(&rig, &gpu, &mut engine, 1.0).expect("posed: skinned");
        // The right half rotated about (64,32): (64+d, 32) -> (64, 32+d).
        assert!(green(px(&out, 64, 56)), "the swung bar: {:?}", px(&out, 64, 56));
        assert!(green(px(&out, 60, 50)) && green(px(&out, 68, 50)), "…with the bar's thickness across it");
        assert!(empty(px(&out, 110, 32)), "no ghost where the right half used to be: {:?}", px(&out, 110, 32));
        assert!(green(px(&out, 20, 32)), "the unweighted left half stays: {:?}", px(&out, 20, 32));
    }

    /// While the bone is still being dragged nothing is committed to the animation, but the art
    /// must already follow the mouse: the preview pose alone drives the skin, and only for the
    /// armature being dragged.
    #[test]
    fn a_pose_being_dragged_skins_before_it_is_committed() {
        let Some(gpu) = headless_gpu() else { return eprintln!("no GPU adapter: skipping") };
        let rig = rig((64.0, 32.0), Transform::default(), (64, 32));
        let mut engine = GpuBrushEngine::new(&gpu.0);
        engine.skin_build_inline = true;
        let preview = (rig.group_id, rig.bone_id, Transform { rotation: 90.0, ..rig.bone_rest.clone() });

        let id = skin_display_for_layer(&rig.doc, 0.0, &mut engine, &gpu.0, &gpu.1, rig.layer_id, Some(&preview))
            .expect("the preview pose deforms the layer");
        let out = engine.readback_canvas(&gpu.0, &gpu.1, id).unwrap();
        assert!(green(px(&out, 64, 56)), "swung to follow the drag: {:?}", px(&out, 64, 56));
        assert!(empty(px(&out, 110, 32)), "no ghost: {:?}", px(&out, 110, 32));

        // A drag on some other armature changes nothing here.
        let other = (Uuid::new_v4(), rig.bone_id, preview.2.clone());
        assert!(
            skin_display_for_layer(&rig.doc, 0.0, &mut engine, &gpu.0, &gpu.1, rig.layer_id, Some(&other)).is_none(),
            "a preview for a different armature must not deform this one"
        );
    }

    /// Same swing, but the cel is moved in the document, so the joint sits at a different place in
    /// the cel's own pixels than in document space. The pivot must still be the joint.
    #[test]
    fn a_moved_cel_still_pivots_about_the_joint() {
        let Some(gpu) = headless_gpu() else { return eprintln!("no GPU adapter: skipping") };
        // The cel is shifted by (10, 5), so the document-space joint (64, 32) is at cel pixel (54, 27).
        let cel = Transform { x: 10.0, y: 5.0, ..Transform::default() };
        let mut rig = rig((64.0, 32.0), cel, (54, 27));
        pose(&mut rig, 1.0, 90.0);
        let mut engine = GpuBrushEngine::new(&gpu.0);
        engine.skin_build_inline = true;

        let out = render(&rig, &gpu, &mut engine, 1.0).expect("posed: skinned");
        // About (54,27) in cel pixels: (54+d, 27) -> (54, 27+d).
        assert!(green(px(&out, 54, 51)), "pivot is the joint in cel space: {:?}", px(&out, 54, 51));
        // The bar is 16 px thick, so it reaches left of the painted columns (x >= 54), where the
        // old shader clipped it: art must be drawn where it lands, not only where it was painted.
        assert!(green(px(&out, 48, 51)), "the swung bar is not clipped to the painted area: {:?}", px(&out, 48, 51));
        assert!(empty(px(&out, 100, 27)), "no ghost: {:?}", px(&out, 100, 27));
        // The wrong pivot, (64,32) taken as cel pixels, would put the bar here instead.
        assert!(empty(px(&out, 64, 56)) || !green(px(&out, 64, 56)), "bar must not be at the unshifted pivot");
    }
}

#[cfg(test)]
mod float_mask_tests {
    use super::*;
    use lightningbeam_core::selection::{RasterFloatingSelection, RasterSelection};

    #[test]
    fn a_pasted_image_needs_no_mask() {
        let size = (40, 30);
        assert!(selection_covers(&RasterSelection::Rect(5, 6, 45, 36), (5, 6), size));
        assert!(!selection_covers(&RasterSelection::Rect(5, 6, 44, 36), (5, 6), size));
        assert!(!selection_covers(&RasterSelection::Lasso(vec![(0, 0), (99, 0), (99, 99)]), (5, 6), size));
    }

    #[test]
    fn mask_shows_only_the_selected_part_of_the_float() {
        // Overlaps the float's right column and hangs off its edge
        assert_eq!(float_mask_pixels(&RasterSelection::Rect(12, 0, 20, 11), (10, 10), (3, 2)), [0, 0, 255, 0, 0, 0]);
        // Entirely to the left of it
        assert_eq!(float_mask_pixels(&RasterSelection::Rect(0, 0, 5, 50), (10, 10), (3, 2)), [0; 6]);
    }

    #[test]
    fn mask_is_rebuilt_only_when_the_shape_changes() {
        let Some((device, queue)) = crate::gpu_brush::gpu_test_support::headless_gpu() else { return };
        let mut float = RasterFloatingSelection {
            pixels: Arc::new(vec![]), width: 8, height: 8, x: 0, y: 0,
            layer_id: uuid::Uuid::new_v4(), time: 0.0,
            canvas_before: Arc::new(vec![]), canvas_id: uuid::Uuid::new_v4(),
        };
        let lasso = |d: i32| RasterSelection::Lasso(vec![(d, d), (d + 8, d), (d, d + 8)]);
        let mut cache = FloatMaskCache::default();
        let first = cache.view_for(&device, &queue, Some(&float), Some(&lasso(0)));
        assert!(first.is_some());
        // Dragged together
        (float.x, float.y) = (3, 3);
        assert_eq!(cache.view_for(&device, &queue, Some(&float), Some(&lasso(3))), first);
        // The selection alone moved
        let moved = cache.view_for(&device, &queue, Some(&float), Some(&lasso(4)));
        assert_ne!(moved, first);
        // Another float
        float.canvas_id = uuid::Uuid::new_v4();
        assert_ne!(cache.view_for(&device, &queue, Some(&float), Some(&lasso(4))), moved);
    }
}
