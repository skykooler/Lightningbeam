//! A GPU self-test, to compare what a new GPU or driver draws with a known-good one: paints a stroke
//! with the brush engine in batches, as drawing does, then draws it on a page with Vello as the
//! stage does, also several times with one renderer, and saves each result as a PNG. Run by the
//! app when `LB_GPU_SELFTEST` names a folder (on phones, where a GPU needs a window), and by an
//! ignored test here: `cargo test paint_reference_brush_png -- --ignored`, with the same variable.

use lightningbeam_core::brush_engine::GpuDab;

const WIDTH: u32 = 512;
const HEIGHT: u32 = 384;

fn dab(x: f32, y: f32, radius: f32, color: [f32; 3]) -> GpuDab {
    GpuDab {
        x,
        y,
        radius,
        hardness: 0.8,
        opacity: 1.0,
        color_r: color[0],
        color_g: color[1],
        color_b: color[2],
        color_a: 1.0,
        ndx: 0.0,
        ndy: 0.0,
        smudge_dist: 0.0,
        blend_mode: 0,
        elliptical_dab_ratio: 1.0,
        elliptical_dab_angle: 0.0,
        lock_alpha: 0.0,
    }
}

/// Paint a circle and a crossing line in batches of a few dabs, then read the canvas back as
/// sRGB-premultiplied RGBA
pub fn paint(device: &wgpu::Device, queue: &wgpu::Queue) -> Vec<u8> {
    let mut engine = crate::gpu_brush::GpuBrushEngine::new(device);
    let id = uuid::Uuid::new_v4();
    engine.ensure_canvas(device, id, WIDTH, HEIGHT).upload(queue, &vec![0; (WIDTH * HEIGHT * 4) as usize]);
    let circle = (0..120).map(|i| {
        let a = i as f32 / 120.0 * std::f32::consts::TAU;
        dab(256.0 + 120.0 * a.cos(), 192.0 + 120.0 * a.sin(), 10.0, [0.0, 0.0, 0.0])
    });
    let line = (0..100).map(|i| dab(80.0 + i as f32 * 3.5, 330.0 - i as f32 * 2.8, 8.0, [0.8, 0.1, 0.1]));
    let dabs: Vec<GpuDab> = circle.chain(line).collect();
    for batch in dabs.chunks(6) {
        let r = batch.iter().map(|d| d.radius).fold(0.0, f32::max) + 1.0;
        let bbox = (
            (batch.iter().map(|d| d.x).fold(f32::MAX, f32::min) - r).floor() as i32,
            (batch.iter().map(|d| d.y).fold(f32::MAX, f32::min) - r).floor() as i32,
            (batch.iter().map(|d| d.x).fold(f32::MIN, f32::max) + r).ceil() as i32,
            (batch.iter().map(|d| d.y).fold(f32::MIN, f32::max) + r).ceil() as i32,
        );
        engine.render_dabs(device, queue, id, batch, bbox, WIDTH, HEIGHT);
    }
    engine.readback_canvas(device, queue, id).expect("canvas readback")
}

