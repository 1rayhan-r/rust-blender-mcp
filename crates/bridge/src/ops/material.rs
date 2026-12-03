//! Principled materials from plain values and texture files, without
//! touching nodes by hand.

use crate::error::{OpResult, invalid};
use crate::lookup;
use crate::ops::nodes;
use crate::ops::util::assign_material;
use crate::px::{Obj, Px, bpy, num};
use crate::rna::floats;
use bmcp_proto::{MaterialAction, MaterialArgs, NodeSpec, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};

/// channel, node id, Principled input, holds data rather than colour.
const CHANNELS: &[(&str, &str, &str, bool)] = &[
    ("base_color", "Base Color Texture", "Base Color", false),
    ("roughness", "Roughness Texture", "Roughness", true),
    ("metallic", "Metallic Texture", "Metallic", true),
    ("normal", "Normal Texture", "Normal", true),
    ("emission", "Emission Texture", "Emission Color", false),
    ("alpha", "Alpha Texture", "Alpha", true),
];

pub(crate) fn find_node<'py>(tree: &Obj<'py>, idname: &str) -> PyResult<Option<Obj<'py>>> {
    for n in tree.g("nodes")?.each()? {
        if n.string("bl_idname")? == idname {
            return Ok(Some(n));
        }
    }
    Ok(None)
}

fn color(v: &[f64], what: &str) -> Result<Vec<f64>, crate::error::OpErr> {
    match v.len() {
        3 => Ok(vec![v[0], v[1], v[2], 1.0]),
        4 => Ok(v.to_vec()),
        n => Err(invalid(format!(
            "{what} needs [r, g, b] or [r, g, b, a], got {n} numbers"
        ))),
    }
}

