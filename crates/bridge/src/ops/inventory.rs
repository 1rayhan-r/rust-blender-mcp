//! Shared scene inventory: what the depsgraph evaluates (objects, the
//! geometry they make and the instances they place), mesh fingerprints and
//! texture memory. Used by scene, measure check profile=heavy and file dedupe.

use crate::ops::scene::mesh_counts;
use crate::px::{Obj, Px, bpy, foreach_get_bool, foreach_get_f32, foreach_get_i32, py_to_json};
use bmcp_geom::{Fnv, MeshKeyInput, mesh_bytes, mesh_hash, texture_bytes};
use pyo3::prelude::*;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// persistent_id entries past the instance's depth hold INT_MAX.
const UNUSED_ID: i64 = i32::MAX as i64;

pub fn depsgraph(py: Python<'_>) -> PyResult<Obj<'_>> {
    bpy(py)?
        .path("context")?
        .call_method0("evaluated_depsgraph_get")
}

/// One entry of the evaluated depsgraph, classified.
pub struct Occurrence {
    /// A real instance placed by `owner` (collection, Geometry Nodes, vertex,
    /// face or particle instancing), not the owner's own geometry.
    pub instance: bool,
    /// The original object whose geometry this is or that placed the instance.
    pub owner: String,
    /// For instances of an object: that object. None for the owner's own
    /// geometry and for geometry a Geometry Nodes tree makes itself.
    pub prototype: Option<String>,
    /// Type of the evaluated object (MESH for curves turned into meshes).
    pub kind: String,
}

fn original_name(o: &Obj<'_>) -> PyResult<String> {
    o.path("original.name")?.extract()
}

/// Walks the evaluated depsgraph. The instance object handed to `f` is only
/// valid during the call: read what is needed, do not keep it.
pub fn each_occurrence<'py>(
    py: Python<'py>,
    mut f: impl FnMut(&Obj<'py>, &Occurrence) -> PyResult<()>,
) -> PyResult<()> {
    let dg = depsgraph(py)?;
    for inst in dg.g("object_instances")?.try_iter()? {
        let inst = inst?;
        let ob = inst.g("object")?;
        let kind = ob.string("type")?;
        let occ = if !inst.b("is_instance")? {
            Occurrence {
                instance: false,
                owner: original_name(&ob)?,
                prototype: None,
                kind,
            }
        } else {
            let owner = match inst.opt("parent")? {
                Some(p) => original_name(&p)?,
                None => original_name(&ob)?,
            };
            let proto = match inst.opt("instance_object")? {
                Some(io) => original_name(&io)?,
                None => original_name(&ob)?,
            };
            let pid: Vec<i64> = inst.g("persistent_id")?.extract().unwrap_or_default();
            // Curves, text and other non-mesh objects hand their mesh over
            // as an "instance" of themselves with no instance index.
            let own = proto == owner && pid.iter().skip(1).all(|v| *v == UNUSED_ID);
            Occurrence {
                instance: !own,
                prototype: (proto != owner).then_some(proto),
                owner,
                kind,
            }
        };
        f(&inst, &occ)?;
    }
    Ok(())
}

/// persistent_id without its unused tail.
pub fn persistent_id(inst: &Obj<'_>) -> Vec<i64> {
    let mut pid: Vec<i64> = inst
        .g("persistent_id")
        .and_then(|p| p.extract())
        .unwrap_or_default();
    while pid.len() > 1 && pid.last() == Some(&UNUSED_ID) {
        pid.pop();
    }
    pid
}

/// Triangles of the evaluated mesh an instance entry points at, cached per
/// mesh so instances sharing geometry are counted once.
pub struct TrisCache {
    by_mesh: HashMap<usize, u64>,
}

impl TrisCache {
    pub fn new() -> Self {
        Self {
            by_mesh: HashMap::new(),
        }
    }

    /// (mesh pointer, triangles) of a MESH entry, None for other types.
    pub fn get(&mut self, inst: &Obj<'_>, kind: &str) -> PyResult<Option<(usize, u64)>> {
        if kind != "MESH" {
            return Ok(None);
        }
        let Some(data) = inst.g("object")?.opt("data")? else {
            return Ok(None);
        };
        let ptr: usize = data.call_method0("as_pointer")?.extract()?;
        if let Some(t) = self.by_mesh.get(&ptr) {
            return Ok(Some((ptr, *t)));
        }
        let tris = mesh_counts(&data)?.2 as u64;
        self.by_mesh.insert(ptr, tris);
        Ok(Some((ptr, tris)))
    }
}

/// What one object weighs once evaluated.
#[derive(Default, Clone, Debug)]
pub struct Weight {
    /// Triangles of its own evaluated geometry (modifiers applied).
    pub own_tris: u64,
    /// Instances it places, nested ones included.
    pub instances: u64,
    /// Triangles of all those instances together.
    pub instanced_tris: u64,
}

/// The evaluated scene in numbers.
#[derive(Default)]
pub struct Census {
    pub objects: HashMap<String, Weight>,
    /// Triangles drawn, every instance counted.
    pub total_tris: u64,
    /// Triangles of distinct evaluated meshes: what memory holds.
    pub unique_tris: u64,
    pub instances: u64,
    /// Instances and their triangles per prototype ("<owner> geometry" for
    /// geometry a Geometry Nodes tree instances).
    pub prototypes: HashMap<String, (u64, u64)>,
}

pub fn census(py: Python<'_>) -> PyResult<Census> {
    let mut c = Census::default();
    let mut tris = TrisCache::new();
    let mut seen: HashSet<usize> = HashSet::new();
    each_occurrence(py, |inst, occ| {
        let mesh = tris.get(inst, &occ.kind)?;
        let t = mesh.map(|m| m.1).unwrap_or(0);
        if let Some((ptr, t)) = mesh
            && seen.insert(ptr)
        {
            c.unique_tris += t;
        }
        c.total_tris += t;
        let w = c.objects.entry(occ.owner.clone()).or_default();
        if occ.instance {
            w.instances += 1;
            w.instanced_tris += t;
            c.instances += 1;
            let key = occ
                .prototype
                .clone()
                .unwrap_or_else(|| format!("{} geometry", occ.owner));
            let p = c.prototypes.entry(key).or_default();
            p.0 += 1;
            p.1 += t;
        } else {
            w.own_tris += t;
        }
        Ok(())
    })?;
    Ok(c)
}

/// How an object places instances, if it does: collection, geometry_nodes,
/// verts, faces or particles.
pub fn instancing(o: &Obj<'_>) -> PyResult<Option<(&'static str, Option<String>)>> {
    match o.string("instance_type")?.as_str() {
        "COLLECTION" => {
            let coll = o
                .opt("instance_collection")?
                .map(|c| c.string("name"))
                .transpose()?;
            if coll.is_some() {
                return Ok(Some(("collection", coll)));
            }
        }
        "VERTS" => return Ok(Some(("verts", None))),
        "FACES" => return Ok(Some(("faces", None))),
        _ => {}
    }
    for m in o.g("modifiers")?.each()? {
        match m.string("type")?.as_str() {
            "NODES" => return Ok(Some(("geometry_nodes", None))),
            "PARTICLE_SYSTEM" => return Ok(Some(("particles", None))),
            _ => {}
        }
    }
    Ok(None)
}

/// Subdivision levels added at render time over the viewport, summed over
/// the enabled Subdivision Surface and Multiresolution modifiers.
pub fn render_extra_levels(o: &Obj<'_>) -> PyResult<i64> {
    let mut extra = 0;
    for m in o.g("modifiers")?.each()? {
        let kind = m.string("type")?;
        if kind != "SUBSURF" && kind != "MULTIRES" {
            continue;
        }
        let render = if m.b("show_render")? {
            m.i("render_levels")?
        } else {
            0
        };
        let viewport = if m.b("show_viewport")? {
            m.i("levels")?
        } else {
            0
        };
        extra += render - viewport;
    }
    Ok(extra)
}

/// A mesh's fingerprint and size.
pub struct MeshPrint {
    pub hash: u64,
    pub bytes: u64,
    pub tris: u64,
}

/// Standard attributes the fingerprint reads in its own way.
const KNOWN_ATTRIBUTES: &[&str] = &[
    "position",
    "sharp_face",
    "material_index",
    "sharp_edge",
    // Custom normals are read as corner normals, order-independently.
    "custom_normal",
];

/// Raw bytes of one generic attribute, or None for a type that cannot be
/// read in bulk.
fn attribute_bytes(attr: &Obj<'_>) -> PyResult<Option<Vec<u8>>> {
    let data = attr.g("data")?;
    let n = data.len()?;
    let floats = |key: &str, width: usize| -> PyResult<Option<Vec<u8>>> {
        let v = foreach_get_f32(&data, key, n * width)?;
        Ok(Some(v.iter().flat_map(|x| x.to_le_bytes()).collect()))
    };
    let ints = |width: usize| -> PyResult<Option<Vec<u8>>> {
        let v = foreach_get_i32(&data, "value", n * width)?;
        Ok(Some(v.iter().flat_map(|x| x.to_le_bytes()).collect()))
    };
    match attr.string("data_type")?.as_str() {
        "FLOAT" => floats("value", 1),
        "FLOAT2" => floats("vector", 2),
        "FLOAT_VECTOR" => floats("vector", 3),
        "FLOAT_COLOR" | "BYTE_COLOR" => floats("color", 4),
        "QUATERNION" => floats("value", 4),
        "FLOAT4X4" => floats("value", 16),
        "INT" | "INT8" => ints(1),
        "INT32_2D" | "INT16_2D" => ints(2),
        "BOOLEAN" => Ok(Some(foreach_get_bool(&data, "value", n)?)),
        _ => Ok(None),
    }
}

/// Fingerprint of a mesh (see bmcp_geom::mesh_hash): its geometry, UV
/// layers, custom normals, smoothing, material indices and other
/// attributes, independent of vertex order. Material slots are not part of
/// it.
pub fn mesh_print(mesh: &Obj<'_>) -> PyResult<MeshPrint> {
    let verts = mesh.g("vertices")?;
    let edges = mesh.g("edges")?;
    let loops = mesh.g("loops")?;
    let polys = mesh.g("polygons")?;
    let (nv, ne, nl, np) = (verts.len()?, edges.len()?, loops.len()?, polys.len()?);
    let positions = foreach_get_f32(&verts, "co", nv * 3)?;
    let edge_verts = foreach_get_i32(&edges, "vertices", ne * 2)?;
    let corner_verts = foreach_get_i32(&loops, "vertex_index", nl)?;
    let face_starts = foreach_get_i32(&polys, "loop_start", np)?;
    let face_materials = foreach_get_i32(&polys, "material_index", np)?;
    let face_smooth = foreach_get_bool(&polys, "use_smooth", np)?;
    let attributes = mesh.g("attributes")?;
    let sharp_edges = match attributes.call_method1("get", ("sharp_edge",))? {
        a if a.is_none() => None,
        a => Some(foreach_get_bool(&a.g("data")?, "value", ne)?),
    };
    let mut uv_layers = Vec::new();
    let mut uv_names = HashSet::new();
    for layer in mesh.g("uv_layers")?.each()? {
        let name = layer.string("name")?;
        uv_names.insert(name.clone());
        uv_layers.push((name, foreach_get_f32(&layer.g("uv")?, "vector", nl * 2)?));
    }
    let corner_normals = if mesh.b("has_custom_normals")? {
        Some(foreach_get_f32(
            &mesh.g("corner_normals")?,
            "vector",
            nl * 3,
        )?)
    } else {
        None
    };
    let mut extra = Vec::new();
    let mut names: Vec<(String, Obj<'_>)> = Vec::new();
    for attr in attributes.each()? {
        let name = attr.string("name")?;
        if name.starts_with('.')
            || KNOWN_ATTRIBUTES.contains(&name.as_str())
            || uv_names.contains(&name)
        {
            continue;
        }
        names.push((name, attr));
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, attr) in names {
        let tag = format!(
            "{name}:{}:{}",
            attr.string("domain")?,
            attr.string("data_type")?
        );
        match attribute_bytes(&attr)? {
            Some(bytes) => extra.push((tag, bytes)),
            // Unreadable: make the mesh unlike any other.
            None => extra.push((
                tag,
                mesh.call_method0("as_pointer")?
                    .extract::<usize>()?
                    .to_le_bytes()
                    .to_vec(),
            )),
        }
    }
    if !mesh.b("use_auto_texspace")? {
        let mut h = Fnv::default();
        for key in ["texspace_location", "texspace_size"] {
            for v in mesh.g(key)?.extract::<Vec<f64>>()? {
                h.u64(v.to_bits());
            }
        }
        extra.push(("texspace".into(), h.finish().to_le_bytes().to_vec()));
    }
    let hash = mesh_hash(&MeshKeyInput {
        positions: &positions,
        edges: &edge_verts,
        sharp_edges: sharp_edges.as_deref(),
        corner_verts: &corner_verts,
        face_starts: &face_starts,
        face_materials: &face_materials,
        face_smooth: &face_smooth,
        uv_layers: &uv_layers,
        corner_normals: corner_normals.as_deref(),
        extra: &extra,
    });
    Ok(MeshPrint {
        hash,
        bytes: mesh_bytes(
            nv as u64,
            ne as u64,
            nl as u64,
            np as u64,
            uv_layers.len() as u64,
        ),
        tris: nl.saturating_sub(2 * np) as u64,
    })
}

/// Why a mesh cannot be merged with an identical one, if it cannot.
pub fn mesh_unmergeable(mesh: &Obj<'_>, users: &[Obj<'_>]) -> PyResult<Option<&'static str>> {
    if mesh.opt("library")?.is_some() {
        return Ok(Some("linked from a library"));
    }
    if mesh.opt("override_library")?.is_some() {
        return Ok(Some("a library override"));
    }
    if mesh.opt("shape_keys")?.is_some() {
        return Ok(Some("has shape keys"));
    }
    if mesh.opt("animation_data")?.is_some() {
        return Ok(Some("is animated"));
    }
    for o in users {
        if o.g("vertex_groups")?.len()? > 0 {
            return Ok(Some("its objects have vertex groups"));
        }
    }
    Ok(None)
}