/// Paint as the brush tool does: dabs a few at a time into a fresh scratch canvas C, and each
/// frame A (the picture before the stroke) and C composited into the output B, with a Vello
/// render between frames as the stage draws. With `upload_c`, C is uploaded empty first instead
/// of relying on wgpu's zero-filling of new textures. With `busy`, every frame also renders a
/// stage-sized Vello scene and blits B, without waiting for the GPU, as the app does.
/// Returns B as sRGB-premultiplied RGBA.
pub fn paint_as_tool(device: &wgpu::Device, queue: &wgpu::Queue, renderer: &mut vello::Renderer, upload_c: bool, busy: bool) -> Vec<u8> {
    let target = |format| device.create_texture(&wgpu::TextureDescriptor {
        label: Some("selftest busy target"),
        size: wgpu::Extent3d { width: 1080, height: 830, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let page_target = target(wgpu::TextureFormat::Rgba8Unorm).create_view(&Default::default());
    let layer_target = target(wgpu::TextureFormat::Rgba16Float).create_view(&Default::default());
    let blit = crate::gpu_brush::CanvasBlitPipeline::new(device);
    let mut page = vello::Scene::new();
    page.fill(vello::peniko::Fill::NonZero, vello::kurbo::Affine::IDENTITY, vello::peniko::Color::WHITE, None,
        &vello::kurbo::Rect::new(50.0, 50.0, 1030.0, 780.0));
    let mut engine = crate::gpu_brush::GpuBrushEngine::new(device);
    let (a, b, c) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    let empty = vec![0; (WIDTH * HEIGHT * 4) as usize];
    engine.ensure_canvas(device, a, WIDTH, HEIGHT).upload(queue, &empty);
    engine.ensure_canvas(device, b, WIDTH, HEIGHT);
    let canvas_c = engine.ensure_canvas(device, c, WIDTH, HEIGHT);
    if upload_c {
        canvas_c.upload(queue, &empty);
    }
    let circle = (0..120).map(|i| {
        let t = i as f32 / 120.0 * std::f32::consts::TAU;
        dab(256.0 + 120.0 * t.cos(), 192.0 + 120.0 * t.sin(), 10.0, [0.0, 0.0, 0.0])
    });
    let line = (0..100).map(|i| dab(80.0 + i as f32 * 3.5, 330.0 - i as f32 * 2.8, 8.0, [0.8, 0.1, 0.1]));
    let dabs: Vec<GpuDab> = circle.chain(line).collect();
    for (frame, batch) in dabs.chunks(2).enumerate() {
        let r = batch.iter().map(|d| d.radius).fold(0.0, f32::max) + 1.0;
        let bbox = (
            (batch.iter().map(|d| d.x).fold(f32::MAX, f32::min) - r).floor() as i32,
            (batch.iter().map(|d| d.y).fold(f32::MAX, f32::min) - r).floor() as i32,
            (batch.iter().map(|d| d.x).fold(f32::MIN, f32::max) + r).ceil() as i32,
            (batch.iter().map(|d| d.y).fold(f32::MIN, f32::max) + r).ceil() as i32,
        );
        engine.render_dabs(device, queue, c, batch, bbox, WIDTH, HEIGHT);
        engine.composite_a_c_to_b(device, queue, a, c, b, WIDTH, HEIGHT);
        if busy {
            let _ = renderer.render_to_texture(device, queue, &page, &page_target, &vello::RenderParams {
                base_color: vello::peniko::Color::from_rgb8(128, 128, 128),
                width: 1080,
                height: 830,
                antialiasing_method: vello::AaConfig::Area,
            });
            let bt = crate::gpu_brush::BlitTransform::new(vello::kurbo::Affine::scale(2.0), WIDTH, HEIGHT, 1080, 830);
            blit.blit(device, queue, engine.canvases[&b].src_view(), &layer_target, &bt, None);
        } else if frame % 10 == 0 {
            stage(device, queue, renderer, &empty, 1080, 830, 1);
        }
    }
    engine.readback_canvas(device, queue, b).expect("canvas readback")
}

/// Draw what the stage does with Vello: a white page, with the painted canvas on it as an image,
/// scaled into a `width`×`height` view with a grey background, and read it back
/// `parts` picks what to draw: 1 the page, 2 the canvas, 3 both; 4 adds a transparent background
/// (as the stage's overlay has), 8 a small square, 16 a square off-screen, 32 an invisible square
pub fn stage(device: &wgpu::Device, queue: &wgpu::Queue, renderer: &mut vello::Renderer, canvas: &[u8], width: u32, height: u32, parts: u8) -> Vec<u8> {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("selftest stage"),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    stage_into(device, queue, renderer, canvas, &texture, parts)
}

/// [`stage`], drawing into `texture` (whatever it holds already) and reading it back
fn stage_into(device: &wgpu::Device, queue: &wgpu::Queue, renderer: &mut vello::Renderer, canvas: &[u8], texture: &wgpu::Texture, parts: u8) -> Vec<u8> {
    let (width, height) = (texture.width(), texture.height());
    use vello::kurbo::{Affine, Rect};
    use vello::peniko::{Blob, Color, Fill, ImageAlphaType, ImageBrush, ImageData, ImageFormat, ImageQuality};
    let mut scene = vello::Scene::new();
    let scale = (width as f64 * 0.9 / WIDTH as f64).min(height as f64 * 0.9 / HEIGHT as f64);
    let transform = Affine::translate(((width as f64 - WIDTH as f64 * scale) / 2.0, (height as f64 - HEIGHT as f64 * scale) / 2.0))
        * Affine::scale(scale);
    let page = Rect::new(0.0, 0.0, WIDTH as f64, HEIGHT as f64);
    if parts & 1 != 0 {
        scene.fill(Fill::NonZero, transform, Color::WHITE, None, &page);
    }
    let image = ImageBrush::new(ImageData {
        data: Blob::from(canvas.to_vec()),
        format: ImageFormat::Rgba8,
        width: WIDTH,
        height: HEIGHT,
        alpha_type: ImageAlphaType::AlphaPremultiplied,
    })
    .with_quality(ImageQuality::Low);
    if parts & 2 != 0 {
        scene.fill(Fill::NonZero, transform, &image, None, &page);
    }
    if parts & 16 != 0 {
        scene.fill(Fill::NonZero, Affine::IDENTITY, Color::from_rgb8(0, 120, 255), None, &Rect::new(-60.0, -60.0, -20.0, -20.0));
    }
    if parts & 32 != 0 {
        scene.fill(Fill::NonZero, Affine::IDENTITY, Color::TRANSPARENT, None, &Rect::new(20.0, 20.0, 60.0, 60.0));
    }
    if parts & 8 != 0 {
        scene.fill(Fill::NonZero, Affine::IDENTITY, Color::from_rgb8(0, 120, 255), None, &Rect::new(20.0, 20.0, 60.0, 60.0));
    }
    let view = texture.create_view(&Default::default());
    renderer
        .render_to_texture(device, queue, &scene, &view, &vello::RenderParams {
            base_color: if parts & 4 != 0 { Color::TRANSPARENT } else { Color::from_rgb8(128, 128, 128) },
            width,
            height,
            antialiasing_method: vello::AaConfig::Area,
        })
        .expect("vello render");

    let row = (width * 4).div_ceil(256) * 256;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: (row * height) as u64,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(row), rows_per_image: None },
        },
        wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
    );
    queue.submit([encoder.finish()]);
    buffer.slice(..).map_async(wgpu::MapMode::Read, |_| ());
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let data = buffer.slice(..).get_mapped_range();
    data.chunks(row as usize).flat_map(|r| &r[..(width * 4) as usize]).copied().collect()
}

