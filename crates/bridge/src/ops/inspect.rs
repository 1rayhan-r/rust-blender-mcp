//! Detailed view of one datablock or struct.

use crate::error::OpResult;
use crate::lookup;
use crate::ops::scene::mesh_counts;
use crate::px::Px;
use crate::rna::{Dump, fmt_value};
use bmcp_proto::{InspectArgs, Reply};
use pyo3::prelude::*;

pub fn run(py: Python<'_>, a: &InspectArgs) -> OpResult {
    let target = lookup::target(py, &a.target)?;
    let depth = a.depth.unwrap_or(1).min(3);
    let mut dump = Dump::new(a.all);
    dump.line(0, &fmt_value(&target));
    if target.getattr("bl_rna").is_err() {
        // A plain value (a property path was given).
        return Ok(Reply::text(dump.out));
    }
    let ty = target.path("bl_rna.identifier")?.extract::<String>()?;
    // Summaries that RNA properties alone do not give.
    let mesh = match ty.as_str() {
        "Mesh" => Some(target.clone()),
        "Object" if target.string("type")? == "MESH" => target.opt("data")?,
        _ => None,
    };
    if let Some(mesh) = mesh {
        let (v, f, t) = mesh_counts(&mesh)?;
        dump.line(
            1,
            &format!(
                "geometry: {v} verts, {} edges, {f} faces, {t} tris",
                mesh.g("edges")?.len()?
            ),
        );
        let attrs: Vec<String> = mesh
            .g("attributes")?
            .each()?
            .iter()
            .filter(|at| !at.b("is_internal").unwrap_or(false))
            .map(|at| {
                Ok(format!(
                    "{}({}/{})",
                    at.string("name")?,
                    at.string("domain")?,
                    at.string("data_type")?
                ))
            })
            .collect::<PyResult<_>>()?;
        if !attrs.is_empty() {
            dump.line(1, &format!("attributes: {}", attrs.join(", ")));
        }
    }
    dump.strukt(&target, depth, 1)?;
    Ok(Reply::text(dump.out))
}