fn set(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    let name = a
        .name
        .as_deref()
        .ok_or_else(|| invalid("set needs the material name"))?;
    let data = bpy(py)?.g("data")?;
    // Resolve the objects first so a typo creates nothing.
    let objects = if a.objects.is_empty() {
        Vec::new()
    } else {
        lookup::objects(py, &a.objects)?
    };
    for (channel, value) in &a.textures {
        if !CHANNELS.iter().any(|(c, ..)| c == channel) {
            return Err(invalid(format!(
                "unknown texture channel '{channel}' (base_color, roughness, metallic, normal, emission, alpha)"
            )));
        }
        if !value.is_string() {
            return Err(invalid(format!(
                "textures.{channel} must be an image file path or image name"
            )));
        }
    }
    let existed = !data.g("materials")?.call_method1("get", (name,))?.is_none();
    let (tree, label) = nodes::resolve(py, &format!("material:{name}"), true, "ShaderNodeTree")?;
    let mut node_list: Vec<Value> = Vec::new();
    let mut links: Vec<Value> = Vec::new();
    let mut bsdf_def = Map::new();
    let (bsdf, fresh) = match find_node(&tree, "ShaderNodeBsdfPrincipled")? {
        Some(n) => (n.string("name")?, false),
        None => {
            if existed && tree.g("nodes")?.len()? > 1 {
                return Err(invalid(format!(
                    "material '{name}' has a custom node setup without a Principled BSDF; edit it with the nodes tool"
                )));
            }
            bsdf_def.insert("type".into(), json!("ShaderNodeBsdfPrincipled"));
            let out = match find_node(&tree, "ShaderNodeOutputMaterial")? {
                Some(n) => n.string("name")?,
                None => {
                    node_list
                        .push(json!({"id": "Material Output", "type": "ShaderNodeOutputMaterial"}));
                    "Material Output".into()
                }
            };
            links.push(json!(["Principled BSDF", "BSDF", out, "Surface"]));
            ("Principled BSDF".to_string(), true)
        }
    };
    let mut inputs = Map::new();
    let mut said: Vec<String> = Vec::new();
    let base = match &a.base_color {
        Some(c) => Some(color(c, "base_color")?),
        None => None,
    };
    if let Some(c) = &base {
        inputs.insert("Base Color".into(), json!(c));
        said.push(format!(
            "base colour ({}, {}, {})",
            num(c[0]),
            num(c[1]),
            num(c[2])
        ));
    }
    for (label, key, v) in [
        ("metallic", "Metallic", a.metallic),
        ("roughness", "Roughness", a.roughness),
        ("alpha", "Alpha", a.alpha),
        ("transmission", "Transmission Weight", a.transmission),
        ("ior", "IOR", a.ior),
        (
            "emission strength",
            "Emission Strength",
            a.emission_strength,
        ),
    ] {
        if let Some(v) = v {
            inputs.insert(key.into(), json!(v));
            said.push(format!("{label} {}", num(v)));
        }
    }
    if let Some(e) = &a.emission {
        let c = color(e, "emission")?;
        inputs.insert("Emission Color".into(), json!(c));
        said.push(format!(
            "emission ({}, {}, {})",
            num(c[0]),
            num(c[1]),
            num(c[2])
        ));
    }
    // An emission colour does nothing at the default strength of zero.
    if (a.emission.is_some() || a.textures.contains_key("emission"))
        && a.emission_strength.is_none()
    {
        let current = if fresh {
            0.0
        } else {
            tree.g("nodes")?
                .get_item(bsdf.as_str())
                .and_then(|n| {
                    n.g("inputs")?
                        .get_item("Emission Strength")?
                        .f("default_value")
                })
                .unwrap_or(0.0)
        };
        if current == 0.0 {
            inputs.insert("Emission Strength".into(), json!(1.0));
        }
    }
    let mut data_nodes = Vec::new();
    if !a.textures.is_empty() {
        node_list.push(json!({"id": "Texture Coordinate", "type": "ShaderNodeTexCoord"}));
        node_list.push(json!({"id": "Mapping", "type": "ShaderNodeMapping"}));
        links.push(json!(["Texture Coordinate", "UV", "Mapping", "Vector"]));
    }
    for (channel, id, input, is_data) in CHANNELS {
        let Some(image) = a.textures.get(*channel) else {
            continue;
        };
        node_list.push(json!({"id": id, "type": "ShaderNodeTexImage", "props": {"image": image}}));
        links.push(json!(["Mapping", "Vector", id, "Vector"]));
        if *channel == "normal" {
            node_list.push(json!({"id": "Normal Map", "type": "ShaderNodeNormalMap"}));
            links.push(json!([id, "Color", "Normal Map", "Color"]));
            links.push(json!(["Normal Map", "Normal", bsdf, "Normal"]));
        } else {
            links.push(json!([id, "Color", bsdf, input]));
        }
        if *is_data {
            data_nodes.push(*id);
        }
        said.push(format!("{channel} texture"));
    }
    bsdf_def.insert("id".into(), json!(bsdf));
    bsdf_def.insert("inputs".into(), Value::Object(inputs));
    node_list.insert(0, Value::Object(bsdf_def));
    let spec: NodeSpec = serde_json::from_value(json!({"nodes": node_list, "links": links}))
        .expect("material spec is valid");
    nodes::apply(py, &tree, &label, &spec, false)?;
    let tree_nodes = tree.g("nodes")?;
    for id in data_nodes {
        if let Ok(image) = tree_nodes.get_item(id).and_then(|n| n.g("image")) {
            let _ = image
                .path("colorspace_settings")
                .and_then(|c| c.setattr("name", "Non-Color"));
        }
    }
    let material = lookup::by_name(&data.g("materials")?, "material", name)?;
    // Solid-mode viewports and the look tool show these, not the nodes.
    if let Some(c) = &base {
        let _ = material.setattr("diffuse_color", c.clone());
    }
    if let Some(v) = a.metallic {
        let _ = material.setattr("metallic", v);
    }
    if let Some(v) = a.roughness {
        let _ = material.setattr("roughness", v);
    }
    for o in &objects {
        assign_material(o, &material, a.slot)?;
    }
    let mut text = format!(
        "Material {} {}",
        material.string("name")?,
        if existed { "updated" } else { "created" }
    );
    if !said.is_empty() {
        text.push_str(&format!(": {}", said.join(", ")));
    }
    text.push('.');
    if !objects.is_empty() {
        text.push_str(&format!(" Assigned to {} object(s).", objects.len()));
    }
    if !a.textures.is_empty() {
        text.push_str(" Textures need UVs on the object; scale the tiling with the Mapping node.");
    }
    Ok(Reply::text(text))
}

