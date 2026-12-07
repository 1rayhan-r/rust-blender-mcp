//! Scene inventory arithmetic: an order-independent mesh fingerprint used to
//! find identical meshes, and the memory estimates behind the heaviness
//! report and dedupe. Plain numbers in, numbers out.

/// FNV-1a, 64 bit: small, fast and stable across Rust versions and runs.
#[derive(Clone, Copy)]
pub struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv {
    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        for b in bytes {
            self.0 ^= *b as u64;
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.bytes(&v.to_le_bytes())
    }
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.u64(s.len() as u64).bytes(s.as_bytes())
    }
    pub fn finish(&self) -> u64 {
        self.0
    }
}

/// Positions closer than this (0.01 mm in metres) count as equal.
pub const POSITION_STEP: f64 = 1e-5;
/// UV coordinates closer than this count as equal.
pub const UV_STEP: f64 = 1e-6;
/// Custom normal components closer than this count as equal.
pub const NORMAL_STEP: f64 = 1e-4;

fn q(v: f32, step: f64) -> i64 {
    (v as f64 / step).round() as i64
}

/// The buffers of one mesh that decide how it renders, in Blender's layout.
#[derive(Default)]
pub struct MeshKeyInput<'a> {
    /// xyz per vertex.
    pub positions: &'a [f32],
    /// Two vertex indices per edge.
    pub edges: &'a [i32],
    /// One flag per edge (sharp_edge), if the mesh has them.
    pub sharp_edges: Option<&'a [u8]>,
    /// Vertex index per face corner.
    pub corner_verts: &'a [i32],
    /// First corner of each face.
    pub face_starts: &'a [i32],
    /// Material slot index per face (empty: all 0).
    pub face_materials: &'a [i32],
    /// Smooth-shading flag per face (empty: all flat).
    pub face_smooth: &'a [u8],
    /// UV layers in order: name and uv per face corner.
    pub uv_layers: &'a [(String, Vec<f32>)],
    /// Custom normals, xyz per face corner, when the mesh has them.
    pub corner_normals: Option<&'a [f32]>,
    /// Other attributes: name and raw data, hashed in element order.
    pub extra: &'a [(String, Vec<u8>)],
}

/// The corner range of face i.
fn face_range(m: &MeshKeyInput<'_>, i: usize) -> std::ops::Range<usize> {
    let start = m.face_starts[i].max(0) as usize;
    let end = m
        .face_starts
        .get(i + 1)
        .map(|s| *s as usize)
        .unwrap_or(m.corner_verts.len());
    start.min(m.corner_verts.len())..end.clamp(start, m.corner_verts.len())
}

fn position_key(m: &MeshKeyInput<'_>, v: usize, h: &mut Fnv) {
    for k in 0..3 {
        let x = m.positions.get(v * 3 + k).copied().unwrap_or(f32::NAN);
        h.i64(q(x, POSITION_STEP));
    }
}

/// The rotation of a cyclic sequence that reads smallest, so a face hashes
/// the same whichever corner it starts at (its winding is kept).
fn min_rotation(seq: &[u64]) -> Vec<u64> {
    let n = seq.len();
    let mut best = 0;
    for r in 1..n {
        let cmp = (0..n)
            .map(|i| seq[(r + i) % n].cmp(&seq[(best + i) % n]))
            .find(|o| o.is_ne());
        if cmp == Some(std::cmp::Ordering::Less) {
            best = r;
        }
    }
    (0..n).map(|i| seq[(best + i) % n]).collect()
}

