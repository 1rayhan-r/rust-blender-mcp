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

/// The buffers of one mesh that decide how it looks and behaves, in
/// Blender's layout and element order.
#[derive(Default)]
pub struct MeshKeyInput<'a> {
    /// xyz per vertex, loose vertices included.
    pub positions: &'a [f32],
    /// Two vertex indices per edge.
    pub edges: &'a [i32],
    /// Vertex index per face corner.
    pub corner_verts: &'a [i32],
    /// Edge index per face corner.
    pub corner_edges: &'a [i32],
    /// First corner of each face.
    pub face_starts: &'a [i32],
    /// Material slot index per face.
    pub face_materials: &'a [i32],
    /// Smooth-shading flag per face.
    pub face_smooth: &'a [u8],
    /// UV layers in order: name and uv per face corner.
    pub uv_layers: &'a [(String, Vec<f32>)],
    /// Custom normals, xyz per face corner, when the mesh has them.
    pub corner_normals: Option<&'a [f32]>,
    /// Every other attribute: "name:domain:type" and its raw data, by name.
    pub attributes: &'a [(String, Vec<u8>)],
    /// Mesh settings, custom properties and the like, as text.
    pub settings: &'a str,
}

/// Everything that makes one mesh what it is, as named byte blobs in element
/// order. Two meshes are the same only when every blob is the same, byte for
/// byte: no tolerance, no reordering, so anything that depends on element
/// order (vertex parents, hooks, index-based nodes, caches) cannot tell them
/// apart. The hash only buckets candidates; `difference` decides.
#[derive(Default, Clone, Debug, PartialEq, Eq)]
pub struct MeshIdentity {
    parts: Vec<(String, Vec<u8>)>,
}

impl MeshIdentity {
    pub fn add(&mut self, name: &str, bytes: Vec<u8>) -> &mut Self {
        self.parts.push((name.to_string(), bytes));
        self
    }

    pub fn add_f32(&mut self, name: &str, v: &[f32]) -> &mut Self {
        self.add(
            name,
            v.iter().flat_map(|x| x.to_bits().to_le_bytes()).collect(),
        )
    }

    pub fn add_i32(&mut self, name: &str, v: &[i32]) -> &mut Self {
        self.add(name, v.iter().flat_map(|x| x.to_le_bytes()).collect())
    }

    /// Bucket key; equal data always gives an equal hash.
    pub fn hash(&self) -> u64 {
        let mut h = Fnv::default();
        h.u64(self.parts.len() as u64);
        for (name, bytes) in &self.parts {
            h.str(name).u64(bytes.len() as u64).bytes(bytes);
        }
        h.finish()
    }

    /// The first thing that differs from `other`, or None when the two are
    /// the same byte for byte.
    pub fn difference(&self, other: &Self) -> Option<String> {
        for (a, b) in self.parts.iter().zip(&other.parts) {
            if a.0 != b.0 {
                return Some(format!("{} / {}", a.0, b.0));
            }
            if a.1 != b.1 {
                return Some(a.0.clone());
            }
        }
        (self.parts.len() != other.parts.len()).then(|| "part count".to_string())
    }
}

/// The identity of a mesh from its raw buffers (see MeshIdentity).
pub fn mesh_identity(m: &MeshKeyInput<'_>) -> MeshIdentity {
    let mut id = MeshIdentity::default();
    id.add_i32(
        "counts",
        &[
            (m.positions.len() / 3) as i32,
            (m.edges.len() / 2) as i32,
            m.corner_verts.len() as i32,
            m.face_starts.len() as i32,
        ],
    );
    id.add_f32("position", m.positions)
        .add_i32("edge_verts", m.edges)
        .add_i32("corner_vert", m.corner_verts)
        .add_i32("corner_edge", m.corner_edges)
        .add_i32("face_start", m.face_starts)
        .add_i32("face_material", m.face_materials)
        .add("face_smooth", m.face_smooth.to_vec());
    for (name, uv) in m.uv_layers {
        id.add_f32(&format!("uv:{name}"), uv);
    }
    if let Some(n) = m.corner_normals {
        id.add_f32("corner_normals", n);
    }
    for (tag, data) in m.attributes {
        id.add(&format!("attr:{tag}"), data.clone());
    }
    id.add("settings", m.settings.as_bytes().to_vec());
    id
}

