//! Mesh validation against a target (general, game, print). The
//! analysis itself is pure Rust in bmcp-geom; this file gathers the buffers
//! and turns numbers into advice.

use crate::error::{OpErr, OpResult};
use crate::lookup;
use crate::ops::mesh::{Borrowed, read};
use crate::px::{Obj, Px, bpy, num};
use crate::rna::floats;
use bmcp_geom::analyze;
use bmcp_proto::{CheckArgs, CheckProfile, Reply};
use pyo3::prelude::*;

const GAME_TRIS: usize = 100_000;

fn targets<'py>(py: Python<'py>, names: &[String]) -> Result<Vec<Obj<'py>>, OpErr> {
    if !names.is_empty() {
        return names.iter().map(|n| lookup::object(py, n)).collect();
    }
    let mut visible = Vec::new();
    for o in bpy(py)?.path("context.scene.objects")?.each()? {
        if o.string("type")? == "MESH"
            && o.call_method0("visible_get")
                .and_then(|s| s.is_truthy())
                .unwrap_or(true)
        {
            visible.push(o);
        }
    }
    Ok(visible)
}

pub fn run(py: Python<'_>, a: &CheckArgs) -> OpResult {
    let objects = targets(py, &a.objects)?;
    if objects.is_empty() {
        return Ok(Reply::text("No mesh objects to check."));
    }
    let evaluated = a.evaluated.unwrap_or(true);
    let unit: f64 = bpy(py)?
        .path("context.scene.unit_settings.scale_length")?
        .extract()?;
    let game = a.profile == CheckProfile::Game;
    let print = a.profile == CheckProfile::Print;
    let budget = a.max_tris.or(match a.profile {
        CheckProfile::Game => Some(GAME_TRIS),
        _ => None,
    });
    let mut out = String::new();
    let (mut errors, mut warnings, mut total_tris) = (0usize, 0usize, 0usize);

    for object in &objects {
        let borrowed = Borrowed::get(py, object, evaluated)?;
        let data = read(&borrowed.mesh, true);
        let slots: Vec<bool> = borrowed
            .mesh
            .g("materials")
            .and_then(|m| m.each())
            .map(|v| v.iter().map(|m| m.is_none()).collect())
            .unwrap_or_default();
        borrowed.done();
        let s = analyze(&data?);
        total_tris += s.tris;

        let m: Vec<Vec<f64>> = object.g("matrix_world")?.extract()?;
        let det = m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
            - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]);
        let scale = floats(&object.g("scale")?).unwrap_or_default();
        let dims = floats(&object.g("dimensions")?).unwrap_or_else(|| vec![0.0; 3]);
        let mods = object.g("modifiers")?.len()?;

        let mut err: Vec<String> = Vec::new();
        let mut warn: Vec<String> = Vec::new();
        let mut info: Vec<String> = Vec::new();
        if s.nonmanifold_edges > 0 {
            err.push(format!(
                "{} non-manifold edges (three or more faces share an edge)",
                s.nonmanifold_edges
            ));
        }
        if s.flipped_edges > 0 {
            err.push(format!("{} edges between faces that point opposite ways (flipped normals; recalculate outside)", s.flipped_edges));
        } else if s.closed && s.volume * det < 0.0 {
            err.push("inside-out: every normal points inward (flip normals)".into());
        }
        if s.boundary_edges > 0 {
            let msg = format!("{} boundary edges: the surface is open", s.boundary_edges);
            if print {
                err.push(format!("not watertight, {msg}"))
            } else {
                info.push(msg)
            }
        }
        if s.degenerate_faces > 0 {
            warn.push(format!("{} zero-area faces", s.degenerate_faces));
        }
        if s.zero_length_edges > 0 {
            warn.push(format!("{} zero-length edges", s.zero_length_edges));
        }
        if s.duplicate_verts > 0 {
            warn.push(format!(
                "{} vertices share a position with another (merge by distance)",
                s.duplicate_verts
            ));
        }
        if s.loose_verts > 0 || s.wire_edges > 0 {
            warn.push(format!(
                "loose geometry: {} vertices, {} edges not part of any face",
                s.loose_verts, s.wire_edges
            ));
        }
        if det < 0.0 {
            warn.push(
                "negative scale: normals flip when the transform is applied or exported".into(),
            );
        }
        if game {
            if s.ngons > 0 {
                warn.push(format!(
                    "{} n-gons (faces with 5+ sides): engines triangulate them unpredictably",
                    s.ngons
                ));
            }
            match &s.uv {
                None => warn.push("no UV map".into()),
                Some(uv) => {
                    if uv.collapsed_faces > 0 {
                        warn.push(format!(
                            "{} faces have no area in UV space",
                            uv.collapsed_faces
                        ));
                    }
                    if uv.outside > 0 {
                        info.push(format!(
                            "{} face corners have UVs outside 0-1 (fine if the texture tiles)",
                            uv.outside
                        ));
                    }
                }
            }
            if scale.iter().any(|v| (v - 1.0).abs() > 1e-4) {
                warn.push(format!(
                    "unapplied scale ({}, {}, {}): apply it before export",
                    num(scale[0]),
                    num(scale[1]),
                    num(scale[2])
                ));
            }
            if slots.iter().any(|empty| *empty) {
                warn.push("empty material slot".into());
            }
        }
        if let Some(limit) = budget
            && s.tris > limit
        {
            let msg = format!("{} triangles exceeds the budget of {limit}", s.tris);
            warn.push(msg);
        }
        if print {
            if s.shells > 1 {
                warn.push(format!(
                    "{} separate shells: slicers may treat them as separate parts",
                    s.shells
                ));
            }
            let mm: Vec<String> = dims.iter().map(|d| num(d * unit * 1000.0)).collect();
            info.push(format!("size {} x {} x {} mm", mm[0], mm[1], mm[2]));
            if s.watertight() {
                info.push(format!(
                    "volume {} cm3",
                    num((s.volume * det).abs() * unit.powi(3) * 1e6)
                ));
            }
        }
        if !evaluated && mods > 0 {
            info.push(format!("{mods} modifier(s) not included (evaluated=false)"));
        }

        out.push_str(&format!(
            "{}: {}v {}e {}f {}t | {} x {} x {} | {} shell(s) | {}\n",
            object.string("name")?,
            s.verts,
            s.edges,
            s.faces,
            s.tris,
            num(dims[0]),
            num(dims[1]),
            num(dims[2]),
            s.shells,
            if s.watertight() {
                "watertight"
            } else if s.closed {
                "closed"
            } else {
                "open"
            }
        ));
        for e in &err {
            out.push_str(&format!("  ERROR {e}\n"));
        }
        for w in &warn {
            out.push_str(&format!("  WARN  {w}\n"));
        }
        for i in &info {
            out.push_str(&format!("  info  {i}\n"));
        }
        if err.is_empty() && warn.is_empty() {
            out.push_str("  ok\n");
        }
        errors += err.len();
        warnings += warn.len();
    }
    out.push_str(&format!(
        "{} object(s), {total_tris} triangles in total: {errors} error(s), {warnings} warning(s). Profile {:?}{}.\n",
        objects.len(),
        a.profile,
        budget.map(|b| format!(", budget {b} triangles per object")).unwrap_or_default()
    ));
    Ok(Reply::text(out))
}
