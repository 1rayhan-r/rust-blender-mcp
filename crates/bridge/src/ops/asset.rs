//! Brings a downloaded asset into the scene. The server does the network
//! work; the node setups are built with the same declarative specs the nodes
//! tool uses.

use crate::error::{OpResult, invalid};
use crate::lookup;
use crate::ops::nodes;
use crate::px::{Px, bpy};
use bmcp_proto::{AssetArgs, NodeSpec, Reply};
use pyo3::prelude::*;
use serde_json::json;

fn file<'a>(a: &'a AssetArgs, role: &str) -> Option<&'a str> {
    a.files.get(role).and_then(|v| v.as_str())
}

fn spec(value: serde_json::Value) -> NodeSpec {
    serde_json::from_value(value).expect("built-in node spec is valid")
}

pub fn run(py: Python<'_>, a: &AssetArgs) -> OpResult {
    let bpy = bpy(py)?;
    let data = bpy.g("data")?;
    match a.kind.as_str() {
        "hdri" => {
            let path = file(a, "hdri").ok_or_else(|| invalid("hdri asset without a file"))?;
            let scene = bpy.path("context.scene")?;
            let world = match scene.opt("world")? {
                Some(w) => w,
                None => {
                    let w = data.g("worlds")?.call_method1("new", ("World",))?;
                    scene.setattr("world", &w)?;
                    w
                }
            };
            let target = format!("world:{}", world.string("name")?);
            let (tree, label) = nodes::resolve(py, &target, true, "ShaderNodeTree")?;
            nodes::apply(
                py,
                &tree,
                &label,
                &spec(json!({
                    "nodes": [
                        {"id": "Coordinates", "type": "ShaderNodeTexCoord"},
                        {"id": "Mapping", "type": "ShaderNodeMapping"},
                        {"id": "Environment", "type": "ShaderNodeTexEnvironment", "props": {"image": path}},
                        {"id": "Background", "type": "ShaderNodeBackground", "inputs": {"Strength": 1.0}},
                        {"id": "World Output", "type": "ShaderNodeOutputWorld"}
                    ],
                    "links": [
                        ["Coordinates", "Generated", "Mapping", "Vector"],
                        ["Mapping", "Vector", "Environment", "Vector"],
                        ["Environment", "Color", "Background", "Color"],
                        ["Background", "Background", "World Output", "Surface"]
                    ]
                })),
                true,
            )?;
            Ok(Reply::text(format!(
                "HDRI {} is now the lighting of {label}. Rotate it with the Mapping node's Rotation Z; change brightness with Background Strength.",
                a.name
            )))
        }
        "texture" => {
            let diffuse =
                file(a, "diffuse").ok_or_else(|| invalid("texture asset without a diffuse map"))?;
            let mut node_list = vec![
                json!({"id": "Coordinates", "type": "ShaderNodeTexCoord"}),
                json!({"id": "Mapping", "type": "ShaderNodeMapping"}),
                json!({"id": "Diffuse", "type": "ShaderNodeTexImage", "props": {"image": diffuse}}),
                json!({"id": "Principled BSDF", "type": "ShaderNodeBsdfPrincipled"}),
                json!({"id": "Material Output", "type": "ShaderNodeOutputMaterial"}),
            ];
            let mut links = vec![
                json!(["Coordinates", "UV", "Mapping", "Vector"]),
                json!(["Mapping", "Vector", "Diffuse", "Vector"]),
                json!(["Diffuse", "Color", "Principled BSDF", "Base Color"]),
                json!(["Principled BSDF", "BSDF", "Material Output", "Surface"]),
            ];
            let mut data_maps = Vec::new();
            let mut used = vec!["diffuse"];
            if let Some(p) = file(a, "rough") {
                node_list.push(
                    json!({"id": "Roughness", "type": "ShaderNodeTexImage", "props": {"image": p}}),
                );
                links.push(json!(["Mapping", "Vector", "Roughness", "Vector"]));
                links.push(json!([
                    "Roughness",
                    "Color",
                    "Principled BSDF",
                    "Roughness"
                ]));
                data_maps.push("Roughness");
                used.push("roughness");
            }
            if let Some(p) = file(a, "normal") {
                node_list.push(
                    json!({"id": "Normal", "type": "ShaderNodeTexImage", "props": {"image": p}}),
                );
                node_list.push(json!({"id": "Normal Map", "type": "ShaderNodeNormalMap"}));
                links.push(json!(["Mapping", "Vector", "Normal", "Vector"]));
                links.push(json!(["Normal", "Color", "Normal Map", "Color"]));
                links.push(json!(["Normal Map", "Normal", "Principled BSDF", "Normal"]));
                data_maps.push("Normal");
                used.push("normal");
            }
            if let Some(p) = file(a, "displacement") {
                node_list.push(
                    json!({"id": "Height", "type": "ShaderNodeTexImage", "props": {"image": p}}),
                );
                node_list.push(json!({"id": "Displacement", "type": "ShaderNodeDisplacement", "inputs": {"Scale": 0.05}}));
                links.push(json!(["Mapping", "Vector", "Height", "Vector"]));
                links.push(json!(["Height", "Color", "Displacement", "Height"]));
                links.push(json!([
                    "Displacement",
                    "Displacement",
                    "Material Output",
                    "Displacement"
                ]));
                data_maps.push("Height");
                used.push("displacement");
            }
            let (tree, label) =
                nodes::resolve(py, &format!("material:{}", a.name), true, "ShaderNodeTree")?;
            nodes::apply(
                py,
                &tree,
                &label,
                &spec(json!({"nodes": node_list, "links": links})),
                true,
            )?;
            // Data maps must not be colour-managed.
            let tree_nodes = tree.g("nodes")?;
            for name in data_maps {
                if let Ok(image) = tree_nodes.get_item(name).and_then(|n| n.g("image")) {
                    let _ = image
                        .path("colorspace_settings")
                        .and_then(|c| c.setattr("name", "Non-Color"));
                }
            }
            let material = lookup::by_name(&data.g("materials")?, "material", &a.name)?;
            let mut text = format!(
                "Material {} built from maps: {}.",
                material.string("name")?,
                used.join(", ")
            );
            if let Some(name) = &a.object {
                let object = lookup::object(py, name)?;
                object
                    .setattr("active_material", &material)
                    .map_err(|_| invalid(format!("'{name}' cannot take a material")))?;
                text.push_str(&format!(" Assigned to {name}. It needs UVs to show correctly; scale the tiling with the Mapping node."));
            } else {
                text.push_str(" Not assigned to any object yet.");
            }
            Ok(Reply::text(text))
        }
        other => Err(invalid(format!("unknown asset kind '{other}'"))),
    }
}
