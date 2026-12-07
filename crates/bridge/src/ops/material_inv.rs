//! Material inventory: the paged list with per-input detail, the repair of
//! imported materials and the JSON manifest for a rebuild elsewhere.

use crate::error::{OpErr, OpResult, invalid};
use crate::lookup;
use crate::ops::material::{find_node, image_info};
use crate::px::{Obj, Px, bpy, num};
use crate::rna::floats;
use bmcp_geom::{Feed, Fix, ImageUse, MapRole, map_role, repair_plan};
use bmcp_proto::{MaterialArgs, Reply};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};

/// Principled inputs shown by list detail and written by the manifest,
/// besides every other input that a link drives.
const MAIN_INPUTS: &[&str] = &[
    "Base Color",
    "Metallic",
    "Roughness",
    "IOR",
    "Alpha",
    "Normal",
    "Specular IOR Level",
    "Transmission Weight",
    "Coat Weight",
    "Sheen Weight",
    "Subsurface Weight",
    "Emission Color",
    "Emission Strength",
];

/// Object names using each material, in scene order.
fn users(py: Python<'_>) -> PyResult<HashMap<String, Vec<String>>> {
    let mut users: HashMap<String, Vec<String>> = HashMap::new();
    for o in bpy(py)?.path("data.objects")?.each()? {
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
    Ok(users)
}

/// The materials a call works on: those on `objects` (when given), whose
/// name matches `name` (a name or glob, when given), else all of them.
fn scope<'py>(py: Python<'py>, a: &MaterialArgs) -> Result<Vec<Obj<'py>>, OpErr> {
    let all = bpy(py)?.path("data.materials")?.each()?;
    let mut picked: Vec<Obj<'py>> = if a.objects.is_empty() {
        all.clone()
    } else {
        let mut out: Vec<Obj<'py>> = Vec::new();
        for o in lookup::objects(py, &a.objects)? {
            for slot in o.g("material_slots")?.each()? {
                if let Some(m) = slot.opt("material")?
                    && !out.iter().any(|x| x.is(&m))
                {
                    out.push(m);
                }
            }
        }
        out
    };
    if let Some(pattern) = a.name.as_deref().filter(|n| !n.is_empty()) {
        let matches = |m: &Obj<'_>| {
            m.string("name")
                .is_ok_and(|n| n == pattern || lookup::glob(pattern, &n))
        };
        if !all.iter().any(matches) {
            let names: Vec<String> = all
                .iter()
                .take(30)
                .filter_map(|m| m.string("name").ok())
                .collect();
            return Err(invalid(format!(
                "no material matches '{pattern}'. Materials: {}",
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(", ")
                }
            )));
        }
        picked.retain(matches);
    }
    Ok(picked)
}

/// The Principled BSDF that reaches the active output, else the first one.
fn principled<'py>(tree: &Obj<'py>) -> PyResult<Option<Obj<'py>>> {
    for n in tree.g("nodes")?.each()? {
        if n.string("bl_idname")? == "ShaderNodeOutputMaterial" && n.b("is_active_output")? {
            let surface = n.g("inputs")?.get_item("Surface")?;
            if let Some(l) = surface.g("links")?.each()?.first() {
                let from = l.g("from_node")?;
                if from.string("bl_idname")? == "ShaderNodeBsdfPrincipled" {
                    return Ok(Some(from));
                }
            }
        }
    }
    find_node(tree, "ShaderNodeBsdfPrincipled")
}

/// Short type of a node for reports: "NormalMap" for ShaderNodeNormalMap.
fn short(node: &Obj<'_>) -> String {
    let id = node.string("bl_idname").unwrap_or_default();
    id.strip_prefix("ShaderNode").unwrap_or(&id).to_string()
}

fn is_shader(idname: &str) -> bool {
    idname.starts_with("ShaderNodeBsdf")
        || matches!(
            idname,
            "ShaderNodeEmission"
                | "ShaderNodeBackground"
                | "ShaderNodeSubsurfaceScattering"
                | "ShaderNodeEeveeSpecular"
                | "ShaderNodeVolumePrincipled"
                | "ShaderNodeDisplacement"
                | "ShaderNodeVectorDisplacement"
                | "ShaderNodeOutputMaterial"
        )
}