/// Objects using each mesh, by mesh name.
pub fn mesh_users<'py>(py: Python<'py>) -> PyResult<HashMap<String, Vec<Obj<'py>>>> {
    let mut map: HashMap<String, Vec<Obj<'py>>> = HashMap::new();
    for o in bpy(py)?.path("data.objects")?.each()? {
        if o.string("type")? != "MESH" {
            continue;
        }
        if let Some(d) = o.opt("data")? {
            map.entry(d.string("name_full")?).or_default().push(o);
        }
    }
    Ok(map)
}

/// Names of the materials in a mesh's slots ("" for empty ones), mapped
/// through `rename` (planned merges).
pub fn slot_names(mesh: &Obj<'_>, rename: &HashMap<String, String>) -> PyResult<Vec<String>> {
    mesh.g("materials")?
        .each()?
        .iter()
        .map(|m| {
            if m.is_none() {
                return Ok(String::new());
            }
            let n = m.string("name_full")?;
            Ok(rename.get(&n).cloned().unwrap_or(n))
        })
        .collect()
}

/// Render-time memory of one image.
pub struct ImageMem {
    pub name: String,
    pub size: [u64; 2],
    pub channels: u32,
    pub float: bool,
    pub half: bool,
    pub tiles: u64,
    pub bytes: u64,
    /// A file image whose pixels could not be read.
    pub missing: bool,
}

