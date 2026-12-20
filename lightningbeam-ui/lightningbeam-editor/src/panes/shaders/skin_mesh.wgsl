// Draws a raster cel on its skinned mesh (skeletal skinning, phase 2c).
//
// The mesh is posed on the CPU (`lightningbeam_core::skinning`): slot 0 holds each vertex's POSED
// position and slot 1 its REST position, both in cel pixels. The rest position is also the texture
// coordinate, so the cel's image is carried along with the vertices. The result is drawn into the
// cel's display canvas, which has the same pixel space as the cel.

struct Params {
    size: vec2<f32>, // cel width, height in pixels
    _pad: vec2<f32>,
}

@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var cel_tex: texture_2d<f32>;
@group(0) @binding(2) var cel_samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@location(0) posed: vec2<f32>, @location(1) rest: vec2<f32>) -> VsOut {
    var out: VsOut;
    // Cel pixels (origin top-left, y down) -> clip space (y up).
    out.pos = vec4<f32>(
        posed.x / params.size.x * 2.0 - 1.0,
        1.0 - posed.y / params.size.y * 2.0,
        0.0,
        1.0,
    );
    out.uv = rest / params.size;
    return out;
}

// The canvas stores premultiplied alpha, so interpolating the texels is already correct and the
// result is composited with premultiplied "over" blending (folds in the mesh stack sensibly).
@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(cel_tex, cel_samp, in.uv);
}