/// The node behind a linked input, the nodes passed on the way and the
/// image texture node reached (first linked input at every step).
fn upstream<'py>(sock: &Obj<'py>) -> PyResult<(Option<String>, Vec<String>, Option<Obj<'py>>)> {
    let mut via = Vec::new();
    let mut first = None;
    let mut cur = sock.clone();
    for _ in 0..8 {
        let Some(link) = cur.g("links")?.each()?.into_iter().next() else {
            break;
        };
        let node = link.g("from_node")?;
        if first.is_none() {
            first = Some(node.string("name")?);
        }
        if node.string("bl_idname")? == "ShaderNodeTexImage" {
            return Ok((first, via, Some(node)));
        }
        via.push(short(&node));
        let Some(next) = node
            .g("inputs")?
            .each()?
            .into_iter()
            .find(|i| i.b("is_linked").unwrap_or(false))
        else {
            break;
        };
        cur = next;
    }
    Ok((first, via, None))
}

/// Where an image texture node ends up: the shader input it drives, that
/// shader's name and the nodes in between (first link at every step).
fn downstream(node: &Obj<'_>) -> PyResult<Option<(String, String, Vec<String>)>> {
    let outs = node.g("outputs")?;
    let mut sock = outs.get_item("Color")?;
    if !sock.b("is_linked")? {
        sock = outs.get_item("Alpha")?;
    }
    let mut via = Vec::new();
    for _ in 0..8 {
        let Some(link) = sock.g("links")?.each()?.into_iter().next() else {
            return Ok(None);
        };
        let to = link.g("to_node")?;
        if is_shader(&to.string("bl_idname")?) {
            return Ok(Some((
                link.path("to_socket.name")?.extract()?,
                to.string("name")?,
                via,
            )));
        }
        via.push(short(&to));
        let Some(next) = to
            .g("outputs")?
            .each()?
            .into_iter()
            .find(|o| o.b("is_linked").unwrap_or(false))
        else {
            return Ok(None);
        };
        sock = next;
    }
    Ok(None)
}

/// A socket's stored value as JSON: numbers, colours and vectors.
fn socket_value(sock: &Obj<'_>) -> Value {
    let Ok(v) = sock.g("default_value") else {
        return Value::Null;
    };
    if let Some(list) = floats(&v) {
        return json!(list.iter().map(|x| r6(*x)).collect::<Vec<_>>());
    }
    if let Ok(b) = v.extract::<bool>() {
        return json!(b);
    }
    v.extract::<f64>()
        .map(|f| json!(r6(f)))
        .unwrap_or(Value::Null)
}

fn r6(v: f64) -> f64 {
    (v * 1e6).round() / 1e6
}

/// What the material emits: from the Principled BSDF or an Emission shader
/// that has strength (or a link on it) and a colour that is not black.
fn emission(tree: &Obj<'_>, bsdf: Option<&Obj<'_>>) -> PyResult<Option<Value>> {
    let probe = |node: &Obj<'_>, color: &str, strength: &str| -> PyResult<Option<Value>> {
        let inputs = node.g("inputs")?;
        let (Ok(c), Ok(s)) = (inputs.get_item(color), inputs.get_item(strength)) else {
            return Ok(None);
        };
        let (cl, sl) = (c.b("is_linked")?, s.b("is_linked")?);
        let rgb = floats(&c.g("default_value")?).unwrap_or_default();
        let lit = rgb.iter().take(3).any(|v| *v > 0.0);
        let value: f64 = s.f("default_value").unwrap_or(0.0);
        if (sl || value > 0.0) && (cl || lit) {
            return Ok(Some(json!({
                "node": node.string("name")?,
                "color": if cl { Value::Null } else { json!(rgb.iter().take(3).map(|v| r6(*v)).collect::<Vec<_>>()) },
                "color_linked": cl,
                "strength": if sl { Value::Null } else { json!(r6(value)) },
                "strength_linked": sl,
            })));
        }
        Ok(None)
    };
    if let Some(b) = bsdf
        && let Some(v) = probe(b, "Emission Color", "Emission Strength")?
    {
        return Ok(Some(v));
    }
    for n in tree.g("nodes")?.each()? {
        if n.string("bl_idname")? == "ShaderNodeEmission"
            && n.g("outputs")?.get_item("Emission")?.b("is_linked")?
            && let Some(v) = probe(&n, "Color", "Strength")?
        {
            return Ok(Some(v));
        }
    }
    Ok(None)
}

