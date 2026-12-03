//! Spatial questions answered with numbers: bounds, distances, ray casts
//! and intersections, all in world space with modifiers applied.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::lookup;
use crate::ops::look::{Bounds, bounds, pick_targets};
use crate::ops::util::{translation, update};
use crate::px::{Obj, Px, bpy, num};
use bmcp_proto::{MeasureAction, MeasureArgs, Reply};
use pyo3::prelude::*;
use pyo3::types::PyDict;

fn p3(v: &[f64]) -> String {
    format!("({}, {}, {})", num(v[0]), num(v[1]), num(v[2]))
}

fn depsgraph(py: Python<'_>) -> PyResult<Obj<'_>> {
    bpy(py)?
        .path("context")?
        .call_method0("evaluated_depsgraph_get")
}

fn one_bounds(py: Python<'_>, o: &Obj<'_>) -> Result<Bounds, OpErr> {
    bounds(py, std::slice::from_ref(o))?.ok_or_else(|| {
        invalid(format!(
            "'{}' has no bounds",
            o.string("name").unwrap_or_default()
        ))
    })
}

/// A BVH tree of the evaluated surface in world space, plus its vertices.
fn world_tree<'py>(
    py: Python<'py>,
    o: &Obj<'py>,
    dg: &Obj<'py>,
) -> Result<(Obj<'py>, Vec<f64>), OpErr> {
    let name = o.string("name")?;
    let bm = py.import("bmesh")?.getattr("new")?.call0()?;
    let built = (|| -> Result<(Obj<'py>, Vec<f64>), OpErr> {
        bm.call_method1("from_object", (o, dg)).map_err(|e| {
            invalid(format!(
                "'{name}' ({}) has no surface to measure: {}",
                o.string("type").unwrap_or_default(),
                describe(py, &e)
            ))
        })?;
        bm.call_method1("transform", (o.g("matrix_world")?,))?;
        let locals = PyDict::new(py);
        locals.set_item("bm", &bm)?;
        let coords: Vec<f64> = py
            .eval(c"[c for v in bm.verts for c in v.co]", Some(&locals), None)?
            .extract()?;
        if bm.g("faces")?.len()? == 0 {
            return Err(invalid(format!("'{name}' has no faces to measure")));
        }
        let tree = py
            .import("mathutils.bvhtree")?
            .getattr("BVHTree")?
            .call_method1("FromBMesh", (&bm,))?;
        Ok((tree, coords))
    })();
    let _ = bm.call_method0("free");
    built
}

/// Distance, the point it was measured from, the point on the surface.
type Closest = (f64, [f64; 3], [f64; 3]);

/// Closest approach from sampled points onto a surface.
fn nearest(tree: &Obj<'_>, coords: &[f64]) -> PyResult<Option<Closest>> {
    let n = coords.len() / 3;
    let step = (n / 20_000).max(1);
    let mut best: Option<Closest> = None;
    for i in (0..n).step_by(step) {
        let p = [coords[i * 3], coords[i * 3 + 1], coords[i * 3 + 2]];
        let hit = tree.call_method1("find_nearest", (p.to_vec(),))?;
        let loc = hit.get_item(0)?;
        if loc.is_none() {
            continue;
        }
        let d: f64 = hit.get_item(3)?.extract()?;
        if best.as_ref().is_none_or(|(bd, _, _)| d < *bd) {
            let q: Vec<f64> = loc.extract()?;
            best = Some((d, p, [q[0], q[1], q[2]]));
        }
    }
    Ok(best)
}

fn distance(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let objs = lookup::objects(py, &a.objects)?;
    if objs.len() != 2 {
        return Err(invalid(format!(
            "distance takes exactly two objects, got {}",
            objs.len()
        )));
    }
    let dg = depsgraph(py)?;
    let (na, nb) = (objs[0].string("name")?, objs[1].string("name")?);
    let (oa, ob) = (translation(&objs[0])?, translation(&objs[1])?);
    let origin_d =
        ((oa[0] - ob[0]).powi(2) + (oa[1] - ob[1]).powi(2) + (oa[2] - ob[2]).powi(2)).sqrt();
    let (ba, bb) = (one_bounds(py, &objs[0])?, one_bounds(py, &objs[1])?);
    let gap: Vec<f64> = (0..3)
        .map(|i| (ba.min[i] - bb.max[i]).max(bb.min[i] - ba.max[i]).max(0.0))
        .collect();
    let mut lines = vec![
        format!("{na} to {nb}"),
        format!(
            "origins: {} apart, offset {}",
            num(origin_d),
            p3(&[ob[0] - oa[0], ob[1] - oa[1], ob[2] - oa[2]])
        ),
        format!(
            "bounding boxes: gap {} (0 on an axis means they overlap there)",
            p3(&gap)
        ),
    ];
    match (world_tree(py, &objs[0], &dg), world_tree(py, &objs[1], &dg)) {
        (Ok((ta, ca)), Ok((tb, cb))) => {
            let touching = ta.call_method1("overlap", (&tb,))?.len()?;
            if touching > 0 {
                lines.push(format!(
                    "surfaces: intersecting ({touching} triangle pairs cross)"
                ));
            } else {
                let ab = nearest(&tb, &ca)?;
                let ba_ = nearest(&ta, &cb)?.map(|(d, from, to)| (d, to, from));
                let best = match (ab, ba_) {
                    (Some(x), Some(y)) => Some(if x.0 <= y.0 { x } else { y }),
                    (x, y) => x.or(y),
                };
                if let Some((d, on_a, on_b)) = best {
                    lines.push(format!(
                        "surfaces: {} apart at the closest point, {} on {na} and {} on {nb}",
                        num(d),
                        p3(&on_a),
                        p3(&on_b)
                    ));
                }
            }
        }
        (Err(e), _) | (_, Err(e)) => {
            let msg = match e {
                OpErr::Fail(f) => f.message,
                OpErr::Py(e) => describe(py, &e),
            };
            lines.push(format!("surfaces: not measured ({msg})"));
        }
    }
    Ok(Reply::text(lines.join("\n")))
}