fn list(py: Python<'_>) -> OpResult {
    let data = bpy(py)?.g("data")?;
    let mut users: std::collections::HashMap<String, Vec<String>> = Default::default();
    for o in data.g("objects")?.each()? {
        for slot in o.g("material_slots")?.each()? {
            if let Some(m) = slot.opt("material")? {
                let list = users.entry(m.string("name")?).or_default();
                let name = o.string("name")?;
                if !list.contains(&name) {
                    list.push(name);
                }
            }
        }
    }
    let all = data.g("materials")?.each()?;
    if all.is_empty() {
        return Ok(Reply::text("No materials."));
    }
    let mut lines = Vec::new();
    for m in all.iter().take(200) {
        let name = m.string("name")?;
        let mut parts = Vec::new();
        let bsdf = match m.opt("node_tree")? {
            Some(tree) => find_node(&tree, "ShaderNodeBsdfPrincipled")?,
            None => None,
        };
        match bsdf {
            Some(node) => {
                let inputs = node.g("inputs")?;
                for (label, key) in [
                    ("base", "Base Color"),
                    ("metallic", "Metallic"),
                    ("roughness", "Roughness"),
                    ("alpha", "Alpha"),
                    ("emission", "Emission Strength"),
                ] {
                    let Ok(sock) = inputs.get_item(key) else {
                        continue;
                    };
                    if sock.b("is_linked")? {
                        parts.push(format!("{label} <linked>"));
                        continue;
                    }
                    let v = sock.g("default_value")?;
                    match floats(&v) {
                        Some(c) => parts.push(format!(
                            "{label} ({}, {}, {})",
                            num(c[0]),
                            num(c[1]),
                            num(c[2])
                        )),
                        None => {
                            let f: f64 = v.extract().unwrap_or(0.0);
                            let default = matches!(
                                (key, f),
                                ("Alpha", 1.0) | ("Emission Strength", 0.0) | ("Metallic", 0.0)
                            );
                            if !default {
                                parts.push(format!("{label} {}", num(f)));
                            }
                        }
                    }
                }
            }
            None => parts.push("custom nodes".into()),
        }
        let on = users
            .get(&name)
            .map(|u| {
                let shown: Vec<&str> = u.iter().take(8).map(|s| s.as_str()).collect();
                format!(
                    "on {}{}",
                    shown.join(", "),
                    if u.len() > 8 {
                        format!(" and {} more", u.len() - 8)
                    } else {
                        String::new()
                    }
                )
            })
            .unwrap_or_else(|| "unused".into());
        lines.push(format!("{name} | {} | {on}", parts.join(", ")));
    }
    if all.len() > 200 {
        lines.push(format!("... {} more", all.len() - 200));
    }
    Ok(Reply::text(lines.join("\n")))
}

pub fn run(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    match a.action {
        MaterialAction::Set => set(py, a),
        MaterialAction::List => list(py),
        MaterialAction::Assign => {
            let name = a
                .name
                .as_deref()
                .ok_or_else(|| invalid("assign needs the material name"))?;
            let material = lookup::by_name(&bpy(py)?.path("data.materials")?, "material", name)?;
            let objects = lookup::objects(py, &a.objects)?;
            for o in &objects {
                assign_material(o, &material, a.slot)?;
            }
            Ok(Reply::text(format!(
                "Assigned {name} to {} object(s){}.",
                objects.len(),
                a.slot.map(|s| format!(" in slot {s}")).unwrap_or_default()
            )))
        }
    }
}
