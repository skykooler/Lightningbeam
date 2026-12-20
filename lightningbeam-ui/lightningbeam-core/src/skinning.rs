//! Skeletal skinning for raster cels: **forward** linear-blend skinning of a mesh laid over the cel.
//!
//! A raster cel is a pixel image with per-bone influence weights painted over it (see
//! [`BoneWeights`](crate::raster_layer::BoneWeights)). To deform it, a mesh of vertices is laid
//! over the cel: a balanced quadtree, down to single pixels wherever the weights change quickly
//! (painted gradients, the edge between bone and no bone, thin strokes) and coarse where they
//! are flat, since flat weights deform rigidly. Each vertex samples the weights at its **rest**
//! position (which is where they are defined), is moved by the bones that influence it, and the
//! cel's image is then drawn on the
//! moved mesh (textured triangles, uv = rest position). Deforming forward, instead of warping
//! each output pixel back to a source, is what lets art leave the area it was painted in, lets a
//! soft brush feather smoothly, and never leaves a ghost behind.
//!
//! This module is pure geometry (no GPU), so it can be unit-tested, and it is shared by every
//! consumer of a skin: the stage viewport, video export, and later vector layers (which skin their
//! control points with the same blend).
//!
//! ## Blend
//!
//! Each bone `b` has a `delta` — the affine taking a **rest**-pose point to where that bone has
//! moved it ([`bone_delta`]). A vertex at rest position `p` with influences `(b_i, w_i)` moves to
//!
//! * `Σ wᵢ · deltaᵢ(p)  +  (1 − Σ wᵢ) · p`   when `Σ wᵢ ≤ 1` — whatever weight is *not* painted
//!   stays with the rest pose, so a partially painted region follows the bones only partially;
//! * `Σ wᵢ · deltaᵢ(p) / Σ wᵢ`               when `Σ wᵢ > 1` — over-painted weights are normalized.
//!
//! Each vertex keeps its [`MAX_INFLUENCES`] strongest bones, the usual skinning cap. That
//! per-vertex layout (indices + weights) is also exactly what a GPU vertex shader would consume, so
//! blending can move to the GPU later without changing the mesh.

use kurbo::Affine;
use std::collections::HashMap;

/// Bones that can influence one vertex. The strongest are kept.
pub const MAX_INFLUENCES: usize = 4;

/// Default tolerance (out of 255): a cell is subdivided while some bone's weight changes by more
/// than this across it.
pub const DEFAULT_TOLERANCE: u8 = 12;
/// Default finest cell, in cel pixels.
pub const DEFAULT_MIN_CELL: u32 = 1;
/// Default coarsest cell, in cel pixels.
pub const DEFAULT_MAX_CELL: u32 = 128;
/// Default cap on mesh vertices; the tolerance loosens on busy cels to stay under it.
pub const DEFAULT_MAX_VERTICES: usize = 100_000;

/// The bones influencing one vertex. Slots past the strongest have weight `0.0`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VertexInfluence {
    /// Index into the bone list given to [`SkinMesh::build`] / [`SkinMesh::pose`].
    pub bone: [u16; MAX_INFLUENCES],
    /// Weight of each bone in `0.0..=1.0`, strongest first; they sum to at most 1.
    pub weight: [f32; MAX_INFLUENCES],
}

impl VertexInfluence {
    /// Total painted weight (the rest of 1.0 stays with the rest pose).
    pub fn total(&self) -> f32 {
        self.weight.iter().sum()
    }
}

/// How finely to mesh the cel. Cell sizes are rounded up to powers of two.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeshSpec {
    /// A cell is subdivided while any bone's weight varies by more than this (out of 255) across
    /// it. Lower = finer mesh wherever the weights change (gradients, edges, thin strokes).
    pub tolerance: u8,
    /// The finest cell, in cel pixels (1 = down to single pixels at the sharpest transitions).
    pub min_cell: u32,
    /// The coarsest cell. Regions of constant weight deform rigidly, so large cells lose nothing.
    pub max_cell: u32,
    /// Upper bound on the vertex count; the tolerance is loosened as needed to respect it.
    pub max_vertices: usize,
}

impl Default for MeshSpec {
    fn default() -> Self {
        Self {
            tolerance: DEFAULT_TOLERANCE,
            min_cell: DEFAULT_MIN_CELL,
            max_cell: DEFAULT_MAX_CELL,
            max_vertices: DEFAULT_MAX_VERTICES,
        }
    }
}

/// Quality levels offered to users, `1` (fastest) to `QUALITY_LEVELS` (finest).
pub const QUALITY_LEVELS: u8 = 5;
/// The level used unless the user changes it.
pub const DEFAULT_QUALITY: u8 = 3;

/// The mesh settings for a user-facing quality `level` (clamped to `1..=QUALITY_LEVELS`). Lower
/// levels tolerate more weight change per cell and cap the vertex count lower, so they build and
/// pose faster on slower machines; higher levels follow weight edges and gradients more closely.
pub fn quality_spec(level: u8) -> MeshSpec {
    let (tolerance, max_vertices) = match level.clamp(1, QUALITY_LEVELS) {
        1 => (48, 20_000),
        2 => (28, 50_000),
        3 => (DEFAULT_TOLERANCE, DEFAULT_MAX_VERTICES),
        4 => (6, 200_000),
        _ => (3, 400_000),
    };
    MeshSpec { tolerance, max_vertices, ..MeshSpec::default() }
}

/// Short name of a quality level, for the UI.
pub fn quality_label(level: u8) -> &'static str {
    match level.clamp(1, QUALITY_LEVELS) {
        1 => "Fastest",
        2 => "Fast",
        3 => "Balanced",
        4 => "Detailed",
        _ => "Finest",
    }
}