fn raycast(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let origin = a
        .origin
        .ok_or_else(|| invalid("raycast needs origin [x, y, z]"))?;
    let d = a.direction.unwrap_or([0.0, 0.0, -1.0]);
    let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if len < 1e-12 {
        return Err(invalid("direction must not be zero"));
    }
    let dir = [d[0] / len, d[1] / len, d[2] / len];
    let dg = depsgraph(py)?;
    let hit = bpy(py)?
        .path("context.scene")?
        .call_method1("ray_cast", (&dg, origin.to_vec(), dir.to_vec()))?;
    if !hit.get_item(0)?.is_truthy()? {
        return Ok(Reply::text(format!(
            "No hit from {} along {}.",
            p3(&origin),
            p3(&dir)
        )));
    }
    let at: Vec<f64> = hit.get_item(1)?.extract()?;
    let normal: Vec<f64> = hit.get_item(2)?.extract()?;
    let dist =
        ((at[0] - origin[0]).powi(2) + (at[1] - origin[1]).powi(2) + (at[2] - origin[2]).powi(2))
            .sqrt();
    Ok(Reply::text(format!(
        "Hit {} at {}, {} from the origin, surface normal {}, face {}.",
        hit.get_item(4)?.string("name")?,
        p3(&at),
        num(dist),
        p3(&normal),
        hit.get_item(3)?.extract::<i64>()?
    )))
}

fn overlaps(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    let objs: Vec<Obj<'_>> = if a.objects.is_empty() {
        pick_targets(py, &[])?
            .into_iter()
            .filter(|o| o.string("type").is_ok_and(|t| t == "MESH"))
            .collect()
    } else {
        lookup::objects(py, &a.objects)?
    };
    if objs.len() < 2 {
        return Ok(Reply::text("Fewer than two objects: nothing can overlap."));
    }
    if objs.len() > 120 {
        return Err(invalid(format!(
            "{} objects is too many to compare pairwise; name the ones that matter",
            objs.len()
        )));
    }
    let dg = depsgraph(py)?;
    let names: Vec<String> = objs
        .iter()
        .map(|o| o.string("name"))
        .collect::<PyResult<_>>()?;
    let boxes: Vec<Bounds> = objs
        .iter()
        .map(|o| one_bounds(py, o))
        .collect::<Result<_, _>>()?;
    let mut trees: Vec<Option<Option<Obj<'_>>>> = vec![None; objs.len()];
    let mut found = Vec::new();
    let mut skipped = Vec::new();
    for i in 0..objs.len() {
        for j in i + 1..objs.len() {
            let apart = (0..3).any(|k| {
                boxes[i].min[k] > boxes[j].max[k] + 1e-6 || boxes[j].min[k] > boxes[i].max[k] + 1e-6
            });
            if apart {
                continue;
            }
            for k in [i, j] {
                if trees[k].is_none() {
                    let t = world_tree(py, &objs[k], &dg).ok().map(|(t, _)| t);
                    if t.is_none() && !skipped.contains(&names[k]) {
                        skipped.push(names[k].clone());
                    }
                    trees[k] = Some(t);
                }
            }
            if let (Some(Some(ta)), Some(Some(tb))) = (&trees[i], &trees[j]) {
                let n = ta.call_method1("overlap", (tb,))?.len()?;
                if n > 0 {
                    found.push(format!(
                        "{} x {}: {n} triangle pairs cross",
                        names[i], names[j]
                    ));
                }
            }
        }
    }
    let mut text = if found.is_empty() {
        format!("No intersecting surfaces among {} objects.", objs.len())
    } else {
        format!(
            "{} intersecting pair(s) among {} objects:\n{}",
            found.len(),
            objs.len(),
            found.join("\n")
        )
    };
    text.push_str("\nAn object entirely inside another does not count: only crossing surfaces do.");
    if !skipped.is_empty() {
        text.push_str(&format!(
            "\nNot checked (no surface): {}.",
            skipped.join(", ")
        ));
    }
    Ok(Reply::text(text))
}

pub fn run(py: Python<'_>, a: &MeasureArgs) -> OpResult {
    update(py);
    match a.action {
        MeasureAction::Bounds => {
            let objs = if a.objects.is_empty() {
                pick_targets(py, &[])?
            } else {
                lookup::objects(py, &a.objects)?
            };
            if objs.is_empty() {
                return Ok(Reply::text("No visible objects."));
            }
            let mut lines = Vec::new();
            for o in objs.iter().take(200) {
                let b = one_bounds(py, o)?;
                lines.push(format!(
                    "{}: min {} max {} size {}",
                    o.string("name")?,
                    p3(&b.min),
                    p3(&b.max),
                    p3(&b.size())
                ));
            }
            if objs.len() > 1 {
                let all = bounds(py, &objs)?.unwrap();
                lines.push(format!(
                    "all {}: min {} max {} size {} centre {}",
                    objs.len(),
                    p3(&all.min),
                    p3(&all.max),
                    p3(&all.size()),
                    p3(&all.center())
                ));
            }
            Ok(Reply::text(lines.join("\n")))
        }
        MeasureAction::Distance => distance(py, a),
        MeasureAction::Raycast => raycast(py, a),
        MeasureAction::Overlaps => overlaps(py, a),
    }
}