/// One Principled input for list detail.
fn input_detail(py: Python<'_>, sock: &Obj<'_>) -> PyResult<Value> {
    let mut out = Map::new();
    out.insert("input".into(), json!(sock.string("name")?));
    let linked = sock.b("is_linked")?;
    out.insert(
        "value".into(),
        if sock.string("type")? == "VECTOR" && sock.string("name")? == "Normal" {
            Value::Null
        } else {
            socket_value(sock)
        },
    );
    out.insert("linked".into(), json!(linked));
    if linked {
        let (from, via, image) = upstream(sock)?;
        out.insert("linked_from".into(), json!(from));
        if !via.is_empty() {
            out.insert("via".into(), json!(via));
        }
        if let Some(node) = image
            && let Some(img) = node.opt("image")?
        {
            let info = image_info(py, &img)?;
            out.insert("image".into(), info["name"].clone());
            out.insert("path".into(), info["abspath"].clone());
            out.insert("colorspace".into(), info["colorspace"].clone());
            out.insert("missing".into(), info["missing"].clone());
            if let Some(u) = info.get("udim") {
                out.insert("udim".into(), u.clone());
            }
        }
    }
    Ok(Value::Object(out))
}

/// The one-line summary list has always shown for a material.
fn summary(bsdf: Option<&Obj<'_>>) -> PyResult<Vec<String>> {
    let mut parts = Vec::new();
    let Some(node) = bsdf else {
        parts.push("custom nodes".into());
        return Ok(parts);
    };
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
    Ok(parts)
}

fn tree_of<'py>(m: &Obj<'py>) -> PyResult<Option<Obj<'py>>> {
    m.opt("node_tree")
}

/// action=list: the materials in scope, paged, with optional per-input
/// detail and an emissive-only filter.
pub fn list(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    let users = users(py)?;
    let mut picked = Vec::new();
    for m in scope(py, a)? {
        let tree = tree_of(&m)?;
        let bsdf = match &tree {
            Some(t) => principled(t)?,
            None => None,
        };
        let emits = match &tree {
            Some(t) => emission(t, bsdf.as_ref())?,
            None => None,
        };
        if a.emissive && emits.is_none() {
            continue;
        }
        picked.push((m, tree, bsdf, emits));
    }
    let total = picked.len();
    if total == 0 {
        let what = if a.emissive {
            "No emissive materials"
        } else {
            "No materials"
        };
        return Ok(Reply {
            text: format!("{what}."),
            data: Some(json!({"materials": [], "total": 0, "offset": 0})),
            blobs: Vec::new(),
        });
    }
    let offset = a.offset.unwrap_or(0);
    let limit = a.limit.unwrap_or(200).clamp(1, 1000);
    if offset >= total {
        return Err(invalid(format!(
            "offset {offset} is past the end: {total} material(s) match (offsets 0-{})",
            total - 1
        )));
    }
    let end = (offset + limit).min(total);
    let mut lines = Vec::new();
    let mut entries = Vec::new();
    for (m, tree, bsdf, emits) in &picked[offset..end] {
        let name = m.string("name")?;
        let mut parts = summary(bsdf.as_ref())?;
        if let Some(e) = emits {
            parts.push(match (&e["color"], &e["strength"]) {
                (Value::Array(c), Value::Number(s)) if c.len() >= 3 => format!(
                    "emits ({}, {}, {}) x {}",
                    num(c[0].as_f64().unwrap_or(0.0)),
                    num(c[1].as_f64().unwrap_or(0.0)),
                    num(c[2].as_f64().unwrap_or(0.0)),
                    num(s.as_f64().unwrap_or(0.0))
                ),
                _ => "emits (texture-driven)".into(),
            });
        }
        let u = users.get(&name).cloned().unwrap_or_default();
        let on = if u.is_empty() {
            "unused".to_string()
        } else {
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
        };
        lines.push(format!("{name} | {} | {on}", parts.join(", ")));
        let mut entry = Map::new();
        entry.insert("name".into(), json!(name));
        entry.insert("users".into(), json!(u.iter().take(50).collect::<Vec<_>>()));
        entry.insert("user_count".into(), json!(u.len()));
        entry.insert(
            "shader".into(),
            json!(match (bsdf, tree) {
                (Some(_), _) => "principled",
                (None, Some(_)) => "custom",
                (None, None) => "none",
            }),
        );
        if let Some(e) = emits {
            entry.insert("emission".into(), e.clone());
        }
        if a.detail {
            let mut inputs = Vec::new();
            if let Some(b) = bsdf {
                for sock in b.g("inputs")?.each()? {
                    let n = sock.string("name")?;
                    if MAIN_INPUTS.contains(&n.as_str()) || sock.b("is_linked")? {
                        let d = input_detail(py, &sock)?;
                        if d["linked"] == true {
                            let mut l =
                                format!("  {n} <- {}", d["linked_from"].as_str().unwrap_or("?"));
                            if let Some(img) = d["image"].as_str() {
                                l.push_str(&format!(
                                    " <- {img} ({}{})",
                                    d["colorspace"].as_str().unwrap_or_default(),
                                    if d["missing"] == true {
                                        ", MISSING"
                                    } else {
                                        ""
                                    }
                                ));
                            }
                            lines.push(l);
                        }
                        inputs.push(d);
                    }
                }
            } else if let Some(t) = tree {
                // Custom setups: every image and where it ends up.
                for n in t.g("nodes")?.each()? {
                    if n.string("bl_idname")? != "ShaderNodeTexImage" {
                        continue;
                    }
                    let Some(img) = n.opt("image")? else { continue };
                    let info = image_info(py, &img)?;
                    let target = downstream(&n)?;
                    inputs.push(json!({
                        "input": target.as_ref().map(|t| format!("{}: {}", t.1, t.0)),
                        "linked": true,
                        "linked_from": n.string("name")?,
                        "via": target.map(|t| t.2).unwrap_or_default(),
                        "image": info["name"],
                        "path": info["abspath"],
                        "colorspace": info["colorspace"],
                        "missing": info["missing"],
                    }));
                }
            }
            entry.insert("inputs".into(), json!(inputs));
        }
        entries.push(Value::Object(entry));
    }
    let mut text = format!(
        "{} material(s){}",
        total,
        if a.emissive { " that emit light" } else { "" }
    );
    if offset > 0 || end < total {
        text.push_str(&format!(", showing {}-{}", offset + 1, end));
    }
    text.push_str(":\n");
    text.push_str(&lines.join("\n"));
    let mut data = json!({"materials": entries, "total": total, "offset": offset, "limit": limit});
    if end < total {
        data["next_offset"] = json!(end);
        text.push_str(&format!("\n... more: offset={end}"));
    }
    Ok(Reply {
        text,
        data: Some(data),
        blobs: Vec::new(),
    })
}