impl MeshSpec {
    /// A plain uniform grid of `cell`-pixel squares (no adaptation).
    pub fn uniform(cell: u32, max_vertices: usize) -> Self {
        Self { tolerance: 255, min_cell: cell, max_cell: cell, max_vertices }
    }
}

/// A mesh over a cel: fixed rest geometry and per-vertex influences, posed on demand.
#[derive(Clone, Debug)]
pub struct SkinMesh {
    /// Cel size in pixels.
    pub width: u32,
    pub height: u32,
    /// The finest cell size the mesh may use (clamped to the coarsest).
    pub min_cell: u32,
    /// The tolerance actually used (looser than requested when the vertex cap forced it).
    pub tolerance: u8,
    /// Rest position of each vertex in cel pixels. Also the texture coordinate (÷ cel size).
    pub rest: Vec<[f32; 2]>,
    /// Bone influences per vertex, parallel to `rest`.
    pub influences: Vec<VertexInfluence>,
    /// Triangle list (3 indices per triangle) into `rest`.
    pub indices: Vec<u32>,
}

/// The affine taking a point in a cel's pixel space, at the bones' **rest** pose, to where `bone`
/// has moved it in the **posed** pose.
///
/// `cel` maps cel pixels to document space (the cel's own transform); `rest_world` and
/// `posed_world` are the bone's world transforms (document space) at rest and now.
pub fn bone_delta(cel: Affine, rest_world: Affine, posed_world: Affine) -> Affine {
    cel.inverse() * posed_world * rest_world.inverse() * cel
}

// ---------------------------------------------------------------------------------------------
// Adaptive quadtree mesh
//
// The cel is covered by square cells of `min_cell << level` pixels, `level` in `0..=top`. The
// coarsest ("root") cells tile the cel; a cell is either a leaf or is split into four. Whether to
// split is decided purely from the weights (range test below), so the mesh doesn't depend on the
// pose and is cached until the weights change.
//
// Neighbouring leaves differ by at most 2x in size ("balanced"). A leaf whose neighbour is finer
// has that neighbour's midpoint vertex on its edge, and is triangulated as a fan around its centre
// through every boundary vertex, so edges match exactly and the mesh is crack-free once posed.
// ---------------------------------------------------------------------------------------------

/// The cell grids, finest (`0`) to coarsest.
struct Levels {
    min_cell: u32,
    /// Cells across and down at each level.
    dims: Vec<(usize, usize)>,
}

impl Levels {
    fn new(width: u32, height: u32, min_cell: u32, max_cell: u32) -> Self {
        let mut dims = Vec::new();
        let mut size = min_cell;
        loop {
            dims.push((width.div_ceil(size) as usize, height.div_ceil(size) as usize));
            if size >= max_cell {
                break;
            }
            size *= 2;
        }
        Levels { min_cell, dims }
    }

    fn top(&self) -> usize {
        self.dims.len() - 1
    }

    fn size(&self, level: usize) -> u32 {
        self.min_cell << level
    }
}

/// Per-pixel minimum and maximum of `map` over each pixel's 3×3 neighbourhood (clamped at the
/// edges). A vertex on a cell's border averages the pixels on *both* sides of it, so a cell's
/// weights are really those of its pixels plus a one-pixel ring; taking the 3×3 extremes per
/// pixel before the cell reductions covers exactly that ring.
fn dilate_min_max(map: &[u8], w: usize, h: usize) -> (Vec<u8>, Vec<u8>) {
    let (mut mn, mut mx) = (map.to_vec(), map.to_vec());
    let (mut tmn, mut tmx) = (map.to_vec(), map.to_vec());
    for y in 0..h {
        for x in 0..w {
            let (a, b) = (x.saturating_sub(1), (x + 1).min(w - 1));
            let i = y * w + x;
            for k in [y * w + a, y * w + b] {
                tmn[i] = tmn[i].min(map[k]);
                tmx[i] = tmx[i].max(map[k]);
            }
        }
    }
    for y in 0..h {
        let (a, b) = (y.saturating_sub(1), (y + 1).min(h - 1));
        for x in 0..w {
            let i = y * w + x;
            for k in [a * w + x, b * w + x] {
                mn[i] = mn[i].min(tmn[k]);
                mx[i] = mx[i].max(tmx[k]);
            }
            mn[i] = mn[i].min(tmn[i]);
            mx[i] = mx[i].max(tmx[i]);
        }
    }
    (mn, mx)
}

/// Fold one bone's weight variation into `ranges`: at every level and cell, the largest
/// `max - min` of any bone over the cell's pixels and the ring of pixels its vertices sample.
fn accumulate_ranges(map: &[u8], width: u32, height: u32, levels: &Levels, ranges: &mut [Vec<u8>]) {
    let (w, h, m) = (width as usize, height as usize, levels.min_cell as usize);
    let (g0x, g0y) = levels.dims[0];
    let (pmn, pmx) = dilate_min_max(map, w, h);
    let (mut mn, mut mx): (Vec<u8>, Vec<u8>);
    if m == 1 {
        mn = pmn;
        mx = pmx;
    } else {
        mn = vec![255u8; g0x * g0y];
        mx = vec![0u8; g0x * g0y];
        for y in 0..h {
            let base = (y / m) * g0x;
            for x in 0..w {
                let i = base + x / m;
                mn[i] = mn[i].min(pmn[y * w + x]);
                mx[i] = mx[i].max(pmx[y * w + x]);
            }
        }
    }
    for level in 0..levels.dims.len() {
        if level > 0 {
            let (gx, gy) = levels.dims[level];
            let (px, py) = levels.dims[level - 1];
            let (mut nmn, mut nmx) = (vec![255u8; gx * gy], vec![0u8; gx * gy]);
            for cy in 0..gy {
                for cx in 0..gx {
                    let i = cy * gx + cx;
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let (sx, sy) = (2 * cx + dx, 2 * cy + dy);
                            if sx < px && sy < py {
                                nmn[i] = nmn[i].min(mn[sy * px + sx]);
                                nmx[i] = nmx[i].max(mx[sy * px + sx]);
                            }
                        }
                    }
                }
            }
            mn = nmn;
            mx = nmx;
        }
        for (r, (lo, hi)) in ranges[level].iter_mut().zip(mn.iter().zip(&mx)) {
            *r = (*r).max(hi.saturating_sub(*lo));
        }
    }
}