/// Images something other than a fake user uses, render results excluded.
pub fn used_images<'py>(py: Python<'py>) -> PyResult<Vec<Obj<'py>>> {
    let mut out = Vec::new();
    for img in bpy(py)?.path("data.images")?.each()? {
        if matches!(
            img.string("type")?.as_str(),
            "RENDER_RESULT" | "COMPOSITING"
        ) {
            continue;
        }
        let users = img.i("users")? - img.b("use_fake_user")? as i64;
        if users > 0 {
            out.push(img);
        }
    }
    Ok(out)
}

/// Size and memory of an image. Reading the size loads the pixels; an image
/// that was not loaded before is freed again afterwards.
pub fn image_mem(img: &Obj<'_>) -> PyResult<ImageMem> {
    let was_loaded = img.b("has_data").unwrap_or(true);
    let size: Vec<u64> = img.g("size")?.extract().unwrap_or_default();
    if !was_loaded {
        let _ = img.call_method0("buffers_free");
    }
    let (w, h) = (
        size.first().copied().unwrap_or(0),
        size.get(1).copied().unwrap_or(0),
    );
    let channels = img.i("channels").unwrap_or(4).max(0) as u32;
    let float = img.b("is_float").unwrap_or(false);
    let half = float && img.b("use_half_precision").unwrap_or(false);
    let tiles = if img.string("source")? == "TILED" {
        img.g("tiles")?.len()?.max(1) as u64
    } else {
        1
    };
    let source = img.string("source")?;
    Ok(ImageMem {
        name: img.string("name")?,
        size: [w, h],
        channels,
        float,
        half,
        tiles,
        bytes: texture_bytes(w, h, channels, float, half) * tiles,
        missing: w == 0 && matches!(source.as_str(), "FILE" | "SEQUENCE" | "TILED"),
    })
}

/// A custom property value as JSON (groups as objects, arrays as lists).
pub fn idprop_json(v: &Obj<'_>) -> Value {
    if let Ok(d) = v.call_method0("to_dict") {
        return idprop_json(&d);
    }
    if let Ok(dict) = v.cast::<pyo3::types::PyDict>() {
        let mut m = Map::new();
        for (k, item) in dict.iter() {
            m.insert(k.to_string(), idprop_json(&item));
        }
        return Value::Object(m);
    }
    if let Ok(l) = v.call_method0("to_list") {
        return idprop_json(&l);
    }
    if matches!(v.type_name().as_str(), "list" | "tuple")
        && let Ok(items) = v.each()
    {
        return Value::Array(items.iter().map(idprop_json).collect());
    }
    py_to_json(v)
}
