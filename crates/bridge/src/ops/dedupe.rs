//! file action=dedupe: identical datablocks merged into one shared
//! datablock. Images first (same file or same packed bytes, same colour
//! space), then numbered copies of materials whose settings and node trees
//! match, then meshes identical element for element (after the material
//! merge). Only what is proven identical is merged: meshes are compared byte
//! for byte before anything is removed, materials by their whole node tree,
//! and everything that cannot be compared safely is left alone and reported.
//! The plan is the same for dry_run and for real; measure check profile=heavy
//! reuses it.

use crate::error::{OpResult, invalid};
use crate::ops::identity::{
    ImageKey, image_key, local, material_signature, material_skip, mesh_print, mesh_skip,
    packed_data, vertex_parents,
};
use crate::ops::inventory::{check_cancel, image_mem, mesh_users, slot_names};
use crate::ops::util::object_mode;
use crate::px::{Obj, Px, bpy};
use bmcp_geom::{human_bytes, megabytes};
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
    /// Datablocks left alone, with the reason ("meshes: has shape keys").
    pub skipped: BTreeMap<String, usize>,
    /// Hash of every mesh that was compared, by name.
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

    fn skip(&mut self, kind: &str, why: &str) {
        *self.skipped.entry(format!("{kind}: {why}")).or_default() += 1;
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
) -> Vec<Vec<(String, i64)>> {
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
        list.swap(0, k);
        out.push(list);
    }
    out
}

/// A group whose first member is the one kept.
fn to_group(list: &[(String, i64)]) -> Group {
    Group {
        keep: list[0].0.clone(),
        merge: list[1..].iter().map(|m| m.0.clone()).collect(),
        users: list.iter().map(|m| m.1).sum(),
        bytes: 0,
        tris: 0,
    }
}

fn plan_images(py: Python<'_>, plan: &mut Plan) -> PyResult<HashMap<String, String>> {
    let images = bpy(py)?.path("data.images")?;
    let mut members = Vec::new();
    for img in images.each()? {
        if img.i("users")? == 0 {
            continue;
        }
        match image_key(py, &img)? {
            ImageKey::Key(key) => members.push((img.string("name")?, img.i("users")?, key)),
            ImageKey::Skip(why) => plan.skip("images", why),
            ImageKey::Ignore => {}
        }
    }
    let mut rename = HashMap::new();
    for list in groups_by_key(members, |_| None) {
        // Packed pictures are compared byte for byte; files by their path.
        let keep_bytes = packed_data(&images.get_item(&list[0].0)?)?;
        let mut confirmed = vec![list[0].clone()];
        for m in &list[1..] {
            if packed_data(&images.get_item(&m.0)?)? == keep_bytes {
                confirmed.push(m.clone());
            } else {
                plan.skip("images", "matched by fingerprint but their data differs");
            }
        }
        if confirmed.len() < 2 {
            continue;
        }
        let mut g = to_group(&confirmed);
        for name in &g.merge {
            g.bytes += image_mem(&images.get_item(name)?)?.bytes;
            rename.insert(name.clone(), g.keep.clone());
        }
        plan.images.push(g);
    }
    Ok(rename)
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
            if let Some(why) = material_skip(m)? {
                plan.skip("materials", why);
                continue;
            }
            members.push((
                m.string("name")?,
                m.i("users")?,
                material_signature(m, images)?,
            ));
        }
        // The keys are the whole signatures: equal keys are equal materials.
        for group in groups_by_key(members, |l| {
            l.iter().any(|m| m.0 == base).then(|| base.clone())
        }) {
            let g = to_group(&group);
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
    let data = bpy(py)?.g("data")?;
    let meshes = data.g("meshes")?;
    let users = mesh_users(py)?;
    let parents = vertex_parents(&data.g("objects")?.each()?)?;
    let mut members = Vec::new();
    let mut sizes: HashMap<String, (u64, u64)> = HashMap::new();
    for (step, mesh) in meshes.each()?.into_iter().enumerate() {
        check_cancel(step, 64)?;
        if mesh.i("users")? == 0 {
            continue;
        }
        let name = mesh.string("name_full")?;
        let objs = users.get(&name).map(|v| v.as_slice()).unwrap_or(&[]);
        if let Some(why) = mesh_skip(&mesh, objs, &parents)? {
            plan.skip("meshes", &why);
            continue;
        }
        let print = match mesh_print(&mesh)? {
            Ok(p) => p,
            Err(why) => {
                plan.skip("meshes", &why);
                continue;
            }
        };
        plan.mesh_hashes.insert(name.clone(), print.hash());
        let slots = slot_names(&mesh, materials)?;
        sizes.insert(name.clone(), (print.bytes, print.tris));
        members.push((
            name,
            mesh.i("users")?,
            format!("{:016x}|{}", print.hash(), slots.join("\u{1f}")),
        ));
    }
    for list in groups_by_key(members, |_| None) {
        // The hash only brought candidates together: read both meshes again
        // and compare them byte for byte before anything is merged.
        let Ok(keep) = meshes.get_item(&list[0].0) else {
            continue;
        };
        let Ok(keep_print) = mesh_print(&keep)? else {
            continue;
        };
        let keep_slots = slot_names(&keep, materials)?;
        let mut confirmed = vec![list[0].clone()];
        for m in &list[1..] {
            let other = meshes.get_item(&m.0)?;
            let same = match mesh_print(&other)? {
                Ok(p) => {
                    p.identity.difference(&keep_print.identity).is_none()
                        && slot_names(&other, materials)? == keep_slots
                }
                Err(_) => false,
            };
            if same {
                confirmed.push(m.clone());
            } else {
                plan.skip("meshes", "matched by fingerprint but their data differs");
            }
        }
        if confirmed.len() < 2 {
            continue;
        }
        let mut g = to_group(&confirmed);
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
/// the merged ones. The kept one gets a fake user if any of them had one.
fn merge(py: Python<'_>, collection: &str, groups: &[Group]) -> PyResult<usize> {
    let coll = bpy(py)?.path("data")?.g(collection)?;
    let mut doomed = Vec::new();
    for g in groups {
        let keep = coll.get_item(&g.keep)?;
        for name in &g.merge {
            let old = coll.get_item(name)?;
            if old.b("use_fake_user")? {
                keep.setattr("use_fake_user", true)?;
            }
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
    let mode: String = bpy(py)?.path("context.mode")?.extract()?;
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
    if a.dry_run && mode != "OBJECT" {
        out.push_str("Mesh edits not yet written to the meshes are not compared; a real run leaves edit mode first.\n");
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
    use super::{base_name, groups_by_key, keeper, to_group};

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

    #[test]
    fn groups_keep_the_kept_member_first_and_drop_singles() {
        let m = |n: &str, u: i64, k: &str| (n.to_string(), u, k.to_string());
        let groups = groups_by_key(
            vec![
                m("A.001", 1, "x"),
                m("A", 3, "x"),
                m("B", 1, "y"),
                m("A.002", 2, "x"),
            ],
            |_| None,
        );
        assert_eq!(groups.len(), 1, "B has no twin");
        let g = to_group(&groups[0]);
        assert_eq!(g.keep, "A");
        let mut merged = g.merge.clone();
        merged.sort();
        assert_eq!(merged, ["A.001", "A.002"]);
        assert_eq!(g.users, 6);
        // The preferred name wins over the user count.
        let groups = groups_by_key(vec![m("Chair", 1, "k"), m("Chair.001", 5, "k")], |_| {
            Some("Chair".into())
        });
        assert_eq!(to_group(&groups[0]).keep, "Chair");
    }
}