/// What the stage does with a raster layer: upload its pixels into a half-float canvas, then blit
/// that through a transform into a `width`×`height` HDR layer texture. Returned as 8-bit RGBA of
/// the (linear, straight-alpha) result, read through a compute shader.
pub fn blit_layer(device: &wgpu::Device, queue: &wgpu::Queue, canvas: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut engine = crate::gpu_brush::GpuBrushEngine::new(device);
    let id = uuid::Uuid::new_v4();
    engine.ensure_layer_texture(device, queue, id, canvas, WIDTH, HEIGHT, false);
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("selftest layer"),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = target.create_view(&Default::default());
    let scale = (width as f64 * 0.9 / WIDTH as f64).min(height as f64 * 0.9 / HEIGHT as f64);
    let transform = vello::kurbo::Affine::translate(((width as f64 - WIDTH as f64 * scale) / 2.0, (height as f64 - HEIGHT as f64 * scale) / 2.0))
        * vello::kurbo::Affine::scale(scale);
    let blit = crate::gpu_brush::CanvasBlitPipeline::new(device);
    let bt = crate::gpu_brush::BlitTransform::new(transform, WIDTH, HEIGHT, width, height);
    let layer = engine.raster_layer_cache.get(&id).expect("layer texture");
    blit.blit(device, queue, layer.src_view(), &view, &bt, None);
    read_texture(device, queue, &target)
}

/// A texture's pixels as 8-bit RGBA (clamped, not converted), through a compute shader
fn read_texture(device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) -> Vec<u8> {
    const READ: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var<storage, read_write> out: array<vec4<f32>>;
@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(src);
    if (id.x >= size.x || id.y >= size.y) { return; }
    out[id.y * size.x + id.x] = textureLoad(src, vec2<i32>(id.xy), 0);
}
"#;
    let (width, height) = (texture.width(), texture.height());
    let size = (width * height * 16) as u64;
    let storage = device.create_buffer(&wgpu::BufferDescriptor {
        label: None, size, usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC, mapped_at_creation: false,
    });
    let staging = device.create_buffer(&wgpu::BufferDescriptor {
        label: None, size, usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST, mapped_at_creation: false,
    });
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor { label: None, source: wgpu::ShaderSource::Wgsl(READ.into()) });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None, layout: None, module: &module, entry_point: Some("main"), compilation_options: Default::default(), cache: None,
    });
    let view = texture.create_view(&Default::default());
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&view) },
            wgpu::BindGroupEntry { binding: 1, resource: storage.as_entire_binding() },
        ],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
    }
    encoder.copy_buffer_to_buffer(&storage, 0, &staging, 0, size);
    queue.submit([encoder.finish()]);
    staging.slice(..).map_async(wgpu::MapMode::Read, |_| ());
    let _ = device.poll(wgpu::PollType::wait_indefinitely());
    let data = staging.slice(..).get_mapped_range();
    data.chunks(4)
        .map(|b| (f32::from_le_bytes([b[0], b[1], b[2], b[3]]).clamp(0.0, 1.0) * 255.0).round() as u8)
        .collect()
}