/// A fingerprint of a mesh that does not depend on the order of its
/// vertices, edges or faces, nor on which corner a face starts at: two
/// meshes with the same hash look and render the same (positions within
/// 0.01 mm, same UVs, normals, smoothing, material indices and
/// attributes). It is computed in the mesh's own space, so where the objects
/// that use it are placed does not matter. Material slots are not included:
/// combine them with the hash when they matter.
pub fn mesh_hash(m: &MeshKeyInput<'_>) -> u64 {
    let faces = m.face_starts.len();
    let mut face_keys: Vec<u64> = Vec::with_capacity(faces);
    let mut corners: Vec<u64> = Vec::new();
    for f in 0..faces {
        corners.clear();
        for c in face_range(m, f) {
            let mut h = Fnv::default();
            position_key(m, m.corner_verts[c].max(0) as usize, &mut h);
            for (_, uv) in m.uv_layers {
                h.i64(q(uv.get(c * 2).copied().unwrap_or(0.0), UV_STEP));
                h.i64(q(uv.get(c * 2 + 1).copied().unwrap_or(0.0), UV_STEP));
            }
            if let Some(n) = m.corner_normals {
                for k in 0..3 {
                    h.i64(q(n.get(c * 3 + k).copied().unwrap_or(0.0), NORMAL_STEP));
                }
            }
            corners.push(h.finish());
        }
        let mut h = Fnv::default();
        h.i64(m.face_materials.get(f).copied().unwrap_or(0) as i64);
        h.u64(m.face_smooth.get(f).copied().unwrap_or(0).min(1) as u64);
        for c in min_rotation(&corners) {
            h.u64(c);
        }
        face_keys.push(h.finish());
    }
    face_keys.sort_unstable();

    let edge_count = m.edges.len() / 2;
    let mut edge_keys: Vec<u64> = (0..edge_count)
        .map(|e| {
            let mut a = Fnv::default();
            position_key(m, m.edges[e * 2].max(0) as usize, &mut a);
            let mut b = Fnv::default();
            position_key(m, m.edges[e * 2 + 1].max(0) as usize, &mut b);
            let (lo, hi) = if a.finish() <= b.finish() {
                (a.finish(), b.finish())
            } else {
                (b.finish(), a.finish())
            };
            let sharp = m
                .sharp_edges
                .and_then(|s| s.get(e))
                .copied()
                .unwrap_or(0)
                .min(1);
            *Fnv::default().u64(lo).u64(hi).u64(sharp as u64)
        })
        .map(|h| h.finish())
        .collect();
    edge_keys.sort_unstable();

    let mut h = Fnv::default();
    h.u64((m.positions.len() / 3) as u64)
        .u64(edge_count as u64)
        .u64(faces as u64)
        .u64(m.corner_verts.len() as u64);
    h.u64(m.uv_layers.len() as u64);
    for (name, _) in m.uv_layers {
        h.str(name);
    }
    h.u64(m.corner_normals.is_some() as u64);
    for k in face_keys.iter().chain(&edge_keys) {
        h.u64(*k);
    }
    h.u64(m.extra.len() as u64);
    for (name, data) in m.extra {
        h.str(name).u64(data.len() as u64).bytes(data);
    }
    h.finish()
}

/// Bytes a texture takes in memory at render time: 1 or 4 channels (RGB is
/// padded to RGBA), 1 byte per channel for 8-bit images, 2 for half float,
/// 4 for float. No mipmaps (Cycles does not make them).
pub fn texture_bytes(width: u64, height: u64, channels: u32, is_float: bool, half: bool) -> u64 {
    let channels = if channels <= 1 { 1 } else { 4 };
    let per_channel = match (is_float, half) {
        (false, _) => 1,
        (true, true) => 2,
        (true, false) => 4,
    };
    width * height * channels * per_channel
}

/// Approximate bytes Blender keeps for a mesh: positions and vertex normals,
/// edges, two indices per corner plus 8 bytes per UV layer, and the face
/// offsets, normals, smoothing and material index.
pub fn mesh_bytes(verts: u64, edges: u64, corners: u64, faces: u64, uv_layers: u64) -> u64 {
    verts * 24 + edges * 8 + corners * (8 + 8 * uv_layers) + faces * 21
}

/// Rough render memory per unique triangle: vertices, normals, UVs and the
/// ray-tracing acceleration structure.
pub const BYTES_PER_TRIANGLE: u64 = 144;
/// Rough render memory per instance: its transform and BVH entry.
pub const BYTES_PER_INSTANCE: u64 = 256;

/// Order-of-magnitude memory a render needs for this scene: unique geometry
/// (instances share theirs), one record per instance, and the textures.
pub fn render_bytes(unique_tris: u64, instances: u64, texture_bytes: u64) -> u64 {
    unique_tris * BYTES_PER_TRIANGLE + instances * BYTES_PER_INSTANCE + texture_bytes
}

