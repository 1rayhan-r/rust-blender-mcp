//! What makes two datablocks the same, exactly: values compared as they are
//! stored (no rounding, no tolerance, no reordering), so a merge never costs
//! data. Used by file action=dedupe and by the heavy report.

use crate::ops::nodes::{is_id_pointer, socket_value_attr};
use crate::px::{Obj, Px, foreach_get_bool, foreach_get_f32, foreach_get_i16, foreach_get_i32};
use bmcp_geom::{Fnv, MeshIdentity, MeshKeyInput, mesh_bytes, mesh_identity};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use std::collections::{HashMap, HashSet};

/// A plain value as text, exactly: floats by their shortest round-trip form,
/// containers element by element, datablocks by name.
pub fn exact(v: &Obj<'_>) -> String {
    exact_in(v, 0)
}

fn repr(v: &Obj<'_>) -> String {
    v.repr().map(|r| r.to_string()).unwrap_or_default()
}

fn exact_in(v: &Obj<'_>, depth: u8) -> String {
    if v.is_none() {
        return "None".into();
    }
    match v.type_name().as_str() {
        "bool" => return v.is_truthy().unwrap_or(false).to_string(),
        "int" => {
            return v
                .extract::<i64>()
                .map(|i| i.to_string())
                .unwrap_or_else(|_| repr(v));
        }
        "float" => {
            return v
                .extract::<f64>()
                .map(|f| format!("{f:?}"))
                .unwrap_or_default();
        }
        "str" => return format!("{:?}", v.extract::<String>().unwrap_or_default()),
        "set" | "frozenset" => {
            let mut items: Vec<String> = v
                .each()
                .unwrap_or_default()
                .iter()
                .map(|i| exact_in(i, depth + 1))
                .collect();
            items.sort();
            return format!("{{{}}}", items.join(","));
        }
        _ => {}
    }
    if depth > 6 {
        return repr(v);
    }
    if v.hasattr("bl_rna").unwrap_or(false) {
        return match v.getattr("name_full") {
            Ok(n) => format!("@{n}"),
            Err(_) => repr(v),
        };
    }
    // Custom property groups and arrays turn into plain Python containers.
    for convert in ["to_dict", "to_list"] {
        if let Ok(plain) = v.call_method0(convert) {
            return exact_in(&plain, depth + 1);
        }
    }
    if let Ok(dict) = v.cast::<PyDict>() {
        let mut items: Vec<String> = dict
            .iter()
            .map(|(k, item)| format!("{}:{}", exact_in(&k, depth + 1), exact_in(&item, depth + 1)))
            .collect();
        items.sort();
        return format!("{{{}}}", items.join(","));
    }
    match v.try_iter() {
        Ok(items) => {
            let parts: Vec<String> = items
                .map(|i| i.map(|i| exact_in(&i, depth + 1)).unwrap_or_default())
                .collect();
            format!("[{}]", parts.join(","))
        }
        Err(_) => repr(v),
    }
}

/// True for a pointer to an add-on property group. Their values live in the
/// custom properties (compared there), and reading one through RNA creates it.
fn is_property_group(prop: &Obj<'_>) -> bool {
    let mut ty = prop.opt("fixed_type").ok().flatten();
    while let Some(t) = ty {
        if t.string("identifier").is_ok_and(|i| i == "PropertyGroup") {
            return true;
        }
        ty = t.opt("base").ok().flatten();
    }
    false
}

/// Custom properties of a struct or datablock, sorted by name; empty groups
/// (what merely looking at an add-on's settings leaves behind) do not count.
pub fn idprops(s: &Obj<'_>, prefix: &str, out: &mut Vec<String>) {
    let Ok(keys) = s.call_method0("keys").and_then(|k| k.each()) else {
        return;
    };
    let mut names: Vec<String> = keys.iter().filter_map(|k| k.extract().ok()).collect();
    names.sort();
    for k in names {
        if let Ok(v) = s.get_item(&k) {
            let value = exact(&v);
            if value != "{}" {
                out.push(format!("{prefix}prop[{k}]={value}"));
            }
        }
    }
}