/// Which cells are subdivided at `tolerance`, after enforcing the 2:1 balance.
fn split_sets(ranges: &[Vec<u8>], levels: &Levels, tolerance: u8) -> Vec<Vec<bool>> {
    let mut split: Vec<Vec<bool>> = ranges
        .iter()
        .enumerate()
        .map(|(level, r)| r.iter().map(|&v| level > 0 && v > tolerance).collect())
        .collect();
    // Balance: adjacent leaves may differ by at most 2x. A split cell Z at level j holds leaves of
    // level j-1, so the cells next to it at its parent X's level (j+1) may not be leaves: they would
    // be 4x bigger. Z only touches X's boundary on the two sides it sits against, so those three
    // neighbours (two sides and the diagonal) must split, along with X itself. Going fine to
    // coarse lets the requirement cascade upwards.
    for level in 1..levels.top() {
        let (gx, gy) = levels.dims[level];
        let (px, py) = levels.dims[level + 1];
        for cy in 0..gy {
            for cx in 0..gx {
                if !split[level][cy * gx + cx] {
                    continue;
                }
                let (qx, qy) = ((cx / 2) as i64, (cy / 2) as i64);
                let (sx, sy) = (if cx % 2 == 0 { -1 } else { 1 }, if cy % 2 == 0 { -1 } else { 1 });
                for (dx, dy) in [(0, 0), (sx, 0), (0, sy), (sx, sy)] {
                    let (nx, ny) = (qx + dx, qy + dy);
                    if nx >= 0 && ny >= 0 && (nx as usize) < px && (ny as usize) < py {
                        split[level + 1][ny as usize * px + nx as usize] = true;
                    }
                }
            }
        }
    }
    split
}

/// Deduplicated vertex store. Positions are keyed in half-pixels so cell centres are exact.
#[derive(Default)]
struct VertexStore {
    ids: HashMap<(u32, u32), u32>,
    rest: Vec<[f32; 2]>,
}

impl VertexStore {
    fn id(&mut self, x2: u32, y2: u32) -> u32 {
        let rest = &mut self.rest;
        *self.ids.entry((x2, y2)).or_insert_with(|| {
            rest.push([x2 as f32 * 0.5, y2 as f32 * 0.5]);
            (rest.len() - 1) as u32
        })
    }
}

/// Triangulate the leaves of the quadtree described by `split`.
fn triangulate(levels: &Levels, split: &[Vec<bool>], width: u32, height: u32) -> (Vec<[f32; 2]>, Vec<u32>) {
    let mut store = VertexStore::default();
    let mut indices: Vec<u32> = Vec::new();

    let top = levels.top();
    let mut stack: Vec<(usize, usize, usize)> = Vec::new();
    for cy in 0..levels.dims[top].1 {
        for cx in 0..levels.dims[top].0 {
            stack.push((top, cx, cy));
        }
    }
    while let Some((level, cx, cy)) = stack.pop() {
        let (gx, gy) = levels.dims[level];
        if level > 0 && split[level][cy * gx + cx] {
            let (cgx, cgy) = levels.dims[level - 1];
            for dy in 0..2 {
                for dx in 0..2 {
                    let (nx, ny) = (2 * cx + dx, 2 * cy + dy);
                    if nx < cgx && ny < cgy {
                        stack.push((level - 1, nx, ny));
                    }
                }
            }
            continue;
        }

        // A leaf: its pixel extent, clipped to the cel.
        let size = levels.size(level);
        let (x0, y0) = (cx as u32 * size, cy as u32 * size);
        let (x1, y1) = ((x0 + size).min(width), (y0 + size).min(height));
        let half = size / 2;
        let finer = |nx: i64, ny: i64| -> bool {
            level > 0
                && nx >= 0
                && ny >= 0
                && (nx as usize) < gx
                && (ny as usize) < gy
                && split[level][ny as usize * gx + nx as usize]
        };
        let (icx, icy) = (cx as i64, cy as i64);

        // Boundary vertices clockwise from the top-left, with the midpoint of any edge whose
        // neighbour is finer (its vertex lies on our edge).
        let mut ring = Vec::with_capacity(8);
        ring.push(store.id(2 * x0, 2 * y0));
        if finer(icx, icy - 1) && x0 + half < x1 {
            ring.push(store.id(2 * (x0 + half), 2 * y0));
        }
        ring.push(store.id(2 * x1, 2 * y0));
        if finer(icx + 1, icy) && y0 + half < y1 {
            ring.push(store.id(2 * x1, 2 * (y0 + half)));
        }
        ring.push(store.id(2 * x1, 2 * y1));
        if finer(icx, icy + 1) && x0 + half < x1 {
            ring.push(store.id(2 * (x0 + half), 2 * y1));
        }
        ring.push(store.id(2 * x0, 2 * y1));
        if finer(icx - 1, icy) && y0 + half < y1 {
            ring.push(store.id(2 * x0, 2 * (y0 + half)));
        }

        if ring.len() == 4 {
            indices.extend_from_slice(&[ring[0], ring[1], ring[3], ring[1], ring[2], ring[3]]);
        } else {
            let centre = store.id(x0 + x1, y0 + y1);
            for i in 0..ring.len() {
                indices.extend_from_slice(&[centre, ring[i], ring[(i + 1) % ring.len()]]);
            }
        }
    }
    (store.rest, indices)
}

