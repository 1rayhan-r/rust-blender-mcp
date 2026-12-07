//! Shared scene inventory: what the depsgraph evaluates (objects, the
//! geometry they make and the instances they place), mesh fingerprints and
//! texture memory. Used by scene, measure check profile=heavy and file dedupe.

use crate::ops::scene::mesh_counts;
use crate::px::{Obj, Px, bpy, py_to_json};
use bmcp_geom::texture_bytes;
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

/// Stops a long walk when the client cancelled the call: checked every `n`
/// steps (a Python call per step is slow enough for that to be cheap).
pub fn check_cancel(step: usize, n: usize) -> PyResult<()> {
    if step.is_multiple_of(n) && crate::runtime::cancelled() {
        return Err(pyo3::exceptions::PyKeyboardInterrupt::new_err("cancelled"));
    }
    Ok(())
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
    for (step, inst) in dg.g("object_instances")?.try_iter()?.enumerate() {
        check_cancel(step, 512)?;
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