/// How many times the triangle count grows when a subdivision modifier goes
/// from `from` levels to `to` levels (each level makes four faces of one).
/// Below 1 when there are fewer levels at render time.
pub fn subdivision_factor(from: i64, to: i64) -> f64 {
    4f64.powi((to - from).clamp(-12, 12) as i32)
}

/// Megabytes (10^6 bytes) with one decimal, for reports.
pub fn megabytes(bytes: u64) -> f64 {
    (bytes as f64 / 1e5).round() / 10.0
}

/// Bytes for people: "512 B", "3.2 KB", "16.8 MB", "1.25 GB" (powers of 10).
pub fn human_bytes(bytes: u64) -> String {
    let b = bytes as f64;
    if bytes < 1000 {
        format!("{bytes} B")
    } else if b < 1e6 {
        format!("{:.1} KB", b / 1e3)
    } else if b < 1e9 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.2} GB", b / 1e9)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A unit cube: 8 vertices, 12 edges, 6 quads, one UV layer.
    struct Cube {
        positions: Vec<f32>,
        edges: Vec<i32>,
        corner_verts: Vec<i32>,
        face_starts: Vec<i32>,
        uvs: Vec<(String, Vec<f32>)>,
    }

    fn cube() -> Cube {
        let positions: Vec<f32> = (0..8)
            .flat_map(|i| [(i & 1) as f32, ((i >> 1) & 1) as f32, ((i >> 2) & 1) as f32])
            .collect();
        let faces: [[i32; 4]; 6] = [
            [0, 2, 3, 1],
            [4, 5, 7, 6],
            [0, 1, 5, 4],
            [2, 6, 7, 3],
            [0, 4, 6, 2],
            [1, 3, 7, 5],
        ];
        let mut edges = Vec::new();
        for f in &faces {
            for k in 0..4 {
                let (a, b) = (f[k].min(f[(k + 1) % 4]), f[k].max(f[(k + 1) % 4]));
                if !edges.chunks(2).any(|e: &[i32]| e == [a, b]) {
                    edges.extend([a, b]);
                }
            }
        }
        let corner_verts: Vec<i32> = faces.iter().flatten().copied().collect();
        let uv: Vec<f32> = (0..24)
            .flat_map(|c| [(c % 4) as f32 * 0.25, (c / 4) as f32 * 0.125])
            .collect();
        Cube {
            positions,
            edges,
            corner_verts,
            face_starts: (0..6).map(|f| f * 4).collect(),
            uvs: vec![("UVMap".into(), uv)],
        }
    }

    fn hash(c: &Cube, smooth: &[u8]) -> u64 {
        mesh_hash(&MeshKeyInput {
            positions: &c.positions,
            edges: &c.edges,
            corner_verts: &c.corner_verts,
            face_starts: &c.face_starts,
            face_smooth: smooth,
            uv_layers: &c.uvs,
            ..Default::default()
        })
    }

    /// The same cube with its vertices renumbered, its faces and edges
    /// listed in another order and every face starting at another corner.
    fn shuffled(c: &Cube) -> Cube {
        let perm = [5, 2, 7, 0, 3, 6, 1, 4];
        let mut positions = vec![0.0; 24];
        for (old, new) in perm.iter().enumerate() {
            positions[*new as usize * 3..*new as usize * 3 + 3]
                .copy_from_slice(&c.positions[old * 3..old * 3 + 3]);
        }
        let order = [3, 0, 5, 1, 4, 2];
        let mut corner_verts = Vec::new();
        let mut uv = Vec::new();
        for (i, f) in order.iter().enumerate() {
            for k in 0..4 {
                let src = f * 4 + (k + i) % 4;
                corner_verts.push(perm[c.corner_verts[src] as usize]);
                uv.extend_from_slice(&c.uvs[0].1[src * 2..src * 2 + 2]);
            }
        }
        let mut edges: Vec<i32> = c
            .edges
            .chunks(2)
            .rev()
            .flat_map(|e| [perm[e[1] as usize], perm[e[0] as usize]])
            .collect();
        edges.rotate_left(4);
        Cube {
            positions,
            edges,
            corner_verts,
            face_starts: (0..6).map(|f| f * 4).collect(),
            uvs: vec![("UVMap".into(), uv)],
        }
    }

    #[test]
    fn mesh_hash_ignores_vertex_face_and_corner_order() {
        let a = cube();
        let b = shuffled(&a);
        assert_ne!(a.corner_verts, b.corner_verts);
        assert_eq!(hash(&a, &[]), hash(&b, &[]));
        // Twice the same input, twice the same answer.
        assert_eq!(hash(&a, &[]), hash(&cube(), &[]));
    }

    #[test]
    fn mesh_hash_sees_geometry_uv_shading_and_winding() {
        let a = cube();
        let base = hash(&a, &[]);
        // The hash is of the mesh's own space: moving the whole object is
        // not a mesh change, but moving its vertices is.
        let mut moved = cube();
        moved
            .positions
            .iter_mut()
            .step_by(3)
            .for_each(|x| *x += 2.0);
        assert_ne!(hash(&moved, &[]), base);
        let mut nudged = cube();
        nudged.positions[0] += 1e-6;
        assert_eq!(hash(&nudged, &[]), base, "below 0.01 mm is the same");
        nudged.positions[0] += 1e-3;
        assert_ne!(hash(&nudged, &[]), base);
        let mut uv = cube();
        uv.uvs[0].1[5] += 0.5;
        assert_ne!(hash(&uv, &[]), base);
        let mut renamed = cube();
        renamed.uvs[0].0 = "Other".into();
        assert_ne!(hash(&renamed, &[]), base);
        assert_ne!(hash(&a, &[1; 6]), base, "smooth shading counts");
        let mut plain = cube();
        plain.uvs.clear();
        let mut flipped = cube();
        flipped.uvs.clear();
        flipped.corner_verts[..4].reverse();
        assert_ne!(hash(&flipped, &[]), hash(&plain, &[]), "winding counts");
        let mats = [0, 0, 1, 0, 0, 0];
        let with_mats = mesh_hash(&MeshKeyInput {
            positions: &a.positions,
            edges: &a.edges,
            corner_verts: &a.corner_verts,
            face_starts: &a.face_starts,
            face_materials: &mats,
            uv_layers: &a.uvs,
            ..Default::default()
        });
        assert_ne!(with_mats, base, "material indices count");
    }

    #[test]
    fn min_rotation_is_canonical() {
        assert_eq!(min_rotation(&[3, 1, 2]), vec![1, 2, 3]);
        assert_eq!(min_rotation(&[2, 3, 1]), vec![1, 2, 3]);
        assert_eq!(min_rotation(&[1, 2, 1, 1]), vec![1, 1, 1, 2]);
        assert!(min_rotation(&[]).is_empty());
    }

    #[test]
    fn texture_memory_formula() {
        // 8-bit RGB is padded to RGBA: 4 bytes per pixel.
        assert_eq!(texture_bytes(2048, 2048, 4, false, false), 16_777_216);
        assert_eq!(texture_bytes(2048, 2048, 3, false, false), 16_777_216);
        // A grayscale map keeps one channel.
        assert_eq!(texture_bytes(1024, 512, 1, false, false), 524_288);
        // Float RGBA: 16 bytes per pixel, half float 8.
        assert_eq!(texture_bytes(4096, 2048, 4, true, false), 134_217_728);
        assert_eq!(texture_bytes(4096, 2048, 4, true, true), 67_108_864);
        assert_eq!(texture_bytes(0, 0, 4, false, false), 0);
        assert_eq!(megabytes(16_777_216), 16.8);
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(3_192), "3.2 KB");
        assert_eq!(human_bytes(16_777_216), "16.8 MB");
        assert_eq!(human_bytes(1_250_000_000), "1.25 GB");
    }

    #[test]
    fn memory_estimates_add_up() {
        // Five unshared copies of a cube cost five meshes, one shared costs one.
        let one = mesh_bytes(8, 12, 24, 6, 1);
        assert_eq!(one, 8 * 24 + 12 * 8 + 24 * 16 + 6 * 21);
        assert_eq!(render_bytes(0, 0, 0), 0);
        assert_eq!(
            render_bytes(1000, 10, 5),
            1000 * BYTES_PER_TRIANGLE + 10 * BYTES_PER_INSTANCE + 5
        );
        assert_eq!(subdivision_factor(1, 3), 16.0);
        assert_eq!(subdivision_factor(2, 2), 1.0);
        assert_eq!(subdivision_factor(2, 1), 0.25);
    }
}