/// Weight of `map` at the continuous cel point `(x, y)`: bilinear over pixel centres, clamped at
/// the cel's edges. A vertex on a pixel corner averages the four pixels around it.
fn sample_weight(map: &[u8], width: u32, height: u32, x: f32, y: f32) -> f32 {
    let (fx, fy) = (x - 0.5, y - 0.5);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - x0, fy - y0);
    let clamp = |v: f32, n: u32| (v as i64).clamp(0, n as i64 - 1) as usize;
    let (xa, xb) = (clamp(x0, width), clamp(x0 + 1.0, width));
    let (ya, yb) = (clamp(y0, height), clamp(y0 + 1.0, height));
    let at = |xx: usize, yy: usize| map[yy * width as usize + xx] as f32;
    let top = at(xa, ya) * (1.0 - tx) + at(xb, ya) * tx;
    let bottom = at(xa, yb) * (1.0 - tx) + at(xb, yb) * tx;
    (top * (1.0 - ty) + bottom * ty) / 255.0
}

impl SkinMesh {
    /// Build the mesh for a `width × height` cel.
    ///
    /// `weight_maps` holds one `width * height` single-channel map per bone (maps of any other
    /// length are ignored); bone `i` here is bone `i` in the `deltas` later passed to [`pose`].
    /// The mesh is refined wherever any bone's weight changes (see [`MeshSpec`]), so painted
    /// gradients, hard edges and thin strokes get fine cells while flat regions stay coarse.
    ///
    /// [`pose`]: SkinMesh::pose
    pub fn build(width: u32, height: u32, weight_maps: &[&[u8]], spec: MeshSpec) -> SkinMesh {
        let (width, height) = (width.max(1), height.max(1));
        let want = (width as usize) * (height as usize);
        let budget = spec.max_vertices.max(4);

        // Cell sizes: the coarsest grid alone must already fit the budget.
        let mut max_cell = spec.max_cell.max(1).next_power_of_two();
        while ((width.div_ceil(max_cell) + 1) as usize) * ((height.div_ceil(max_cell) + 1) as usize) > budget
            && max_cell < (1 << 15)
        {
            max_cell *= 2;
        }
        let min_cell = spec.min_cell.max(1).next_power_of_two().min(max_cell);
        let levels = Levels::new(width, height, min_cell, max_cell);

        let maps: Vec<(u16, &[u8])> = weight_maps
            .iter()
            .enumerate()
            .filter(|(i, m)| m.len() == want && *i <= u16::MAX as usize)
            .map(|(i, m)| (i as u16, *m))
            .collect();

        // How much each cell's weights vary, then subdivide until that is within tolerance,
        // loosening the tolerance if that would exceed the vertex budget.
        let mut ranges: Vec<Vec<u8>> = levels.dims.iter().map(|&(gx, gy)| vec![0u8; gx * gy]).collect();
        for (_, map) in &maps {
            if levels.top() > 0 && map.iter().any(|&b| b != 0) {
                accumulate_ranges(map, width, height, &levels, &mut ranges);
            }
        }
        let mesh_at = |tolerance: u8| {
            let split = split_sets(&ranges, &levels, tolerance);
            triangulate(&levels, &split, width, height)
        };
        // The requested tolerance if it fits; otherwise the *tightest* one that does (vertex count
        // only falls as the tolerance rises, so bisect), and the loosest if nothing does.
        let mut tolerance = spec.tolerance;
        let mut built = mesh_at(tolerance);
        if built.0.len() > budget {
            let loosest = mesh_at(255);
            if loosest.0.len() > budget {
                (tolerance, built) = (255, loosest);
            } else {
                let (mut lo, mut hi) = (tolerance, 255u8); // `lo` doesn't fit, `hi` does
                let mut best = loosest;
                while hi - lo > 1 {
                    let mid = lo + (hi - lo) / 2;
                    let candidate = mesh_at(mid);
                    if candidate.0.len() <= budget {
                        (hi, best) = (mid, candidate);
                    } else {
                        lo = mid;
                    }
                }
                (tolerance, built) = (hi, best);
            }
        }
        let (rest, indices) = built;

        let mut influences = vec![VertexInfluence::default(); rest.len()];
        for &(bone, map) in &maps {
            for (v, p) in rest.iter().enumerate() {
                let w = sample_weight(map, width, height, p[0], p[1]);
                if w > 0.0 {
                    insert_influence(&mut influences[v], bone, w);
                }
            }
        }
        // Over-painted vertices are normalized so their weights sum to 1.
        for inf in &mut influences {
            let total = inf.total();
            if total > 1.0 {
                for w in &mut inf.weight {
                    *w /= total;
                }
            }
        }

        SkinMesh { width, height, min_cell, tolerance, rest, influences, indices }
    }

    /// Texture coordinate of vertex `v` (its rest position over the cel size).
    pub fn uv(&self, v: usize) -> [f32; 2] {
        [self.rest[v][0] / self.width as f32, self.rest[v][1] / self.height as f32]
    }