/// Properties that say nothing about how a datablock or node renders.
const SKIP: &[&str] = &[
    "rna_type",
    "name",
    "name_full",
    "id_type",
    "session_uid",
    "is_evaluated",
    "original",
    "users",
    "use_fake_user",
    "use_extra_user",
    "is_embedded_data",
    "is_linked_packed",
    "is_missing",
    "is_runtime_data",
    "is_editable",
    "tag",
    "is_library_indirect",
    "library",
    "library_weak_reference",
    "asset_data",
    "override_library",
    "preview",
    "animation_data",
    "paint_active_slot",
    "paint_clone_slot",
    "texture_paint_images",
    "texture_paint_slots",
    "preview_render_type",
    "use_preview_world",
    "select",
    "color_tag",
];

/// What of a node says nothing about how it renders: where it sits, how big
/// it is drawn, its tint and label. (Elsewhere `location` and `color` are
/// data: curve points and color ramp stops have both.)
const NODE_SKIP: &[&str] = &[
    "location",
    "location_absolute",
    "width",
    "height",
    "dimensions",
    "show_options",
    "show_preview",
    "show_texture",
    "color",
    "use_custom_color",
    "parent",
    "label",
    "warning_propagation",
];

/// Collections that are compared some other way (sockets, links, nodes).
const COLLECTION_SKIP: &[&str] = &["inputs", "outputs", "internal_links", "links", "nodes"];

/// A collection this long is not walked; it makes the signature unique so
/// nothing merges on it.
const COLLECTION_CAP: usize = 2048;

/// What a walk of a struct's properties reads.
pub struct Walk<'a> {
    /// Datablock names to read through (planned merges).
    pub rename: &'a HashMap<String, String>,
    /// Also walk collections of structs (color ramp stops, curve points).
    pub collections: bool,
}

fn id_name(v: &Obj<'_>, walk: &Walk<'_>) -> PyResult<String> {
    Ok(if v.is_none() {
        "-".to_string()
    } else {
        let n = v.string("name_full")?;
        walk.rename.get(&n).cloned().unwrap_or(n)
    })
}

/// The render-relevant properties of a struct as "path=value" lines:
/// writable values exactly, datablocks by (merged) name, nested structs and,
/// when asked, collections of structs down to `depth`.
pub fn rna_lines(
    s: &Obj<'_>,
    prefix: &str,
    depth: u8,
    skip: &[&str],
    walk: &Walk<'_>,
    out: &mut Vec<String>,
) -> PyResult<()> {
    for prop in s.path("bl_rna.properties")?.each()? {
        let id = prop.string("identifier")?;
        if SKIP.contains(&id.as_str()) || skip.contains(&id.as_str()) {
            continue;
        }
        let kind = prop.string("type")?;
        if kind == "COLLECTION" {
            if !walk.collections || depth == 0 || COLLECTION_SKIP.contains(&id.as_str()) {
                continue;
            }
            let Ok(items) = s.getattr(id.as_str()).and_then(|c| c.each()) else {
                continue;
            };
            if items.len() > COLLECTION_CAP {
                let at: usize = s
                    .call_method0("as_pointer")
                    .and_then(|p| p.extract())
                    .unwrap_or_default();
                out.push(format!("{prefix}{id}=too large ({}) @{at}", items.len()));
                continue;
            }
            out.push(format!("{prefix}{id}.len={}", items.len()));
            let ids = is_id_pointer(&prop);
            for (i, item) in items.iter().enumerate() {
                if ids {
                    out.push(format!("{prefix}{id}[{i}]=@{}", id_name(item, walk)?));
                } else {
                    rna_lines(
                        item,
                        &format!("{prefix}{id}[{i}]."),
                        depth - 1,
                        &[],
                        walk,
                        out,
                    )?;
                }
            }
            continue;
        }
        if kind == "POINTER" && is_property_group(&prop) {
            continue;
        }
        let Ok(v) = s.getattr(id.as_str()) else {
            continue;
        };
        if kind == "POINTER" {
            if is_id_pointer(&prop) {
                out.push(format!("{prefix}{id}=@{}", id_name(&v, walk)?));
            } else if depth > 0 && !v.is_none() {
                rna_lines(&v, &format!("{prefix}{id}."), depth - 1, &[], walk, out)?;
            }
            continue;
        }
        if prop.b("is_readonly")? {
            continue;
        }
        out.push(format!("{prefix}{id}={}", exact(&v)));
    }
    Ok(())
}