/// Hash of a mesh's identity: a bucket key, not proof of equality.
pub fn mesh_hash(m: &MeshKeyInput<'_>) -> u64 {
    mesh_identity(m).hash()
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
    #[derive(Clone)]
    struct Cube {
        positions: Vec<f32>,
        edges: Vec<i32>,
        corner_verts: Vec<i32>,
        corner_edges: Vec<i32>,
        face_starts: Vec<i32>,
        face_materials: Vec<i32>,
        uvs: Vec<(String, Vec<f32>)>,
        attributes: Vec<(String, Vec<u8>)>,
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
        let mut edges: Vec<i32> = Vec::new();
        let mut corner_edges = Vec::new();
        for f in &faces {
            for k in 0..4 {
                let (a, b) = (f[k].min(f[(k + 1) % 4]), f[k].max(f[(k + 1) % 4]));
                let at = edges.chunks(2).position(|e| e == [a, b]);
                let at = at.unwrap_or_else(|| {
                    edges.extend([a, b]);
                    edges.len() / 2 - 1
                });
                corner_edges.push(at as i32);
            }
        }
        let uv: Vec<f32> = (0..24)
            .flat_map(|c| [(c % 4) as f32 * 0.25, (c / 4) as f32 * 0.125])
            .collect();
        Cube {
            positions,
            edges,
            corner_verts: faces.iter().flatten().copied().collect(),
            corner_edges,
            face_starts: (0..6).map(|f| f * 4).collect(),
            face_materials: vec![0; 6],
            uvs: vec![("UVMap".into(), uv)],
            attributes: Vec::new(),
        }
    }

    fn identity(c: &Cube, smooth: &[u8], settings: &str) -> MeshIdentity {
        mesh_identity(&MeshKeyInput {
            positions: &c.positions,
            edges: &c.edges,
            corner_verts: &c.corner_verts,
            corner_edges: &c.corner_edges,
            face_starts: &c.face_starts,
            face_materials: &c.face_materials,
            face_smooth: smooth,
            uv_layers: &c.uvs,
            attributes: &c.attributes,
            settings,
            ..Default::default()
        })
    }

    fn hash(c: &Cube) -> u64 {
        identity(c, &[0; 6], "").hash()
    }

    #[test]
    fn identical_meshes_have_the_same_identity() {
        let (a, b) = (cube(), cube());
        assert_eq!(identity(&a, &[0; 6], ""), identity(&b, &[0; 6], ""));
        assert_eq!(hash(&a), hash(&b));
        assert_eq!(
            identity(&a, &[0; 6], "").difference(&identity(&b, &[0; 6], "")),
            None
        );
    }

    /// The same cube with its vertices renumbered, as other software would
    /// write it: the shape is the same, the element order is not.
    fn renumbered(c: &Cube) -> Cube {
        let perm = [5, 2, 7, 0, 3, 6, 1, 4];
        let mut positions = vec![0.0; 24];
        for (old, new) in perm.iter().enumerate() {
            positions[*new as usize * 3..*new as usize * 3 + 3]
                .copy_from_slice(&c.positions[old * 3..old * 3 + 3]);
        }
        Cube {
            positions,
            edges: c.edges.iter().map(|v| perm[*v as usize]).collect(),
            corner_verts: c.corner_verts.iter().map(|v| perm[*v as usize]).collect(),
            ..c.clone()
        }
    }

    #[test]
    fn element_order_is_part_of_the_identity() {
        let a = cube();
        let b = renumbered(&a);
        assert_ne!(hash(&a), hash(&b), "a renumbered mesh is not the same mesh");
        assert_eq!(
            identity(&a, &[0; 6], "").difference(&identity(&b, &[0; 6], "")),
            Some("position".into())
        );
        // Faces listed in another order, same corners: not the same either.
        let mut faces = cube();
        faces.corner_verts.rotate_left(4);
        faces.corner_edges.rotate_left(4);
        assert_ne!(hash(&a), hash(&faces));
        // A face that starts at another corner.
        let mut start = cube();
        start.corner_verts[..4].rotate_left(1);
        assert_ne!(hash(&a), hash(&start));
    }

    #[test]
    fn loose_vertices_count() {
        // Vertex-only meshes (point clouds, instancing parents): the
        // positions are all there is.
        let at = |p: &[f32]| {
            mesh_identity(&MeshKeyInput {
                positions: p,
                ..Default::default()
            })
        };
        let a = at(&[0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
        let b = at(&[5.0, 5.0, 5.0, 9.0, 9.0, 9.0, -3.0, 0.0, 1.0]);
        assert_ne!(a.hash(), b.hash());
        assert_eq!(a.difference(&b), Some("position".into()));
        // One loose vertex of a mesh moved.
        let mut c = cube();
        c.positions.extend([3.0, 3.0, 3.0]);
        let mut d = c.clone();
        d.positions[24] = 4.0;
        assert_ne!(hash(&c), hash(&d));
    }

    #[test]
    fn face_attributes_stay_with_their_faces() {
        // Two triangles, A at z=0 and B at z=1, and one int per face.
        let pos = [
            0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 1.0, 0.0, 1.0, 0.0, 1.0,
            1.0,
        ];
        let tag = vec![(
            "tag:FACE:INT".to_string(),
            [0i32, 1]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<u8>>(),
        )];
        let id = |corners: &[i32]| {
            mesh_identity(&MeshKeyInput {
                positions: &pos,
                corner_verts: corners,
                face_starts: &[0, 3],
                attributes: &tag,
                ..Default::default()
            })
        };
        // Faces swapped, attribute array unchanged: face A now carries 1.
        let (ab, ba) = (id(&[0, 1, 2, 3, 4, 5]), id(&[3, 4, 5, 0, 1, 2]));
        assert_ne!(ab.hash(), ba.hash());
        assert!(ab.difference(&ba).is_some());
    }

    #[test]
    fn nothing_is_rounded_or_mapped() {
        let base = hash(&cube());
        let mut nudged = cube();
        nudged.positions[0] += 1e-6;
        assert_ne!(hash(&nudged), base, "no tolerance");
        let mut neg_zero = cube();
        neg_zero.positions[0] = -0.0;
        assert_ne!(hash(&neg_zero), base, "-0.0 is not 0.0");
        let mut nan = cube();
        nan.positions[0] = f32::NAN;
        assert_ne!(hash(&nan), base, "NaN is not 0");
        let mut uv = cube();
        uv.uvs[0].1[5] += 1e-7;
        assert_ne!(hash(&uv), base);
        let mut renamed = cube();
        renamed.uvs[0].0 = "Other".into();
        assert_ne!(hash(&renamed), base, "UV map names count");
    }

    #[test]
    fn shading_materials_attributes_and_settings_count() {
        let a = cube();
        let base = identity(&a, &[0; 6], "");
        assert_ne!(
            identity(&a, &[1; 6], "").hash(),
            base.hash(),
            "smooth shading"
        );
        let mut mats = cube();
        mats.face_materials[2] = 1;
        assert_ne!(hash(&mats), base.hash(), "material indices");
        let mut flipped = cube();
        flipped.corner_verts[..4].reverse();
        assert_ne!(hash(&flipped), base.hash(), "winding");
        let mut crease = cube();
        crease
            .attributes
            .push(("crease_edge:EDGE:FLOAT".into(), vec![0, 0, 128, 63]));
        assert_ne!(hash(&crease), base.hash(), "creases and bevel weights");
        assert_ne!(
            identity(&a, &[0; 6], "mesh[\"lod\"]=2").hash(),
            base.hash(),
            "custom properties and settings"
        );
        // Attribute bytes cannot slide into a neighbour's.
        let mut x = cube();
        x.attributes = vec![
            ("a:POINT:INT".into(), vec![1, 2]),
            ("b:POINT:INT".into(), vec![3]),
        ];
        let mut y = cube();
        y.attributes = vec![
            ("a:POINT:INT".into(), vec![1]),
            ("b:POINT:INT".into(), vec![2, 3]),
        ];
        assert_ne!(hash(&x), hash(&y));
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
