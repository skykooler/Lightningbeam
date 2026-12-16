// GPU skeletal-skinning displacement shader (phase 2c).
//
// Produces the per-pixel BACKWARD displacement field consumed by `warp_apply.wgsl`
// (per-pixel mode): for each output pixel q it writes `disp[q] = p - q`, where `p` is the
// rest-space source pixel that the linear-blend-skinned art at `p` lands on `q`.
//
// Backward linear-blend skinning (weights sampled at the output pixel, a good approximation for
// moderate deformation): p = Σ_b w_b(q) · (invM_b · q) / Σ_b w_b(q), where invM_b maps posed→rest
// in cel-pixel space (invM_b = celAffine⁻¹ · restWorld_b · posedWorld_b⁻¹ · celAffine). If no bone
// influences q (Σw ≈ 0) the pixel is left undisplaced (identity), so unweighted art stays put.
//
// Dispatch: ceil(dst_w / 8) × ceil(dst_h / 8) × 1

struct Params {
    dst_w:      u32,
    dst_h:      u32,
    bone_count: u32,
    _pad:       u32,
}

@group(0) @binding(0) var<uniform>            params:  Params;
// Two vec4 per bone: [a, b, c, d] (linear part) then [e, f, _, _] (translation), matching
// kurbo `Affine::as_coeffs()` where x' = a·x + c·y + e, y' = b·x + d·y + f.
@group(0) @binding(1) var<storage, read>      affines: array<vec4<f32>>;
@group(0) @binding(2) var                     weights: texture_2d_array<f32>;
@group(0) @binding(3) var<storage, read_write> disp:   array<vec2<f32>>;

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) gid: vec3<u32>) {
    if gid.x >= params.dst_w || gid.y >= params.dst_h { return; }

    let q = vec2<f32>(f32(gid.x), f32(gid.y));
    let coord = vec2<i32>(i32(gid.x), i32(gid.y));

    var acc = vec2<f32>(0.0, 0.0);
    var sw  = 0.0;
    for (var b: u32 = 0u; b < params.bone_count; b = b + 1u) {
        let wt = textureLoad(weights, coord, i32(b), 0).r;
        if wt <= 0.0 { continue; }
        let lin = affines[2u * b];
        let tr  = affines[2u * b + 1u];
        let px = lin.x * q.x + lin.z * q.y + tr.x;
        let py = lin.y * q.x + lin.w * q.y + tr.y;
        acc = acc + wt * vec2<f32>(px, py);
        sw  = sw + wt;
    }

    var p = q;
    if sw > 1e-4 {
        p = acc / sw;
    }
    disp[gid.y * params.dst_w + gid.x] = p - q;
}