    /// The posed position of every vertex, written to `out` (cleared first).
    ///
    /// `deltas[i]` is bone `i`'s rest→posed affine ([`bone_delta`]); a vertex naming a bone past the
    /// end of `deltas` treats that weight as unpainted (it stays at rest).
    pub fn pose(&self, deltas: &[Affine], out: &mut Vec<[f32; 2]>) {
        let coeffs: Vec<[f32; 6]> = deltas
            .iter()
            .map(|a| {
                let c = a.as_coeffs();
                [c[0] as f32, c[1] as f32, c[2] as f32, c[3] as f32, c[4] as f32, c[5] as f32]
            })
            .collect();

        out.clear();
        out.reserve(self.rest.len());
        for (p, inf) in self.rest.iter().zip(&self.influences) {
            let (px, py) = (p[0], p[1]);
            let (mut ax, mut ay, mut sum) = (0.0f32, 0.0f32, 0.0f32);
            for k in 0..MAX_INFLUENCES {
                let w = inf.weight[k];
                if w <= 0.0 {
                    break; // weights are strongest-first, so the rest are unused too
                }
                let Some(m) = coeffs.get(inf.bone[k] as usize) else { continue };
                ax += w * (m[0] * px + m[2] * py + m[4]);
                ay += w * (m[1] * px + m[3] * py + m[5]);
                sum += w;
            }
            out.push(if sum > 1.0 {
                [ax / sum, ay / sum]
            } else {
                [ax + (1.0 - sum) * px, ay + (1.0 - sum) * py]
            });
        }
    }
}

