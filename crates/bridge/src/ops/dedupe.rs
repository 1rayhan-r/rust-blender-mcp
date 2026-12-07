//! file action=dedupe: identical datablocks merged into one shared
//! datablock. Images first (same file or packed data, same colour space),
//! then numbered copies of materials whose settings and node trees match
//! (image references compared after the image merge), then meshes with the
//! same fingerprint and material slots (after the material merge). The plan
//! is the same for dry_run and for real; measure check profile=heavy reuses it.

use crate::error::{OpResult, invalid};
use crate::ops::inventory::{image_mem, mesh_print, mesh_unmergeable, mesh_users, slot_names};
use crate::ops::io::abspath;
use crate::ops::nodes::{is_id_pointer, socket_value_attr};
use crate::ops::util::object_mode;
use crate::px::{Obj, Px, bpy, py_to_json};
use bmcp_geom::{Fnv, human_bytes, megabytes};
use bmcp_proto::{FileArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

pub const KINDS: &[&str] = &["meshes", "images", "materials"];

/// Datablocks merged into one kept datablock.
pub struct Group {
    pub keep: String,
    pub merge: Vec<String>,
    /// Users of the kept datablock once the others are merged into it.
    pub users: i64,
    /// Memory freed (meshes and images; 0 for materials).
    pub bytes: u64,
    /// Triangles per mesh (meshes only).
    pub tris: u64,
}

impl Group {
    fn json(&self) -> Value {
        json!({
            "keep": self.keep,
            "merged": self.merge,
            "users": self.users,
            "bytes": self.bytes,
            "mb": megabytes(self.bytes),
        })
    }
}

#[derive(Default)]
pub struct Plan {
    pub images: Vec<Group>,
    pub materials: Vec<Group>,
    pub meshes: Vec<Group>,
    /// Datablocks left alone, with the reason ("3 meshes: has shape keys").
    pub skipped: BTreeMap<String, usize>,
    /// Fingerprint of every mesh that was compared, by name.
    pub mesh_hashes: HashMap<String, u64>,
}

impl Plan {
    pub fn bytes(&self) -> u64 {
        self.images
            .iter()
            .chain(&self.meshes)
            .map(|g| g.bytes)
            .sum()
    }
}

/// The kept member: the preferred name if present, else most users, then
/// the shortest name, then alphabetical.
fn keeper(members: &[(String, i64)], prefer: Option<&str>) -> usize {
    if let Some(p) = prefer
        && let Some(i) = members.iter().position(|m| m.0 == p)
    {
        return i;
    }
    let mut best = 0;
    for (i, m) in members.iter().enumerate() {
        let b = &members[best];
        if (m.1, std::cmp::Reverse(m.0.len()), std::cmp::Reverse(&m.0))
            > (b.1, std::cmp::Reverse(b.0.len()), std::cmp::Reverse(&b.0))
        {
            best = i;
        }
    }
    best
}

/// Partitions members by key and returns groups of two or more, keeper first.
fn groups_by_key(
    members: Vec<(String, i64, String)>,
    prefer: impl Fn(&[(String, i64)]) -> Option<String>,
) -> Vec<(Vec<(String, i64)>, usize)> {
    let mut by_key: BTreeMap<String, Vec<(String, i64)>> = BTreeMap::new();
    for (name, users, key) in members {
        by_key.entry(key).or_default().push((name, users));
    }
    let mut out = Vec::new();
    for (_, mut list) in by_key {
        if list.len() < 2 {
            continue;
        }
        list.sort();
        let p = prefer(&list);
        let k = keeper(&list, p.as_deref());
        out.push((list, k));
    }
    out
}

fn to_group(list: &[(String, i64)], k: usize) -> Group {
    Group {
        keep: list[k].0.clone(),
        merge: list
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != k)
            .map(|(_, m)| m.0.clone())
            .collect(),
        users: list.iter().map(|m| m.1).sum(),
        bytes: 0,
        tris: 0,
    }
}

fn local(id: &Obj<'_>) -> PyResult<bool> {
    Ok(id.opt("library")?.is_none() && id.opt("override_library")?.is_none())
}