/// Why a material is left out of the comparison, if it is.
pub fn material_skip(mat: &Obj<'_>) -> PyResult<Option<&'static str>> {
    if mat.opt("animation_data")?.is_some() {
        return Ok(Some("is animated"));
    }
    if let Some(tree) = mat.opt("node_tree")?
        && tree.opt("animation_data")?.is_some()
    {
        return Ok(Some("has an animated node tree"));
    }
    Ok(None)
}

fn socket_text(sock: &Obj<'_>, attr: &str, walk: &Walk<'_>) -> PyResult<String> {
    let v = sock.getattr(attr)?;
    if !v.is_none()
        && v.hasattr("bl_rna").unwrap_or(false)
        && v.hasattr("name_full").unwrap_or(false)
    {
        return Ok(format!("@{}", id_name(&v, walk)?));
    }
    Ok(exact(&v))
}

/// Everything about a material that decides how it renders, as one string:
/// its settings and custom properties, and its whole node tree (every node's
/// settings, color ramp stops, curve points, custom properties, every
/// unlinked socket value and every link). Equal strings mean equal materials.
pub fn material_signature(mat: &Obj<'_>, rename: &HashMap<String, String>) -> PyResult<String> {
    let walk = Walk {
        rename,
        collections: true,
    };
    let mut out = Vec::new();
    rna_lines(mat, "", 4, &["node_tree"], &walk, &mut out)?;
    idprops(mat, "", &mut out);
    if let Some(tree) = mat.opt("node_tree")? {
        rna_lines(&tree, "tree.", 1, &[], &walk, &mut out)?;
        idprops(&tree, "tree.", &mut out);
        let mut nodes: Vec<(String, Obj<'_>)> = tree
            .g("nodes")?
            .each()?
            .into_iter()
            .map(|n| Ok((n.string("name")?, n)))
            .collect::<PyResult<_>>()?;
        nodes.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, node) in &nodes {
            let prefix = format!("node[{name}].");
            out.push(format!("{prefix}type={}", node.string("bl_idname")?));
            rna_lines(node, &prefix, 4, NODE_SKIP, &walk, &mut out)?;
            idprops(node, &prefix, &mut out);
            // Every unlinked socket, available or not: availability is
            // refreshed lazily, so a fresh copy may differ from its original.
            for (side, sockets) in [("in", node.g("inputs")?), ("out", node.g("outputs")?)] {
                for sock in sockets.each()? {
                    if sock.b("is_linked").unwrap_or(false) {
                        continue;
                    }
                    if let Some(attr) = socket_value_attr(&sock) {
                        out.push(format!(
                            "{prefix}{side}[{}]={}",
                            sock.string("identifier")?,
                            socket_text(&sock, attr, &walk)?
                        ));
                    }
                }
            }
        }
        let mut links = Vec::new();
        for link in tree.g("links")?.each()? {
            links.push(format!(
                "link {}:{} > {}:{} muted={}",
                link.path("from_node.name")?.extract::<String>()?,
                link.path("from_socket.identifier")?.extract::<String>()?,
                link.path("to_node.name")?.extract::<String>()?,
                link.path("to_socket.identifier")?.extract::<String>()?,
                link.b("is_muted")?,
            ));
        }
        links.sort();
        out.extend(links);
    }
    Ok(out.join("\n"))
}

/// What an image looks like to dedupe.
pub enum ImageKey {
    /// Same key, same picture.
    Key(String),
    /// A candidate that is left alone, and why.
    Skip(&'static str),
    /// Not a file image (generated, render result, no path): not a candidate.
    Ignore,
}

/// Datablocks that come from a library or override one are never merged.
pub fn local(id: &Obj<'_>) -> PyResult<bool> {
    Ok(id.opt("library")?.is_none() && id.opt("override_library")?.is_none())
}

/// The bytes of every packed file of an image (one per tile for UDIMs).
pub fn packed_data(img: &Obj<'_>) -> PyResult<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    if let Ok(files) = img.getattr("packed_files") {
        for f in files.each()? {
            if let Some(p) = f.opt("packed_file")? {
                out.push(p.g("data")?.extract()?);
            }
        }
    }
    if out.is_empty()
        && let Some(p) = img.opt("packed_file")?
    {
        out.push(p.g("data")?.extract()?);
    }
    Ok(out)
}

fn text_prop(o: &Obj<'_>, name: &str) -> String {
    o.getattr(name).map(|v| exact(&v)).unwrap_or_default()
}

/// What makes two image datablocks the same picture: the file (or every
/// packed tile's bytes), how it is read, and its colour space. Images with
/// unsaved changes never match anything.
pub fn image_key(py: Python<'_>, img: &Obj<'_>) -> PyResult<ImageKey> {
    if matches!(
        img.string("type")?.as_str(),
        "RENDER_RESULT" | "COMPOSITING"
    ) {
        return Ok(ImageKey::Ignore);
    }
    let source = img.string("source")?;
    if source != "FILE" && source != "TILED" {
        return Ok(ImageKey::Ignore);
    }
    if !local(img)? {
        return Ok(ImageKey::Skip("linked from a library"));
    }
    if img.b("is_dirty").unwrap_or(true) {
        return Ok(ImageKey::Skip("has unsaved changes"));
    }
    let packed = packed_data(img)?;
    let what = if packed.is_empty() {
        let raw = img.string("filepath")?;
        if raw.is_empty() {
            return Ok(ImageKey::Ignore);
        }
        let lib = img.g("library").ok();
        let abs = crate::ops::io::abspath(py, &raw, lib.as_ref())?;
        let os_path = py.import("os")?.getattr("path")?;
        let norm = os_path.call_method1("normpath", (abs,))?;
        let norm: String = os_path.call_method1("normcase", (norm,))?.extract()?;
        format!("file:{norm}")
    } else {
        let tiles = if source == "TILED" {
            let numbers: Vec<String> = img
                .g("tiles")?
                .each()?
                .iter()
                .map(|t| t.i("number").map(|n| n.to_string()))
                .collect::<PyResult<_>>()?;
            numbers.join(",")
        } else {
            String::new()
        };
        let parts: Vec<String> = packed
            .iter()
            .map(|d| format!("{}:{:016x}", d.len(), Fnv::default().bytes(d).finish()))
            .collect();
        format!("packed:{tiles}:{}", parts.join(","))
    };
    Ok(ImageKey::Key(format!(
        "{source}|{what}|{}|{}|{}|{}|{}|{}|{}",
        img.path("colorspace_settings.name")?.extract::<String>()?,
        img.string("alpha_mode")?,
        img.b("use_half_precision")?,
        img.b("use_view_as_render")?,
        text_prop(img, "display_aspect"),
        text_prop(img, "use_multiview"),
        text_prop(img, "views_format"),
    )))
}

/// Attributes the identity reads in its own way, or that are only selection
/// state (per UV map before 5.0: `.vs.` and `.es.` prefixes).
const OWN_ATTRIBUTES: &[&str] = &[
    "position",
    // The custom normals are read through corner_normals.
    "custom_normal",
    "material_index",
    "sharp_face",
    ".edge_verts",
    ".corner_vert",
    ".corner_edge",
    ".select_vert",
    ".select_edge",
    ".select_poly",
    ".uv_select_vert",
    ".uv_select_edge",
    ".uv_select_face",
];

/// Raw bytes of one generic attribute, or None for a type that cannot be
/// read in bulk.
fn attribute_bytes(attr: &Obj<'_>) -> PyResult<Option<Vec<u8>>> {
    let data = attr.g("data")?;
    let n = data.len()?;
    let floats = |key: &str, width: usize| -> PyResult<Option<Vec<u8>>> {
        let v = foreach_get_f32(&data, key, n * width)?;
        Ok(Some(
            v.iter().flat_map(|x| x.to_bits().to_le_bytes()).collect(),
        ))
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
        "INT32_2D" => ints(2),
        "INT16_2D" => {
            let v = foreach_get_i16(&data, "value", n * 2)?;
            Ok(Some(v.iter().flat_map(|x| x.to_le_bytes()).collect()))
        }
        "BOOLEAN" => Ok(Some(foreach_get_bool(&data, "value", n)?)),
        _ => Ok(None),
    }
}

/// A mesh's identity and size.
pub struct MeshPrint {
    pub identity: MeshIdentity,
    pub bytes: u64,
    pub tris: u64,
}

impl MeshPrint {
    pub fn hash(&self) -> u64 {
        self.identity.hash()
    }
}

/// Settings text of a mesh: its writable properties, custom properties and
/// which UV map and colour attribute are active.
fn mesh_settings(mesh: &Obj<'_>) -> PyResult<String> {
    let none = HashMap::new();
    let walk = Walk {
        rename: &none,
        collections: false,
    };
    let mut out = Vec::new();
    rna_lines(mesh, "mesh.", 1, &[], &walk, &mut out)?;
    idprops(mesh, "mesh.", &mut out);
    let uvs = mesh.g("uv_layers")?;
    out.push(format!("uv_active={}", text_prop(&uvs, "active_index")));
    for layer in uvs.each()? {
        out.push(format!(
            "uv[{}].render={}",
            layer.string("name")?,
            text_prop(&layer, "active_render")
        ));
    }
    if let Ok(colors) = mesh.g("color_attributes") {
        for key in [
            "active_color_name",
            "default_color_name",
            "active_color_index",
            "render_color_index",
        ] {
            out.push(format!("color.{key}={}", text_prop(&colors, key)));
        }
    }
    Ok(out.join("\n"))
}

/// A mesh read exactly: positions (loose vertices included), edges, corners,
/// faces, UV maps with their names, custom normals, every attribute of every
/// domain and type, settings and custom properties, all in element order.
/// Err is why it cannot be compared (an attribute that cannot be read).
pub fn mesh_print(mesh: &Obj<'_>) -> PyResult<Result<MeshPrint, String>> {
    let verts = mesh.g("vertices")?;
    let edges = mesh.g("edges")?;
    let loops = mesh.g("loops")?;
    let polys = mesh.g("polygons")?;
    let (nv, ne, nl, np) = (verts.len()?, edges.len()?, loops.len()?, polys.len()?);
    let positions = foreach_get_f32(&verts, "co", nv * 3)?;
    let edge_verts = foreach_get_i32(&edges, "vertices", ne * 2)?;
    let corner_verts = foreach_get_i32(&loops, "vertex_index", nl)?;
    let corner_edges = foreach_get_i32(&loops, "edge_index", nl)?;
    let face_starts = foreach_get_i32(&polys, "loop_start", np)?;
    let face_materials = foreach_get_i32(&polys, "material_index", np)?;
    let face_smooth = foreach_get_bool(&polys, "use_smooth", np)?;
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
    let mut named: Vec<(String, Obj<'_>)> = Vec::new();
    for attr in mesh.g("attributes")?.each()? {
        let name = attr.string("name")?;
        if OWN_ATTRIBUTES.contains(&name.as_str())
            || uv_names.contains(&name)
            || name.starts_with(".vs.")
            || name.starts_with(".es.")
        {
            continue;
        }
        named.push((name, attr));
    }
    named.sort_by(|a, b| a.0.cmp(&b.0));
    let mut attributes = Vec::new();
    for (name, attr) in named {
        let tag = format!(
            "{name}:{}:{}",
            attr.string("domain")?,
            attr.string("data_type")?
        );
        match attribute_bytes(&attr)? {
            Some(bytes) => attributes.push((tag, bytes)),
            None => {
                return Ok(Err(format!(
                    "has an attribute that cannot be compared ({tag})"
                )));
            }
        }
    }
    let settings = mesh_settings(mesh)?;
    let identity = mesh_identity(&MeshKeyInput {
        positions: &positions,
        edges: &edge_verts,
        corner_verts: &corner_verts,
        corner_edges: &corner_edges,
        face_starts: &face_starts,
        face_materials: &face_materials,
        face_smooth: &face_smooth,
        uv_layers: &uv_layers,
        corner_normals: corner_normals.as_deref(),
        attributes: &attributes,
        settings: &settings,
    });
    Ok(Ok(MeshPrint {
        identity,
        bytes: mesh_bytes(
            nv as u64,
            ne as u64,
            nl as u64,
            np as u64,
            uv_layers.len() as u64,
        ),
        tris: nl.saturating_sub(2 * np) as u64,
    }))
}

/// Modifiers whose result or stored state depends on the mesh's elements or
/// its sculpt data: meshes under them are not merged.
const ORDER_MODIFIERS: &[&str] = &[
    "HOOK",
    "BUILD",
    "EXPLODE",
    "PARTICLE_SYSTEM",
    "MULTIRES",
    "SURFACE_DEFORM",
    "MESH_DEFORM",
    "LAPLACIANDEFORM",
    "CLOTH",
    "SOFT_BODY",
];

/// Names of the objects that have a child parented to one of their vertices.
pub fn vertex_parents(objects: &[Obj<'_>]) -> PyResult<HashSet<String>> {
    let mut out = HashSet::new();
    for o in objects {
        if let Some(p) = o.opt("parent")?
            && matches!(o.string("parent_type")?.as_str(), "VERTEX" | "VERTEX_3")
        {
            out.insert(p.string("name")?);
        }
    }
    Ok(out)
}

/// Why a mesh is left out of the comparison, if it is. `users` are the
/// objects that use it.
pub fn mesh_skip(
    mesh: &Obj<'_>,
    users: &[Obj<'_>],
    vertex_parents: &HashSet<String>,
) -> PyResult<Option<String>> {
    let skip = |why: &str| Ok(Some(why.to_string()));
    if mesh.opt("library")?.is_some() {
        return skip("linked from a library");
    }
    if mesh.opt("override_library")?.is_some() {
        return skip("a library override");
    }
    if mesh.opt("shape_keys")?.is_some() {
        return skip("has shape keys");
    }
    if mesh.opt("animation_data")?.is_some() {
        return skip("is animated");
    }
    if users.is_empty() {
        return skip("not used by an object");
    }
    for attr in mesh.g("attributes")?.each()? {
        if attr.string("name")?.starts_with(".sculpt") {
            return skip("has sculpt data");
        }
    }
    for o in users {
        if o.g("vertex_groups")?.len()? > 0 {
            return skip("its objects have vertex groups");
        }
        if vertex_parents.contains(&o.string("name")?) {
            return skip("its objects have vertex-parented children");
        }
        for slot in o.g("material_slots")?.each()? {
            if slot.string("link")? == "OBJECT" {
                return skip("its objects link material slots to the object");
            }
        }
        for m in o.g("modifiers")?.each()? {
            let kind = m.string("type")?;
            if ORDER_MODIFIERS.contains(&kind.as_str()) {
                return Ok(Some(format!("its objects use a {kind} modifier")));
            }
        }
    }
    Ok(None)
}