/// Keep the strongest [`MAX_INFLUENCES`] bones, strongest first.
fn insert_influence(inf: &mut VertexInfluence, bone: u16, w: f32) {
    let used = inf.weight.iter().take_while(|&&x| x > 0.0).count();
    let mut k = if used < MAX_INFLUENCES {
        used
    } else if w <= inf.weight[MAX_INFLUENCES - 1] {
        return; // weaker than everything already kept
    } else {
        MAX_INFLUENCES - 1 // replace the weakest
    };
    inf.bone[k] = bone;
    inf.weight[k] = w;
    while k > 0 && inf.weight[k] > inf.weight[k - 1] {
        inf.weight.swap(k, k - 1);
        inf.bone.swap(k, k - 1);
        k -= 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kurbo::Point;

    /// A `w × h` map that is `value` inside the rectangle and 0 elsewhere.
    fn rect_map(w: u32, h: u32, x: std::ops::Range<u32>, y: std::ops::Range<u32>, value: u8) -> Vec<u8> {
        let mut m = vec![0u8; (w * h) as usize];
        for row in y {
            for col in x.clone() {
                m[(row * w + col) as usize] = value;
            }
        }
        m
    }

    fn posed(mesh: &SkinMesh, deltas: &[Affine]) -> Vec<[f32; 2]> {
        let mut out = Vec::new();
        mesh.pose(deltas, &mut out);
        out
    }

    fn at(mesh: &SkinMesh, v: &[[f32; 2]], x: f32, y: f32) -> [f32; 2] {
        let i = mesh.rest.iter().position(|p| p[0] == x && p[1] == y).expect("vertex exists");
        v[i]
    }

    fn close(a: [f32; 2], b: [f32; 2], eps: f32) -> bool {
        (a[0] - b[0]).abs() <= eps && (a[1] - b[1]).abs() <= eps
    }

    /// The case that failed in the shader: art must be able to move *outside* the area it was
    /// painted in. A horizontal bar is painted, its right half bound to a bone that swings down.
    #[test]
    fn art_leaves_the_area_it_was_painted_in() {
        let (w, h) = (200, 200);
        let left = rect_map(w, h, 0..100, 50..70, 255);
        let right = rect_map(w, h, 100..200, 50..70, 255);
        let mesh = SkinMesh::build(w, h, &[&left, &right], MeshSpec::uniform(4, 100_000));

        let swing = Affine::rotate_about(30f64.to_radians(), Point::new(100.0, 60.0));
        let p = posed(&mesh, &[Affine::IDENTITY, swing]);

        // The left half is untouched.
        assert!(close(at(&mesh, &p, 40.0, 60.0), [40.0, 60.0], 1e-4));
        // A vertex at the far right end of the bar lands well below the 50..70 rows it was
        // painted in, exactly where the rigid rotation puts it.
        let tip = at(&mesh, &p, 196.0, 60.0);
        let want = swing * Point::new(196.0, 60.0);
        assert!(close(tip, [want.x as f32, want.y as f32], 1e-3), "{tip:?} vs {want:?}");
        assert!(tip[1] > 70.0 + 30.0, "the tip ({tip:?}) should be far outside the painted rows");
    }

    /// Weight that is not painted stays with the rest pose: half-painted follows half the motion.
    #[test]
    fn partial_weight_follows_the_bone_partially() {
        let (w, h) = (64, 64);
        let half = vec![128u8; (w * h) as usize];
        let mesh = SkinMesh::build(w, h, &[&half], MeshSpec::uniform(8, 10_000));
        let p = posed(&mesh, &[Affine::translate((10.0, 0.0))]);
        let expected = 10.0 * (128.0 / 255.0);
        for (rest, now) in mesh.rest.iter().zip(&p) {
            assert!((now[0] - rest[0] - expected).abs() < 1e-3 && (now[1] - rest[1]).abs() < 1e-4, "{rest:?} -> {now:?}");
        }
    }

    #[test]
    fn unweighted_vertices_stay_put() {
        let (w, h) = (100, 100);
        let patch = rect_map(w, h, 0..20, 0..20, 255);
        let mesh = SkinMesh::build(w, h, &[&patch], MeshSpec::uniform(4, 10_000));
        let p = posed(&mesh, &[Affine::translate((500.0, 500.0))]);
        let mut moved = 0;
        for (rest, now) in mesh.rest.iter().zip(&p) {
            if rest[0] > 25.0 || rest[1] > 25.0 {
                assert!(close(*now, *rest, 1e-5), "{rest:?} moved to {now:?}");
            } else if rest[0] < 15.0 && rest[1] < 15.0 {
                assert!(now[0] > 400.0, "{rest:?} should have followed the bone");
                moved += 1;
            }
        }
        assert!(moved > 0);
    }

    /// Two bones both painted fully over the same area blend evenly, they don't add up.
    #[test]
    fn overlapping_weights_are_normalised() {
        let (w, h) = (32, 32);
        let full = vec![255u8; (w * h) as usize];
        let mesh = SkinMesh::build(w, h, &[&full, &full], MeshSpec::uniform(8, 10_000));
        let p = posed(&mesh, &[Affine::translate((10.0, 0.0)), Affine::translate((0.0, 10.0))]);
        for (rest, now) in mesh.rest.iter().zip(&p) {
            assert!(close(*now, [rest[0] + 5.0, rest[1] + 5.0], 1e-3), "{rest:?} -> {now:?}");
        }
    }

    #[test]
    fn only_the_four_strongest_bones_are_kept() {
        let (w, h) = (16, 16);
        let strengths = [255u8, 200, 150, 100, 50, 25];
        let maps: Vec<Vec<u8>> = strengths.iter().map(|&s| vec![s; (w * h) as usize]).collect();
        let refs: Vec<&[u8]> = maps.iter().map(|m| m.as_slice()).collect();
        let mesh = SkinMesh::build(w, h, &refs, MeshSpec::uniform(8, 1000));
        for inf in &mesh.influences {
            assert_eq!(inf.bone, [0, 1, 2, 3], "strongest first, weakest two dropped");
            assert!((inf.total() - 1.0).abs() < 1e-4, "kept weights are normalised: {}", inf.total());
            assert!(inf.weight.windows(2).all(|p| p[0] >= p[1]));
        }
    }

    /// A stripe thinner than any coarse cell is still found: the range test sees every pixel, so the
    /// cells holding it are refined to single pixels, where its weight lands on the vertices.
    #[test]
    fn thin_painted_features_are_not_missed() {
        let (w, h) = (64, 64);
        let stripe = rect_map(w, h, 21..23, 0..64, 255); // 2 px wide, far from any coarse lattice line
        let mesh = SkinMesh::build(w, h, &[&stripe], MeshSpec::default());
        let v = mesh.rest.iter().position(|p| p[0] == 22.0 && p[1] == 32.0).expect("refined down to the stripe");
        assert!(mesh.influences[v].weight[0] > 0.9, "got {}", mesh.influences[v].weight[0]);
    }

    /// Area of every triangle at rest.
    fn triangle_areas(mesh: &SkinMesh) -> Vec<f32> {
        mesh.indices
            .chunks(3)
            .map(|t| {
                let (a, b, c) = (mesh.rest[t[0] as usize], mesh.rest[t[1] as usize], mesh.rest[t[2] as usize]);
                ((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])).abs() / 2.0
            })
            .collect()
    }

    /// Area of the triangle at rest that contains `(x, y)`.
    fn area_at(mesh: &SkinMesh, x: f32, y: f32) -> f32 {
        let sign = |p: [f32; 2], a: [f32; 2], b: [f32; 2]| (p[0] - b[0]) * (a[1] - b[1]) - (a[0] - b[0]) * (p[1] - b[1]);
        for t in mesh.indices.chunks(3) {
            let (a, b, c) = (mesh.rest[t[0] as usize], mesh.rest[t[1] as usize], mesh.rest[t[2] as usize]);
            let p = [x, y];
            let (d1, d2, d3) = (sign(p, a, b), sign(p, b, c), sign(p, c, a));
            let neg = d1 < 0.0 || d2 < 0.0 || d3 < 0.0;
            let pos = d1 > 0.0 || d2 > 0.0 || d3 > 0.0;
            if !(neg && pos) {
                return ((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])).abs() / 2.0;
            }
        }
        panic!("no triangle at ({x}, {y})");
    }

    /// Constant weights deform rigidly, so a large flat region costs next to nothing.
    #[test]
    fn flat_weights_need_only_a_coarse_mesh() {
        let (w, h) = (1920, 1080);
        let full = vec![255u8; (w * h) as usize];
        let mesh = SkinMesh::build(w, h, &[&full], MeshSpec::default());
        assert!(mesh.rest.len() < 400, "{} vertices for a flat cel", mesh.rest.len());
    }

    /// The point of the adaptive mesh: single-pixel cells along a hard weight edge (bone vs no
    /// bone), large ones far from it.
    #[test]
    fn a_hard_edge_is_refined_to_single_pixels_and_only_there() {
        let (w, h) = (256, 256);
        let left = rect_map(w, h, 0..128, 0..256, 255);
        let mesh = SkinMesh::build(w, h, &[&left], MeshSpec::default());
        assert!(area_at(&mesh, 127.5, 100.3) <= 1.0, "at the edge: {}", area_at(&mesh, 127.5, 100.3));
        assert!(area_at(&mesh, 128.5, 200.7) <= 1.0, "either side of it");
        assert!(area_at(&mesh, 20.3, 30.7) >= 1000.0, "far from the edge: {}", area_at(&mesh, 20.3, 30.7));
        assert!(mesh.rest.len() < 3000, "{} vertices for one straight edge", mesh.rest.len());
    }

    /// A soft brush falloff gets cells graded to its steepness, not one size everywhere.
    #[test]
    fn a_soft_ramp_is_graded() {
        let (w, h) = (256, 64);
        let mut ramp = vec![0u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                // 0 -> 255 across x = 96..160, then solid.
                let v = ((x as f32 - 96.0) / 64.0).clamp(0.0, 1.0) * 255.0;
                ramp[(y * w + x) as usize] = v as u8;
            }
        }
        let mesh = SkinMesh::build(w, h, &[&ramp], MeshSpec::default());
        let on_ramp = area_at(&mesh, 128.3, 30.2);
        let off_ramp = area_at(&mesh, 20.3, 30.2);
        assert!(on_ramp < off_ramp / 8.0, "ramp {on_ramp} vs flat {off_ramp}");
        assert!(on_ramp > 0.5, "a gentle ramp does not need single pixels: {on_ramp}");
    }

    /// Neighbouring cells of different sizes must share their edges exactly, or posing leaves
    /// cracks. Every edge is either shared by two triangles or lies on the cel's border.
    #[test]
    fn the_mesh_has_no_cracks() {
        let blobs = |w: u32, h: u32| {
            let mut m = vec![0u8; (w * h) as usize];
            for (cx, cy, r) in [(30.0f32, 20.0f32, 14.0f32), (100.0, 40.0, 9.0), (60.0, 55.0, 3.0), (5.0, 5.0, 4.0)] {
                for y in 0..h {
                    for x in 0..w {
                        let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
                        let v = ((r + 6.0 - d) / 6.0).clamp(0.0, 1.0) * 255.0;
                        let i = (y * w + x) as usize;
                        m[i] = m[i].max(v as u8);
                    }
                }
            }
            m
        };
        for (w, h) in [(128u32, 64u32), (203, 61), (131, 97)] {
            let map = blobs(w, h);
            let mesh = SkinMesh::build(w, h, &[&map], MeshSpec::default());
            let mut edges: std::collections::HashMap<(u32, u32), u32> = std::collections::HashMap::new();
            for t in mesh.indices.chunks(3) {
                for k in 0..3 {
                    let (a, b) = (t[k], t[(k + 1) % 3]);
                    *edges.entry((a.min(b), a.max(b))).or_default() += 1;
                }
            }
            for (&(a, b), &count) in &edges {
                let (pa, pb) = (mesh.rest[a as usize], mesh.rest[b as usize]);
                let on_border = |p: [f32; 2], q: [f32; 2]| {
                    (p[0] == 0.0 && q[0] == 0.0)
                        || (p[0] == w as f32 && q[0] == w as f32)
                        || (p[1] == 0.0 && q[1] == 0.0)
                        || (p[1] == h as f32 && q[1] == h as f32)
                };
                if on_border(pa, pb) {
                    assert_eq!(count, 1, "{w}x{h}: border edge {pa:?}-{pb:?} used {count}x");
                } else {
                    assert_eq!(count, 2, "{w}x{h}: crack/overlap at edge {pa:?}-{pb:?} used {count}x");
                }
            }
            // And the cel is covered exactly once.
            let area: f32 = triangle_areas(&mesh).iter().sum();
            assert!((area - (w * h) as f32).abs() < 0.5, "{w}x{h}: area {area}");
        }
    }

    /// Busy weights can't blow the vertex budget: the tolerance loosens to fit.
    #[test]
    fn the_vertex_budget_loosens_the_tolerance() {
        let (w, h) = (300u32, 300u32);
        let noisy: Vec<u8> = (0..w * h).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
        let spec = MeshSpec { max_vertices: 3000, ..MeshSpec::default() };
        let mesh = SkinMesh::build(w, h, &[&noisy], spec);
        assert!(mesh.rest.len() <= 3000, "{} vertices", mesh.rest.len());
        assert!(mesh.tolerance > spec.tolerance, "tolerance was loosened to {}", mesh.tolerance);
        // ...but only as far as needed: one notch tighter would not have fit.
        let tighter = SkinMesh::build(w, h, &[&noisy], MeshSpec { tolerance: mesh.tolerance - 1, ..spec });
        assert!(
            tighter.tolerance == mesh.tolerance,
            "tolerance {} fits, so {} should not have been needed",
            mesh.tolerance - 1,
            mesh.tolerance
        );
    }

    /// Timing of a realistic rebuild (`cargo test --release -- --ignored --nocapture mesh_timing`).
    #[test]
    #[ignore]
    fn mesh_timing() {
        let (w, h) = (1920u32, 1080u32);
        // 8 bones, each a soft-edged blob, so there is real gradient to refine.
        let maps: Vec<Vec<u8>> = (0..8)
            .map(|b| {
                let (cx, cy) = (200.0 + b as f32 * 200.0, 300.0 + (b % 3) as f32 * 200.0);
                (0..w * h)
                    .map(|i| {
                        let (x, y) = ((i % w) as f32, (i / w) as f32);
                        (((150.0 - (x - cx).hypot(y - cy)) / 40.0).clamp(0.0, 1.0) * 255.0) as u8
                    })
                    .collect()
            })
            .collect();
        let refs: Vec<&[u8]> = maps.iter().map(|m| m.as_slice()).collect();
        for tolerance in [24u8, 12, 4] {
            let t = std::time::Instant::now();
            let mesh = SkinMesh::build(w, h, &refs, MeshSpec { tolerance, ..MeshSpec::default() });
            let built = t.elapsed();
            let deltas = vec![Affine::rotate(0.2); 8];
            let mut out = Vec::new();
            let t = std::time::Instant::now();
            for _ in 0..20 {
                mesh.pose(&deltas, &mut out);
            }
            println!(
                "tolerance {tolerance:>2}: {:>6} vertices (used tolerance {}), build {:?}, pose {:?}/frame",
                mesh.rest.len(),
                mesh.tolerance,
                built,
                t.elapsed() / 20
            );
        }
    }

    #[test]
    fn quality_levels_trade_detail_for_speed_monotonically() {
        assert_eq!(quality_spec(DEFAULT_QUALITY), MeshSpec::default());
        assert_eq!(quality_spec(0), quality_spec(1), "clamped below");
        assert_eq!(quality_spec(99), quality_spec(QUALITY_LEVELS), "clamped above");
        for level in 1..QUALITY_LEVELS {
            let (a, b) = (quality_spec(level), quality_spec(level + 1));
            assert!(a.tolerance > b.tolerance && a.max_vertices < b.max_vertices, "level {level}");
        }
    }

    /// A lower tolerance never gives a coarser mesh.
    #[test]
    fn a_lower_tolerance_gives_a_finer_mesh() {
        let (w, h) = (128u32, 128u32);
        let mut m = vec![0u8; (w * h) as usize];
        for y in 0..h {
            for x in 0..w {
                m[(y * w + x) as usize] = (((x as f32 - 64.0).hypot(y as f32 - 64.0) * 4.0).min(255.0)) as u8;
            }
        }
        let count = |tolerance| SkinMesh::build(w, h, &[&m], MeshSpec { tolerance, ..MeshSpec::default() }).rest.len();
        assert!(count(4) >= count(12) && count(12) >= count(48), "{} {} {}", count(4), count(12), count(48));
        assert!(count(4) > count(48));
    }

    #[test]
    fn mesh_tiles_the_cel_exactly() {
        for (w, h, s) in [(200, 60, 8), (203, 61, 8), (7, 5, 8), (64, 64, 1)] {
            let mesh = SkinMesh::build(w, h, &[], MeshSpec::uniform(s, 1_000_000));
            assert_eq!(mesh.indices.len() % 3, 0);
            assert!(mesh.indices.iter().all(|&i| (i as usize) < mesh.rest.len()));
            // Triangle areas at rest add up to the cel's area: no gaps, no overlap.
            let area: f64 = mesh
                .indices
                .chunks(3)
                .map(|t| {
                    let (a, b, c) = (mesh.rest[t[0] as usize], mesh.rest[t[1] as usize], mesh.rest[t[2] as usize]);
                    (((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])).abs() / 2.0) as f64
                })
                .sum();
            assert!((area - (w * h) as f64).abs() < 1e-2, "{w}x{h} spacing {s}: area {area}");
            for v in 0..mesh.rest.len() {
                let uv = mesh.uv(v);
                assert!((0.0..=1.0).contains(&uv[0]) && (0.0..=1.0).contains(&uv[1]));
            }
        }
    }

    #[test]
    fn cells_widen_to_respect_the_vertex_budget() {
        let mesh = SkinMesh::build(4000, 3000, &[], MeshSpec::uniform(8, 10_000));
        assert!(mesh.rest.len() <= 10_000, "{} vertices", mesh.rest.len());
        let smallest = |m: &SkinMesh| triangle_areas(m).into_iter().fold(f32::MAX, f32::min);
        assert!(smallest(&mesh) > 8.0 * 8.0 / 2.0, "cells widened beyond 8 px: {}", smallest(&mesh));
        let fine = SkinMesh::build(200, 96, &[], MeshSpec::uniform(8, 10_000));
        assert_eq!(smallest(&fine), 8.0 * 8.0 / 2.0, "no widening when it already fits");
    }

    /// Weights naming a bone with no delta leave their share of the vertex at rest.
    #[test]
    fn posing_a_bone_not_in_the_list_leaves_weight_at_rest() {
        let (w, h) = (16, 16);
        let full = vec![255u8; (w * h) as usize];
        let mesh = SkinMesh::build(w, h, &[&full], MeshSpec::uniform(8, 1000));
        let p = posed(&mesh, &[]); // no deltas supplied at all
        for (rest, now) in mesh.rest.iter().zip(&p) {
            assert!(close(*rest, *now, 1e-6));
        }
    }

    #[test]
    fn bone_delta_rotates_about_the_joint() {
        let cel = Affine::IDENTITY;
        let joint = Affine::translate((100.0, 0.0));
        let rest_world = joint;
        let posed_world = joint * Affine::rotate(std::f64::consts::FRAC_PI_2);
        let d = bone_delta(cel, rest_world, posed_world);
        let on_joint = d * Point::new(100.0, 0.0);
        let beside = d * Point::new(110.0, 0.0);
        assert!((on_joint.x - 100.0).abs() < 1e-9 && on_joint.y.abs() < 1e-9, "the joint is fixed: {on_joint:?}");
        assert!((beside.x - 100.0).abs() < 1e-9 && (beside.y - 10.0).abs() < 1e-9, "{beside:?}");
    }

    /// The cel's own transform must not change what the bones do to the art, only how it is
    /// expressed: moving the cel and moving its bones with it gives the same deformation.
    #[test]
    fn bone_delta_is_expressed_in_cel_space() {
        let cel = Affine::translate((300.0, 40.0)) * Affine::rotate(0.4);
        let rest_world = Affine::translate((350.0, 90.0));
        let posed_world = rest_world * Affine::rotate(0.9);
        let d = bone_delta(cel, rest_world, posed_world);
        // The bone's joint, in cel pixels, is where rest_world's origin sits in cel space.
        let joint_in_cel = cel.inverse() * Point::new(350.0, 90.0);
        let fixed = d * joint_in_cel;
        assert!((fixed.x - joint_in_cel.x).abs() < 1e-9 && (fixed.y - joint_in_cel.y).abs() < 1e-9);
    }

    #[test]
    fn weights_revision_changes_on_any_mutation_and_is_unique() {
        use crate::raster_layer::BoneWeights;
        let mut a = BoneWeights::default();
        let r0 = a.revision();
        let _ = a.len(); // reading does not change it
        assert_eq!(a.revision(), r0);
        a.insert(uuid::Uuid::new_v4(), vec![1, 2, 3]);
        let r1 = a.revision();
        assert_ne!(r1, r0);
        let copy = a.clone();
        assert_eq!(copy.revision(), r1, "an identical copy shares the revision");
        a.values_mut().for_each(|m| m[0] = 9);
        assert_ne!(a.revision(), r1);
        assert_ne!(BoneWeights::default().revision(), BoneWeights::default().revision());
    }
}