/// What makes two image datablocks the same picture: the file (or the
/// packed bytes), how it is read, and its colour space.
fn image_key(py: Python<'_>, img: &Obj<'_>) -> PyResult<Option<String>> {
    if !local(img)?
        || matches!(
            img.string("type")?.as_str(),
            "RENDER_RESULT" | "COMPOSITING"
        )
    {
        return Ok(None);
    }
    let source = img.string("source")?;
    if source != "FILE" && source != "TILED" {
        return Ok(None);
    }
    let what = match img.opt("packed_file")? {
        Some(packed) => {
            let bytes: Vec<u8> = packed.g("data")?.extract()?;
            format!(
                "packed:{}:{:016x}",
                bytes.len(),
                Fnv::default().bytes(&bytes).finish()
            )
        }
        None => {
            let raw = img.string("filepath")?;
            if raw.is_empty() {
                return Ok(None);
            }
            let lib = img.g("library").ok();
            let abs = abspath(py, &raw, lib.as_ref())?;
            let os_path = py.import("os")?.getattr("path")?;
            let norm = os_path.call_method1("normpath", (abs,))?;
            let norm: String = os_path.call_method1("normcase", (norm,))?.extract()?;
            format!("file:{norm}")
        }
    };
    Ok(Some(format!(
        "{source}|{what}|{}|{}|{}|{}",
        img.path("colorspace_settings.name")?.extract::<String>()?,
        img.string("alpha_mode")?,
        img.b("use_half_precision")?,
        img.b("use_view_as_render")?,
    )))
}

fn plan_images(py: Python<'_>, plan: &mut Plan) -> PyResult<HashMap<String, String>> {
    let mut members = Vec::new();
    for img in bpy(py)?.path("data.images")?.each()? {
        if img.i("users")? == 0 {
            continue;
        }
        if let Some(key) = image_key(py, &img)? {
            members.push((img.string("name")?, img.i("users")?, key));
        }
    }
    let images = bpy(py)?.path("data.images")?;
    let mut rename = HashMap::new();
    for (list, k) in groups_by_key(members, |_| None) {
        let mut g = to_group(&list, k);
        for name in &g.merge {
            let img = images.get_item(name)?;
            g.bytes += image_mem(&img)?.bytes;
            rename.insert(name.clone(), g.keep.clone());
        }
        plan.images.push(g);
    }
    Ok(rename)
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
    "location",
    "location_absolute",
    "width",
    "height",
    "dimensions",
    "select",
    "show_options",
    "show_preview",
    "show_texture",
    "color",
    "color_tag",
    "use_custom_color",
    "parent",
    "label",
    "warning_propagation",
];

/// The render-relevant properties of a struct as "path=value" lines:
/// writable values, datablocks by (merged) name, nested structs to `depth`.
fn rna_lines(
    s: &Obj<'_>,
    prefix: &str,
    depth: u8,
    skip: &[&str],
    rename: &HashMap<String, String>,
    out: &mut Vec<String>,
) -> PyResult<()> {
    for prop in s.path("bl_rna.properties")?.each()? {
        let id = prop.string("identifier")?;
        if SKIP.contains(&id.as_str()) || skip.contains(&id.as_str()) {
            continue;
        }
        let kind = prop.string("type")?;
        if kind == "COLLECTION" {
            continue;
        }
        let Ok(v) = s.getattr(id.as_str()) else {
            continue;
        };
        if kind == "POINTER" {
            if is_id_pointer(&prop) {
                let name = if v.is_none() {
                    "-".to_string()
                } else {
                    let n = v.string("name_full")?;
                    rename.get(&n).cloned().unwrap_or(n)
                };
                out.push(format!("{prefix}{id}=@{name}"));
            } else if depth > 0 && !v.is_none() {
                rna_lines(&v, &format!("{prefix}{id}."), depth - 1, &[], rename, out)?;
            }
            continue;
        }
        if prop.b("is_readonly")? {
            continue;
        }
        out.push(format!("{prefix}{id}={}", py_to_json(&v)));
    }
    Ok(())
}