/// What one link from an image's Color output feeds, for the repair rules.
fn feed_of(link: &Obj<'_>) -> PyResult<Feed> {
    let to = link.g("to_node")?;
    let id = to.string("bl_idname")?;
    let sock = link.g("to_socket")?;
    let name = sock.string("name")?;
    Ok(match (id.as_str(), name.as_str()) {
        ("ShaderNodeNormalMap", "Color") => Feed::NormalMap,
        ("ShaderNodeBump", "Height") => Feed::BumpHeight,
        ("ShaderNodeBsdfPrincipled", "Roughness") => Feed::Roughness,
        ("ShaderNodeBsdfPrincipled", "Alpha") => Feed::Alpha,
        (_, "Normal") if sock.string("type")? == "VECTOR" => Feed::Normal,
        (id, _) if is_shader(id) => {
            if sock.string("type")? == "RGBA" {
                Feed::Color
            } else {
                Feed::Data
            }
        }
        _ => Feed::Other,
    })
}

/// Role of an image texture node from its file, image and node names.
fn role_of(node: &Obj<'_>, image: &Obj<'_>) -> Option<MapRole> {
    let file = image.string("filepath").unwrap_or_default();
    [
        file,
        image.string("name").unwrap_or_default(),
        node.string("label").unwrap_or_default(),
        node.string("name").unwrap_or_default(),
    ]
    .iter()
    .filter(|s| !s.is_empty())
    .find_map(|s| map_role(s))
}

fn color_links<'py>(node: &Obj<'py>) -> PyResult<Vec<Obj<'py>>> {
    node.g("outputs")?.get_item("Color")?.g("links")?.each()
}

/// A new node next to `near`, offset to the right.
fn add_node<'py>(tree: &Obj<'py>, near: &Obj<'py>, kind: &str) -> PyResult<Obj<'py>> {
    let n = tree.g("nodes")?.call_method1("new", (kind,))?;
    let loc: Vec<f64> = near.g("location")?.extract().unwrap_or(vec![0.0, 0.0]);
    n.setattr("location", vec![loc[0] + 280.0, loc[1] - 40.0])?;
    Ok(n)
}

