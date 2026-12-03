//! UV unwrapping and packing.

use crate::error::{OpErr, OpResult, invalid};
use crate::ops::io::{call_op, op_kwargs};
use crate::ops::mesh::read;
use crate::ops::util::{mode_set, object_mode, rad, select_only};
use crate::px::{Obj, Px, bpy};
use crate::{kwargs, lookup};
use bmcp_geom::analyze;
use bmcp_proto::{Reply, UvArgs, UvMethod};
use pyo3::prelude::*;
use serde_json::{Map, json};

fn unwrap(py: Python<'_>, a: &UvArgs, o: &Obj<'_>) -> Result<(), OpErr> {
    let margin = a.margin.unwrap_or(0.01).clamp(0.0, 0.5);
    let (path, base) = match a.method {
        UvMethod::Smart => (
            "uv.smart_project",
            json!({"angle_limit": rad(a.angle_limit.unwrap_or(66.0)), "island_margin": margin}),
        ),
        UvMethod::Unwrap => (
            "uv.unwrap",
            json!({"method": "ANGLE_BASED", "margin": margin}),
        ),
        UvMethod::Cube => ("uv.cube_project", json!({"scale_to_bounds": true})),
        UvMethod::Cylinder => ("uv.cylinder_project", json!({"scale_to_bounds": true})),
        UvMethod::Sphere => ("uv.sphere_project", json!({"scale_to_bounds": true})),
        UvMethod::Lightmap => (
            "uv.lightmap_pack",
            json!({"PREF_CONTEXT": "ALL_FACES", "PREF_MARGIN_DIV": (margin * 10.0).clamp(0.001, 1.0)}),
        ),
        UvMethod::Pack => ("uv.pack_islands", json!({"margin": margin})),
    };
    let ops = bpy(py)?.g("ops")?;
    let kw = op_kwargs(py, &ops.path(path)?, base.as_object().unwrap(), &Map::new())?;
    let sel = select_only(py, std::slice::from_ref(o))?;
    let run = || -> Result<(), OpErr> {
        mode_set(py, "EDIT")?;
        let res = call_op(py, "mesh.select_all", &kwargs!(py, "action" => "SELECT"))
            .and_then(|_| call_op(py, path, &kw));
        let back = mode_set(py, "OBJECT");
        res.and(back)
    };
    let res = run();
    sel.restore();
    res
}

pub fn run(py: Python<'_>, a: &UvArgs) -> OpResult {
    object_mode(py)?;
    let objs = lookup::meshes(py, &a.objects)?;
    let mut lines = Vec::new();
    for o in &objs {
        let name = o.string("name")?;
        let mesh = o.g("data")?;
        if mesh.g("polygons")?.len()? == 0 {
            return Err(invalid(format!("'{name}' has no faces to unwrap")));
        }
        let layers = mesh.g("uv_layers")?;
        if let Some(layer) = &a.layer {
            let found = layers.call_method1("get", (layer.as_str(),))?;
            let found = if found.is_none() {
                layers.call_method("new", (), Some(&kwargs!(py, "name" => layer.as_str())))?
            } else {
                found
            };
            if found.is_none() {
                return Err(invalid(format!(
                    "'{name}' cannot take another UV layer (the limit is 8)"
                )));
            }
            layers.setattr("active", &found)?;
        } else if layers.len()? == 0 {
            if a.method == UvMethod::Pack {
                return Err(invalid(format!(
                    "'{name}' has no UVs to pack; unwrap it first"
                )));
            }
            layers.call_method("new", (), Some(&kwargs!(py, "name" => "UVMap")))?;
        }
        unwrap(py, a, o)?;
        let mesh = o.g("data")?;
        let layer = mesh
            .path("uv_layers.active")
            .and_then(|l| l.string("name"))
            .unwrap_or_default();
        let stats = analyze(&read(&mesh, true)?);
        let mut line = format!("{name}: layer {layer}, {} faces", stats.faces);
        if let Some(uv) = &stats.uv {
            if uv.collapsed_faces > 0 {
                line.push_str(&format!(", {} faces without UV area", uv.collapsed_faces));
            }
            if uv.outside > 0 {
                line.push_str(&format!(", {} corners outside 0-1", uv.outside));
            }
            if uv.collapsed_faces == 0 && uv.outside == 0 {
                line.push_str(", all inside 0-1");
            }
        }
        lines.push(line);
    }
    Ok(Reply::text(format!(
        "{:?} UVs:\n{}",
        a.method,
        lines.join("\n")
    )))
}