/// Everything about a material that decides how it renders, as one string:
/// its settings (renderer settings included) and its node tree.
fn material_signature(mat: &Obj<'_>, rename: &HashMap<String, String>) -> PyResult<String> {
    let mut out = Vec::new();
    rna_lines(mat, "", 2, &["node_tree"], rename, &mut out)?;
    if let Some(tree) = mat.opt("node_tree")? {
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
            rna_lines(node, &prefix, 1, &[], rename, &mut out)?;
            let inputs = node.g("inputs")?.each()?;
            let sockets = if inputs.is_empty() {
                node.g("outputs")?.each()?
            } else {
                inputs
            };
            // Every unlinked socket, available or not: availability is
            // refreshed lazily, so a fresh copy may differ from its original.
            for sock in sockets {
                if sock.b("is_linked").unwrap_or(false) {
                    continue;
                }
                if let Some(attr) = socket_value_attr(&sock) {
                    out.push(format!(
                        "{prefix}socket[{}]={}",
                        sock.string("identifier")?,
                        py_to_json(&sock.getattr(attr)?)
                    ));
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

/// "Wood.001" -> "Wood"; names without a numeric suffix stay as they are.
pub fn base_name(name: &str) -> &str {
    match name.rsplit_once('.') {
        Some((base, n)) if n.len() >= 3 && n.bytes().all(|b| b.is_ascii_digit()) => base,
        _ => name,
    }
}

fn plan_materials(
    py: Python<'_>,
    images: &HashMap<String, String>,
    plan: &mut Plan,
) -> PyResult<HashMap<String, String>> {
    let mats = bpy(py)?.path("data.materials")?;
    let mut by_base: BTreeMap<String, Vec<Obj<'_>>> = BTreeMap::new();
    for m in mats.each()? {
        if m.i("users")? == 0 || !local(&m)? {
            continue;
        }
        by_base
            .entry(base_name(&m.string("name")?).to_string())
            .or_default()
            .push(m);
    }
    let mut rename = HashMap::new();
    for (base, list) in by_base {
        if list.len() < 2 {
            continue;
        }
        let mut members = Vec::new();
        for m in &list {
            members.push((
                m.string("name")?,
                m.i("users")?,
                material_signature(m, images)?,
            ));
        }
        for (group, k) in groups_by_key(members, |l| {
            l.iter().any(|m| m.0 == base).then(|| base.clone())
        }) {
            let g = to_group(&group, k);
            for name in &g.merge {
                rename.insert(name.clone(), g.keep.clone());
            }
            plan.materials.push(g);
        }
    }
    Ok(rename)
}

fn plan_meshes(
    py: Python<'_>,
    materials: &HashMap<String, String>,
    plan: &mut Plan,
) -> PyResult<()> {
    let users = mesh_users(py)?;
    let mut members = Vec::new();
    let mut sizes: HashMap<String, (u64, u64)> = HashMap::new();
    for mesh in bpy(py)?.path("data.meshes")?.each()? {
        if mesh.i("users")? == 0 {
            continue;
        }
        let name = mesh.string("name_full")?;
        let objs = users.get(&name).map(|v| v.as_slice()).unwrap_or(&[]);
        if let Some(reason) = mesh_unmergeable(&mesh, objs)? {
            *plan.skipped.entry(format!("meshes: {reason}")).or_default() += 1;
            continue;
        }
        let print = mesh_print(&mesh)?;
        plan.mesh_hashes.insert(name.clone(), print.hash);
        let slots = slot_names(&mesh, materials)?;
        sizes.insert(name.clone(), (print.bytes, print.tris));
        members.push((
            name,
            mesh.i("users")?,
            format!("{:016x}|{}", print.hash, slots.join("\u{1f}")),
        ));
    }
    for (list, k) in groups_by_key(members, |_| None) {
        let mut g = to_group(&list, k);
        g.bytes = g.merge.iter().map(|n| sizes[n].0).sum();
        g.tris = sizes[&g.keep].1;
        plan.meshes.push(g);
    }
    Ok(())
}

/// What dedupe would merge, for the chosen kinds.
pub fn plan(py: Python<'_>, kinds: &[&str]) -> PyResult<Plan> {
    let mut plan = Plan::default();
    let images = if kinds.contains(&"images") {
        plan_images(py, &mut plan)?
    } else {
        HashMap::new()
    };
    let materials = if kinds.contains(&"materials") {
        plan_materials(py, &images, &mut plan)?
    } else {
        HashMap::new()
    };
    if kinds.contains(&"meshes") {
        plan_meshes(py, &materials, &mut plan)?;
    }
    Ok(plan)
}

/// Points every user of the merged datablocks at the kept one, then removes
/// the merged ones.
fn merge(py: Python<'_>, collection: &str, groups: &[Group]) -> PyResult<usize> {
    let coll = bpy(py)?.path("data")?.g(collection)?;
    let mut doomed = Vec::new();
    for g in groups {
        let keep = coll.get_item(&g.keep)?;
        for name in &g.merge {
            let old = coll.get_item(name)?;
            old.call_method1("user_remap", (&keep,))?;
            old.setattr("use_fake_user", false)?;
            doomed.push(old);
        }
    }
    let n = doomed.len();
    if n > 0 {
        bpy(py)?
            .path("data")?
            .call_method1("batch_remove", (doomed,))?;
    }
    Ok(n)
}

fn section(out: &mut String, title: &str, groups: &[Group], with_bytes: bool) {
    if groups.is_empty() {
        return;
    }
    out.push_str(&format!("{title}:\n"));
    for g in groups.iter().take(50) {
        let names = if g.merge.len() > 8 {
            format!(
                "{}, ... ({} in all)",
                g.merge[..8].join(", "),
                g.merge.len()
            )
        } else {
            g.merge.join(", ")
        };
        out.push_str(&format!(
            "  {} <- {names} ({} users{})\n",
            g.keep,
            g.users,
            if with_bytes {
                format!(", {}", human_bytes(g.bytes))
            } else {
                String::new()
            }
        ));
    }
    if groups.len() > 50 {
        out.push_str(&format!("  ... {} more group(s)\n", groups.len() - 50));
    }
}

pub fn run(py: Python<'_>, a: &FileArgs) -> OpResult {
    let mut kinds: Vec<&str> = Vec::new();
    for k in &a.kinds {
        let k = k.trim().to_lowercase();
        let Some(known) = KINDS.iter().find(|x| **x == k) else {
            return Err(invalid(format!(
                "unknown dedupe kind '{k}' ({})",
                KINDS.join(", ")
            )));
        };
        kinds.push(known);
    }
    if kinds.is_empty() {
        kinds = KINDS.to_vec();
    }
    if !a.dry_run {
        // Edit-mode changes must be in the meshes before they are compared.
        object_mode(py)?;
    }
    let plan = plan(py, &kinds)?;
    let count = |g: &[Group]| g.iter().map(|g| g.merge.len()).sum::<usize>();
    let merged = (
        count(&plan.meshes),
        count(&plan.images),
        count(&plan.materials),
    );
    if !a.dry_run {
        // Images, then materials, then meshes: the order the plan assumed.
        merge(py, "images", &plan.images)?;
        merge(py, "materials", &plan.materials)?;
        merge(py, "meshes", &plan.meshes)?;
    }
    let bytes = plan.bytes();
    let verb = if a.dry_run { "would merge" } else { "merged" };
    let mut out = format!(
        "Dedupe{}: {verb} {} mesh(es) into {}, {} image(s) into {}, {} material(s) into {}; about {} {}.\n",
        if a.dry_run { " (dry run)" } else { "" },
        merged.0,
        plan.meshes.len(),
        merged.1,
        plan.images.len(),
        merged.2,
        plan.materials.len(),
        human_bytes(bytes),
        if a.dry_run { "to save" } else { "saved" },
    );
    section(&mut out, "images", &plan.images, true);
    section(&mut out, "materials", &plan.materials, false);
    section(&mut out, "meshes", &plan.meshes, true);
    if !plan.skipped.is_empty() {
        let parts: Vec<String> = plan
            .skipped
            .iter()
            .map(|(why, n)| format!("{n} {why}"))
            .collect();
        out.push_str(&format!("left alone: {}\n", parts.join("; ")));
    }
    if merged == (0, 0, 0) {
        out.push_str("Nothing to merge: no identical datablocks found.\n");
    } else if a.dry_run {
        out.push_str("Run again without dry_run to merge (one undo step).\n");
    }
    let groups = |g: &[Group]| Value::Array(g.iter().map(Group::json).collect());
    Ok(Reply {
        text: out,
        data: Some(json!({
            "dry_run": a.dry_run,
            "kinds": kinds,
            "merged": {"meshes": merged.0, "images": merged.1, "materials": merged.2},
            "bytes_saved": bytes,
            "mb_saved": megabytes(bytes),
            "meshes": groups(&plan.meshes),
            "images": groups(&plan.images),
            "materials": groups(&plan.materials),
            "skipped": plan.skipped,
        })),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::{base_name, keeper};

    #[test]
    fn numbered_copies_share_a_base_name() {
        assert_eq!(base_name("Wood.001"), "Wood");
        assert_eq!(base_name("Wood.0123"), "Wood");
        assert_eq!(base_name("Wood"), "Wood");
        assert_eq!(base_name("Wood.01"), "Wood.01");
        assert_eq!(base_name("v1.2.003"), "v1.2");
        assert_eq!(base_name("Wood.00a"), "Wood.00a");
    }

    #[test]
    fn keeper_prefers_the_named_then_the_most_used_then_the_shortest() {
        let m = |v: &[(&str, i64)]| -> Vec<(String, i64)> {
            v.iter().map(|(n, u)| (n.to_string(), *u)).collect()
        };
        let list = m(&[("Chair.001", 1), ("Chair", 1), ("Chair.002", 3)]);
        assert_eq!(keeper(&list, Some("Chair")), 1);
        assert_eq!(keeper(&list, None), 2);
        let tie = m(&[("B.001", 2), ("A.001", 2), ("Seat", 2)]);
        assert_eq!(keeper(&tie, None), 2);
        let same_len = m(&[("B.001", 1), ("A.001", 1)]);
        assert_eq!(keeper(&same_len, None), 1);
    }
}