fn save(folder: &std::path::Path, name: &str, pixels: &[u8], width: u32, height: u32) {
    let path = folder.join(name);
    match image::save_buffer(&path, pixels, width, height, image::ColorType::Rgba8) {
        Ok(()) => eprintln!("[gpu-selftest] saved {}", path.display()),
        Err(e) => eprintln!("[gpu-selftest] couldn't save {}: {e}", path.display()),
    }
}

/// Run [`paint`] and [`stage`] at the phone's full and split stage sizes, saving PNGs in `folder`
pub fn run(device: &wgpu::Device, queue: &wgpu::Queue, folder: &std::path::Path) {
    let canvas = paint(device, queue);
    save(folder, "brush.png", &canvas, WIDTH, HEIGHT);
    let new_renderer = || {
        vello::Renderer::new(device, vello::RendererOptions {
            use_cpu: false,
            antialiasing_support: crate::panes::stage::vello_aa_support(),
            num_init_threads: std::num::NonZeroUsize::new(1),
            pipeline_cache: None,
        })
        .expect("vello renderer")
    };
    for (name, width, height) in [("stage-full.png", 1080, 1300), ("stage-split.png", 1080, 830)] {
        let pixels = stage(device, queue, &mut new_renderer(), &canvas, width, height, 3);
        save(folder, name, &pixels, width, height);
    }
    let layer = blit_layer(device, queue, &canvas, 1080, 830);
    save(folder, "layer-blit.png", &layer, 1080, 830);
    // As the stage does each frame: one renderer, the page then the canvas, several frames running
    let mut renderer = new_renderer();
    for frame in 0..3 {
        let page = stage(device, queue, &mut renderer, &canvas, 1080, 830, 1);
        let strokes = stage(device, queue, &mut renderer, &canvas, 1080, 830, 2);
        save(folder, &format!("shared-{frame}-page.png"), &page, 1080, 830);
        save(folder, &format!("shared-{frame}-strokes.png"), &strokes, 1080, 830);
    }
    // As the stage's overlay does: a transparent render into a pooled texture that held the page
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("selftest reused"),
        size: wgpu::Extent3d { width: 1080, height: 830, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    for (name, parts) in [("empty", 4), ("square", 4 | 8), ("off-screen", 4 | 16), ("invisible", 4 | 32), ("empty-again", 4)] {
        stage_into(device, queue, &mut renderer, &canvas, &texture, 1);
        let overlay = stage_into(device, queue, &mut renderer, &canvas, &texture, parts);
        let opaque = overlay.chunks(4).filter(|p| p[3] != 0).count();
        eprintln!("[gpu-selftest] overlay {name}: {opaque} pixels not transparent (expected {})", if parts & 8 != 0 { 1600 } else { 0 });
        save(folder, &format!("overlay-{name}.png"), &overlay, 1080, 830);
    }
    for (name, upload_c, busy) in [("tool-fresh.png", false, false), ("tool-cleared.png", true, false), ("tool-busy.png", false, true)] {
        let tool = paint_as_tool(device, queue, &mut renderer, upload_c, busy);
        let differ = tool.chunks(4).zip(canvas.chunks(4)).filter(|(x, y)| x.iter().zip(y.iter()).any(|(p, q)| p.abs_diff(*q) > 2)).count();
        eprintln!("[gpu-selftest] {name}: {differ} pixels differ from brush.png");
        save(folder, name, &tool, WIDTH, HEIGHT);
    }
    // After an empty render, does an ordinary one still draw?
    let after = stage(device, queue, &mut renderer, &canvas, 1080, 830, 2);
    save(folder, "after-empty-strokes.png", &after, 1080, 830);
}

#[cfg(test)]
mod tests {
    #[test]
    #[ignore = "writes a PNG for comparing GPUs; run with --ignored"]
    fn paint_reference_brush_png() {
        let Some((device, queue)) = crate::gpu_brush::gpu_test_support::headless_gpu() else { return };
        let folder = std::env::var("LB_GPU_SELFTEST").unwrap_or_else(|_| std::env::temp_dir().display().to_string());
        super::run(&device, &queue, std::path::Path::new(&folder));
    }
}