/// Replaces the converter nodes of type `old` that only this image feeds
/// with one new node of type `new`: the new node takes the image on
/// `input` and drives, from `output`, every socket the old ones drove plus
/// the image's direct links into `direct` sockets. Returns the new node's
/// name and the number of sockets it drives.
#[allow(clippy::too_many_arguments)]
fn swap_converter(
    tree: &Obj<'_>,
    image_node: &Obj<'_>,
    direct: &dyn Fn(&Obj<'_>) -> PyResult<bool>,
    old: &str,
    old_input: &str,
    new: &str,
    input: &str,
    output: &str,
    extra: Option<Obj<'_>>,
) -> PyResult<Option<(String, usize)>> {
    let links = tree.g("links")?;
    let mut targets: Vec<Obj<'_>> = Vec::new();
    let mut doomed = Vec::new();
    for link in color_links(image_node)? {
        let to = link.g("to_node")?;
        let sock = link.g("to_socket")?;
        if to.string("bl_idname")? == old && sock.string("name")? == old_input {
            // Only converters fed by nothing else are replaced.
            let others = to
                .g("inputs")?
                .each()?
                .iter()
                .filter(|i| i.b("is_linked").unwrap_or(false))
                .count();
            if others != 1 {
                continue;
            }
            for out in to.g("outputs")?.each()? {
                for l in out.g("links")?.each()? {
                    targets.push(l.g("to_socket")?);
                }
            }
            doomed.push(to);
        } else if direct(&link)? {
            targets.push(sock);
        }
    }
    if let Some(s) = extra {
        targets.push(s);
    }
    if targets.is_empty() {
        return Ok(None);
    }
    let node = add_node(tree, image_node, new)?;
    links.call_method1(
        "new",
        (
            image_node.g("outputs")?.get_item("Color")?,
            node.g("inputs")?.get_item(input)?,
        ),
    )?;
    let out = node.g("outputs")?.get_item(output)?;
    for t in &targets {
        links.call_method1("new", (&out, t))?;
    }
    let nodes = tree.g("nodes")?;
    for d in doomed {
        nodes.call_method1("remove", (d,))?;
    }
    Ok(Some((node.string("name")?, targets.len())))
}

/// action=repair: applies (or with dry_run lists) the repair rules of
/// [`bmcp_geom::repair_plan`] to every image texture of the materials in
/// scope.
pub fn repair(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    let materials = scope(py, a)?;
    // First pass: how every image is used across the materials in scope,
    // so one material cannot flip the colour space another one relies on.
    let mut used_as: HashMap<String, (bool, bool)> = HashMap::new();
    for m in &materials {
        let Some(tree) = tree_of(m)? else { continue };
        for n in tree.g("nodes")?.each()? {
            if n.string("bl_idname")? != "ShaderNodeTexImage" {
                continue;
            }
            let Some(img) = n.opt("image")? else { continue };
            let entry = used_as.entry(img.string("name")?).or_default();
            for l in color_links(&n)? {
                match feed_of(&l)? {
                    Feed::Color => entry.0 = true,
                    Feed::Other => {}
                    _ => entry.1 = true,
                }
            }
        }
    }
    let mut fixes: Vec<Value> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let mut spaced: HashSet<String> = HashSet::new();
    let mut checked = 0usize;
    for m in &materials {
        let Some(tree) = tree_of(m)? else { continue };
        let mat = m.string("name")?;
        let bsdf = principled(&tree)?;
        let free = |name: &str| -> bool {
            bsdf.as_ref()
                .and_then(|b| b.g("inputs").ok()?.get_item(name).ok())
                .is_some_and(|s| !s.b("is_linked").unwrap_or(true))
        };
        // Sockets claimed by an earlier map of this material in a dry run.
        let mut claimed: HashSet<&str> = HashSet::new();
        let images: Vec<Obj<'_>> = tree
            .g("nodes")?
            .each()?
            .into_iter()
            .filter(|n| {
                n.string("bl_idname")
                    .is_ok_and(|t| t == "ShaderNodeTexImage")
            })
            .collect();
        for node in images {
            let Some(img) = node.opt("image")? else {
                continue;
            };
            checked += 1;
            let img_name = img.string("name")?;
            let node_name = node.string("name")?;
            let feeds: Vec<Feed> = color_links(&node)?
                .iter()
                .map(feed_of)
                .collect::<PyResult<_>>()?;
            let role = role_of(&node, &img);
            let space: String = img.path("colorspace_settings.name")?.extract()?;
            let usage = ImageUse {
                role,
                non_color: space == "Non-Color",
                float: img.b("is_float").unwrap_or(false),
                feeds,
                normal_free: free("Normal") && !claimed.contains("Normal"),
                roughness_free: free("Roughness") && !claimed.contains("Roughness"),
                alpha_free: free("Alpha") && !claimed.contains("Alpha"),
            };
            for fix in repair_plan(&usage) {
                let mut detail = String::new();
                let mut node_made: Option<String> = None;
                match fix {
                    Fix::NonColor | Fix::Srgb => {
                        let (target, clash) = if fix == Fix::NonColor {
                            ("Non-Color", used_as.get(&img_name).is_some_and(|u| u.0))
                        } else {
                            ("sRGB", used_as.get(&img_name).is_some_and(|u| u.1))
                        };
                        if clash {
                            notes.push(format!(
                                "{mat}: image {img_name} kept {space}: another material uses it as {}",
                                if fix == Fix::NonColor { "colour" } else { "data" }
                            ));
                            continue;
                        }
                        if !spaced.insert(img_name.clone()) {
                            continue;
                        }
                        if !a.dry_run {
                            img.path("colorspace_settings")?.setattr("name", target)?;
                        }
                        detail = format!("{space} -> {target}");
                    }
                    Fix::NormalMapNode => {
                        let extra = if usage.feeds.is_empty() {
                            claimed.insert("Normal");
                            bsdf.as_ref()
                                .map(|b| b.g("inputs")?.get_item("Normal"))
                                .transpose()?
                        } else {
                            None
                        };
                        if a.dry_run {
                            detail = "would add a Normal Map node".into();
                        } else {
                            let direct = |l: &Obj<'_>| Ok(feed_of(l)? == Feed::Normal);
                            match swap_converter(
                                &tree,
                                &node,
                                &direct,
                                "ShaderNodeBump",
                                "Height",
                                "ShaderNodeNormalMap",
                                "Color",
                                "Normal",
                                extra,
                            )? {
                                Some((made, n)) => {
                                    detail = format!("{made} drives {n} input(s)");
                                    node_made = Some(made);
                                }
                                None => {
                                    notes.push(format!("{mat}: {node_name} left alone: the Bump node it feeds takes other inputs too"));
                                    continue;
                                }
                            }
                        }
                    }
                    Fix::BumpNode => {
                        if a.dry_run {
                            detail = "would add a Bump node (Distance 0.02)".into();
                        } else {
                            let direct = |l: &Obj<'_>| Ok(feed_of(l)? == Feed::Normal);
                            match swap_converter(
                                &tree,
                                &node,
                                &direct,
                                "ShaderNodeNormalMap",
                                "Color",
                                "ShaderNodeBump",
                                "Height",
                                "Normal",
                                None,
                            )? {
                                Some((made, n)) => {
                                    // A 0-1 height map gives 2 cm of relief.
                                    let bump = tree.g("nodes")?.get_item(made.as_str())?;
                                    bump.g("inputs")?
                                        .get_item("Distance")?
                                        .setattr("default_value", 0.02)?;
                                    detail = format!("{made} (Distance 0.02) drives {n} input(s)");
                                    node_made = Some(made);
                                }
                                None => {
                                    notes.push(format!("{mat}: {node_name} left alone: the Normal Map node it feeds takes other inputs too"));
                                    continue;
                                }
                            }
                        }
                    }
                    Fix::InvertGloss => {
                        let extra = if usage.feeds.is_empty() {
                            claimed.insert("Roughness");
                            bsdf.as_ref()
                                .map(|b| b.g("inputs")?.get_item("Roughness"))
                                .transpose()?
                        } else {
                            None
                        };
                        if a.dry_run {
                            detail = "would invert it into Roughness".into();
                        } else {
                            let direct = |l: &Obj<'_>| Ok(feed_of(l)? == Feed::Roughness);
                            // No converter to replace: "" never matches.
                            if let Some((made, n)) = swap_converter(
                                &tree,
                                &node,
                                &direct,
                                "",
                                "",
                                "ShaderNodeInvert",
                                "Color",
                                "Color",
                                extra,
                            )? {
                                detail = format!("{made} drives {n} input(s)");
                                node_made = Some(made);
                            }
                        }
                    }
                    Fix::LinkAlpha => {
                        claimed.insert("Alpha");
                        if a.dry_run {
                            detail = "would connect it to Alpha".into();
                        } else if let Some(b) = &bsdf {
                            tree.g("links")?.call_method1(
                                "new",
                                (
                                    node.g("outputs")?.get_item("Color")?,
                                    b.g("inputs")?.get_item("Alpha")?,
                                ),
                            )?;
                            detail = format!("connected to {} Alpha", b.string("name")?);
                        }
                    }
                }
                let mut entry = json!({
                    "material": mat,
                    "node": node_name,
                    "image": img_name,
                    "role": role.map(|r| r.name()),
                    "fix": fix.name(),
                    "detail": detail,
                });
                if let Some(made) = node_made {
                    entry["added_node"] = json!(made);
                }
                fixes.push(entry);
            }
        }
    }
    let verb = if a.dry_run { "Would apply" } else { "Applied" };
    let mut text = format!(
        "{verb} {} fix(es) on {} image texture(s) in {} material(s){}",
        fixes.len(),
        checked,
        materials.len(),
        if fixes.is_empty() { "." } else { ":" }
    );
    for f in fixes.iter().take(200) {
        text.push_str(&format!(
            "\n{} / {} ({}): {} - {}",
            f["material"].as_str().unwrap_or_default(),
            f["image"].as_str().unwrap_or_default(),
            f["role"].as_str().unwrap_or("unknown role"),
            f["fix"].as_str().unwrap_or_default(),
            f["detail"].as_str().unwrap_or_default()
        ));
    }
    if fixes.len() > 200 {
        text.push_str(&format!("\n... {} more", fixes.len() - 200));
    }
    for n in &notes {
        text.push_str(&format!("\nNote: {n}"));
    }
    if a.dry_run && !fixes.is_empty() {
        text.push_str("\nNothing changed (dry_run); call again without dry_run to apply.");
    }
    Ok(Reply {
        text,
        data: Some(json!({
            "dry_run": a.dry_run,
            "materials": materials.len(),
            "images_checked": checked,
            "fixes": fixes,
            "notes": notes,
        })),
        blobs: Vec::new(),
    })
}

/// Texture coordinates feeding an image texture node: UV map, coordinate
/// output and the Mapping node values.
fn mapping_of(node: &Obj<'_>) -> PyResult<Value> {
    let mut out = Map::new();
    out.insert("projection".into(), json!(node.string("projection")?));
    out.insert("extension".into(), json!(node.string("extension")?));
    out.insert("interpolation".into(), json!(node.string("interpolation")?));
    let mut sock = node.g("inputs")?.get_item("Vector")?;
    let mut coordinates = "UV".to_string();
    let mut uv_map = String::new();
    for _ in 0..6 {
        let Some(link) = sock.g("links")?.each()?.into_iter().next() else {
            break;
        };
        let from = link.g("from_node")?;
        match from.string("bl_idname")?.as_str() {
            "ShaderNodeMapping" => {
                let inputs = from.g("inputs")?;
                let mut m = Map::new();
                m.insert("node".into(), json!(from.string("name")?));
                m.insert("vector_type".into(), json!(from.string("vector_type")?));
                for (key, input) in [("location", "Location"), ("scale", "Scale")] {
                    if let Ok(s) = inputs.get_item(input)
                        && !s.b("is_linked")?
                    {
                        m.insert(key.into(), socket_value(&s));
                    }
                }
                if let Ok(s) = inputs.get_item("Rotation")
                    && !s.b("is_linked")?
                    && let Some(r) = floats(&s.g("default_value")?)
                {
                    m.insert(
                        "rotation_deg".into(),
                        json!(r.iter().map(|v| r6(v.to_degrees())).collect::<Vec<_>>()),
                    );
                }
                out.insert("mapping".into(), Value::Object(m));
                sock = inputs.get_item("Vector")?;
            }
            "ShaderNodeTexCoord" => {
                coordinates = link.path("from_socket.name")?.extract()?;
                break;
            }
            "ShaderNodeUVMap" => {
                coordinates = "UV".into();
                uv_map = from.string("uv_map")?;
                break;
            }
            other => {
                coordinates = other
                    .strip_prefix("ShaderNode")
                    .unwrap_or(other)
                    .to_string();
                break;
            }
        }
    }
    out.insert("coordinates".into(), json!(coordinates));
    out.insert("uv_map".into(), json!(uv_map));
    Ok(Value::Object(out))
}

/// One material of the manifest.
fn manifest_entry(
    py: Python<'_>,
    m: &Obj<'_>,
    users: &HashMap<String, Vec<String>>,
) -> PyResult<Value> {
    let name = m.string("name")?;
    let mut entry = Map::new();
    entry.insert("name".into(), json!(name));
    entry.insert(
        "users".into(),
        json!(users.get(&name).cloned().unwrap_or_default()),
    );
    entry.insert(
        "viewport_color".into(),
        json!(floats(&m.g("diffuse_color")?).unwrap_or_default()),
    );
    entry.insert(
        "backface_culling".into(),
        json!(m.b("use_backface_culling").unwrap_or(false)),
    );
    let Some(tree) = tree_of(m)? else {
        entry.insert("shader".into(), Value::Null);
        entry.insert("maps".into(), json!([]));
        return Ok(Value::Object(entry));
    };
    let bsdf = principled(&tree)?;
    entry.insert(
        "shader".into(),
        json!(match &bsdf {
            Some(_) => "ShaderNodeBsdfPrincipled".to_string(),
            None => find_node(&tree, "ShaderNodeOutputMaterial")?
                .and_then(|o| {
                    o.g("inputs")
                        .ok()?
                        .get_item("Surface")
                        .ok()?
                        .g("links")
                        .ok()?
                        .each()
                        .ok()?
                        .first()
                        .and_then(|l| l.path("from_node.bl_idname").ok())
                        .and_then(|i| i.extract::<String>().ok())
                })
                .unwrap_or_else(|| "none".into()),
        }),
    );
    if let Some(b) = &bsdf {
        let mut values = Map::new();
        for sock in b.g("inputs")?.each()? {
            let n = sock.string("name")?;
            if MAIN_INPUTS.contains(&n.as_str()) && n != "Normal" && !sock.b("is_linked")? {
                values.insert(n, socket_value(&sock));
            }
        }
        entry.insert("values".into(), Value::Object(values));
    }
    if let Some(e) = emission(&tree, bsdf.as_ref())? {
        entry.insert("emission".into(), e);
    }
    let mut maps = Vec::new();
    for n in tree.g("nodes")?.each()? {
        if n.string("bl_idname")? != "ShaderNodeTexImage" {
            continue;
        }
        let Some(img) = n.opt("image")? else { continue };
        let info = image_info(py, &img)?;
        let target = downstream(&n)?;
        let mut map = Map::new();
        map.insert("node".into(), json!(n.string("name")?));
        map.insert("input".into(), json!(target.as_ref().map(|t| t.0.clone())));
        map.insert(
            "shader_node".into(),
            json!(target.as_ref().map(|t| t.1.clone())),
        );
        map.insert("via".into(), json!(target.map(|t| t.2).unwrap_or_default()));
        map.insert("role".into(), json!(role_of(&n, &img).map(|r| r.name())));
        for key in [
            "name",
            "filepath",
            "abspath",
            "colorspace",
            "missing",
            "packed",
            "size",
            "source",
        ] {
            let out_key = match key {
                "name" => "image",
                "abspath" => "path",
                k => k,
            };
            map.insert(out_key.into(), info[key].clone());
        }
        if let Some(u) = info.get("udim") {
            map.insert("udim".into(), u.clone());
        }
        map.insert("mapping".into(), mapping_of(&n)?);
        maps.push(Value::Object(map));
    }
    entry.insert("maps".into(), json!(maps));
    Ok(Value::Object(entry))
}

/// action=manifest: the materials in scope as JSON, written to `path` when
/// given.
pub fn manifest(py: Python<'_>, a: &MaterialArgs) -> OpResult {
    let materials = scope(py, a)?;
    let users = users(py)?;
    let bpy = bpy(py)?;
    let entries: Vec<Value> = materials
        .iter()
        .map(|m| manifest_entry(py, m, &users))
        .collect::<PyResult<_>>()?;
    let maps: usize = entries
        .iter()
        .map(|e| e["maps"].as_array().map(|m| m.len()).unwrap_or(0))
        .sum();
    let missing: Vec<String> = entries
        .iter()
        .flat_map(|e| e["maps"].as_array().cloned().unwrap_or_default())
        .filter(|m| m["missing"] == true)
        .filter_map(|m| m["path"].as_str().map(String::from))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let manifest = json!({
        "format": "rust-blender-mcp material manifest",
        "version": 1,
        "blender": bpy.path("app.version_string")?.extract::<String>()?,
        "blend": bpy.path("data.filepath")?.extract::<String>()?,
        "unit_scale": bpy.path("context.scene.unit_settings.scale_length")?.extract::<f64>()?,
        "materials": entries,
    });
    let summary = format!(
        "{} material(s), {maps} map(s){}",
        materials.len(),
        if missing.is_empty() {
            String::new()
        } else {
            format!(", {} missing file(s)", missing.len())
        }
    );
    let Some(raw) = a.path.as_deref() else {
        return Ok(Reply {
            text: format!("Material manifest: {summary}."),
            data: Some(json!({"manifest": manifest, "missing": missing})),
            blobs: Vec::new(),
        });
    };
    let path: String = bpy.path("path.abspath")?.call1((raw,))?.extract()?;
    let path = std::path::PathBuf::from(path);
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|e| invalid(format!("cannot create {}: {e}", dir.display())))?;
    }
    let body = serde_json::to_vec_pretty(&manifest).expect("manifest serialises");
    // Write next to the target and rename, so readers never see half a file.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &body)
        .and_then(|_| std::fs::rename(&tmp, &path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            invalid(format!("cannot write {}: {e}", path.display()))
        })?;
    let shown = path.display().to_string();
    let mut text = format!("Wrote the material manifest {shown}: {summary}.");
    if !missing.is_empty() {
        let list: Vec<&str> = missing.iter().take(10).map(|s| s.as_str()).collect();
        text.push_str(&format!("\nMissing: {}", list.join(", ")));
    }
    Ok(Reply {
        text,
        data: Some(json!({
            "path": shown,
            "bytes": body.len(),
            "materials": materials.len(),
            "maps": maps,
            "missing": missing,
        })),
        blobs: Vec::new(),
    })
}
