//! scene: the inventory columns (matrix, props, light, cam, tris, inst) and
//! the listing of evaluated instance occurrences.

use crate::error::OpResult;
use crate::lookup::{by_name, glob};
use crate::ops::inventory::{
    Census, census, each_occurrence, idprop_json, instancing, persistent_id,
};
use crate::ops::measure::r6;
use crate::ops::scene::mesh_counts;
use crate::px::{Obj, Px, bpy, num};
use crate::rna::floats;
use bmcp_proto::{Reply, SceneArgs};
use pyo3::prelude::*;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Object types that can have triangles of their own.
const GEOMETRY: &[&str] = &[
    "MESH",
    "CURVE",
    "SURFACE",
    "FONT",
    "META",
    "CURVES",
    "POINTCLOUD",
    "VOLUME",
];

/// Columns that also come back as structured data.
pub const RICH: &[&str] = &["matrix", "props", "light", "cam", "tris", "inst"];

/// Most instance rows one call returns; page on with offset.
const MAX_ROWS: usize = 1000;

fn list(v: &[f64]) -> String {
    format!(
        "({})",
        v.iter().map(|x| num(*x)).collect::<Vec<_>>().join(", ")
    )
}

fn matrix_json(m: &[Vec<f64>]) -> Value {
    Value::Array(
        m.iter()
            .map(|row| Value::Array(row.iter().map(|v| r6(*v)).collect()))
            .collect(),
    )
}

/// The rich columns asked for, with what they need computed once per call.
pub struct Columns {
    want: Vec<&'static str>,
    census: Option<Census>,
}

impl Columns {
    /// None when no rich column is asked for.
    pub fn new(py: Python<'_>, fields: &[String]) -> PyResult<Option<Self>> {
        let want: Vec<&'static str> = RICH
            .iter()
            .copied()
            .filter(|c| fields.iter().any(|f| f.eq_ignore_ascii_case(c)))
            .collect();
        if want.is_empty() {
            return Ok(None);
        }
        let census = if want.contains(&"tris") || want.contains(&"inst") {
            Some(census(py)?)
        } else {
            None
        };
        Ok(Some(Self { want, census }))
    }

    /// Text parts and structured values of one object.
    pub fn row(&self, o: &Obj<'_>) -> PyResult<(Vec<String>, Map<String, Value>)> {
        let mut parts = Vec::new();
        let mut data = Map::new();
        data.insert("name".into(), json!(o.string("name")?));
        data.insert("type".into(), json!(o.string("type")?));
        let name = o.string("name")?;
        let weight = self.census.as_ref().and_then(|c| c.objects.get(&name));
        for col in &self.want {
            match *col {
                "matrix" => {
                    let m: Vec<Vec<f64>> = o.g("matrix_world")?.extract()?;
                    let rows: Vec<String> = m.iter().map(|r| list(r)).collect();
                    parts.push(format!("matrix [{}]", rows.join(" ")));
                    data.insert("matrix".into(), matrix_json(&m));
                }
                "props" => {
                    let mut props = Map::new();
                    for key in o.call_method0("keys")?.each()? {
                        let k: String = key.extract()?;
                        // The bridge's own bookkeeping (object proxy).
                        if k.starts_with("_bmcp_") {
                            continue;
                        }
                        props.insert(k.clone(), idprop_json(&o.get_item(&k)?));
                    }
                    if !props.is_empty() {
                        parts.push(format!("props {}", Value::Object(props.clone())));
                    }
                    data.insert("props".into(), Value::Object(props));
                }
                "light" => {
                    if o.string("type")? == "LIGHT"
                        && let Some(l) = o.opt("data")?
                    {
                        let (text, value) = light(&l)?;
                        parts.push(text);
                        data.insert("light".into(), value);
                    }
                }
                "cam" => {
                    if o.string("type")? == "CAMERA"
                        && let Some(c) = o.opt("data")?
                    {
                        let (text, value) = camera(&c)?;
                        parts.push(text);
                        data.insert("cam".into(), value);
                    }
                }
                "tris" => match weight {
                    // Empties, lights and cameras have no triangles to show.
                    Some(w)
                        if w.own_tris == 0 && !GEOMETRY.contains(&o.string("type")?.as_str()) => {}
                    Some(w) => {
                        parts.push(format!("{}t eval", w.own_tris));
                        data.insert("tris".into(), json!(w.own_tris));
                        data.insert("tris_evaluated".into(), json!(true));
                    }
                    // Not evaluated (hidden): the base mesh is all we know.
                    None => {
                        if o.string("type")? == "MESH"
                            && let Some(m) = o.opt("data")?
                        {
                            let t = mesh_counts(&m)?.2;
                            parts.push(format!("{t}t base (not evaluated: hidden)"));
                            data.insert("tris".into(), json!(t));
                            data.insert("tris_evaluated".into(), json!(false));
                        }
                    }
                },
                "inst" => {
                    let how = instancing(o)?;
                    let (count, tris) = weight
                        .map(|w| (w.instances, w.instanced_tris))
                        .unwrap_or((0, 0));
                    if how.is_some() || count > 0 {
                        let (kind, coll) = how.unwrap_or(("other", None));
                        parts.push(format!(
                            "inst {kind}{} x{count} ({tris}t)",
                            coll.as_ref().map(|c| format!(" {c}")).unwrap_or_default()
                        ));
                        data.insert(
                            "inst".into(),
                            json!({"type": kind, "collection": coll, "count": count, "tris": tris}),
                        );
                    }
                }
                _ => {}
            }
        }
        Ok((parts, data))
    }
}

/// Light settings as text and JSON: type, power (W, or W/m2 for a sun),
/// colour, temperature when used, and size.
fn light(l: &Obj<'_>) -> PyResult<(String, Value)> {
    let kind = l.string("type")?;
    let energy = l.f("energy")?;
    let unit = if kind == "SUN" { "W/m2" } else { "W" };
    let color = floats(&l.g("color")?).unwrap_or_default();
    let temperature = if l
        .getattr("use_temperature")
        .and_then(|v| v.is_truthy())
        .unwrap_or(false)
    {
        Some(l.f("temperature")?)
    } else {
        None
    };
    let mut v = json!({
        "type": kind,
        "power": r6(energy),
        "unit": unit,
        "color": color.iter().map(|c| r6(*c)).collect::<Vec<_>>(),
        "temperature": temperature.map(r6),
    });
    let mut text = format!("light {kind} {} {unit} color {}", num(energy), list(&color));
    if let Some(k) = temperature {
        text.push_str(&format!(" {} K", num(k)));
    }
    match kind.as_str() {
        "POINT" | "SPOT" => {
            let r = l.f("shadow_soft_size")?;
            v["radius"] = r6(r);
            text.push_str(&format!(" radius {}", num(r)));
            if kind == "SPOT" {
                let cone = l.f("spot_size")?.to_degrees();
                let blend = l.f("spot_blend")?;
                v["spot_size_deg"] = r6(cone);
                v["spot_blend"] = r6(blend);
                text.push_str(&format!(" cone {} deg blend {}", num(cone), num(blend)));
            }
        }
        "AREA" => {
            let shape = l.string("shape")?;
            let x = l.f("size")?;
            let size = if matches!(shape.as_str(), "RECTANGLE" | "ELLIPSE") {
                vec![x, l.f("size_y")?]
            } else {
                vec![x]
            };
            v["shape"] = json!(shape);
            v["size"] = json!(size.iter().map(|s| r6(*s)).collect::<Vec<_>>());
            text.push_str(&format!(
                " {shape} {}",
                size.iter().map(|s| num(*s)).collect::<Vec<_>>().join(" x ")
            ));
        }
        "SUN" => {
            let angle = l.f("angle")?.to_degrees();
            v["angle_deg"] = r6(angle);
            text.push_str(&format!(" angle {} deg", num(angle)));
        }
        _ => {}
    }
    if let Ok(exposure) = l.f("exposure")
        && exposure != 0.0
    {
        v["exposure"] = r6(exposure);
        text.push_str(&format!(" exposure {}", num(exposure)));
    }
    Ok((text, v))
}

/// Camera settings as text and JSON: type, lens or ortho scale, sensor,
/// shift and clipping.
fn camera(c: &Obj<'_>) -> PyResult<(String, Value)> {
    let kind = c.string("type")?;
    let sensor = [c.f("sensor_width")?, c.f("sensor_height")?];
    let fit = c.string("sensor_fit")?;
    let shift = [c.f("shift_x")?, c.f("shift_y")?];
    let clip = [c.f("clip_start")?, c.f("clip_end")?];
    let mut v = json!({
        "type": kind,
        "sensor": [r6(sensor[0]), r6(sensor[1])],
        "sensor_fit": fit,
        "shift": [r6(shift[0]), r6(shift[1])],
        "clip": [r6(clip[0]), r6(clip[1])],
    });
    let optics = match kind.as_str() {
        "ORTHO" => {
            let s = c.f("ortho_scale")?;
            v["ortho_scale"] = r6(s);
            format!("ortho scale {}", num(s))
        }
        "PANO" => {
            let p = c.string("panorama_type")?;
            v["panorama_type"] = json!(p);
            format!("pano {p}")
        }
        _ => {
            let lens = c.f("lens")?;
            let fov = c.f("angle")?.to_degrees();
            v["lens"] = r6(lens);
            v["fov_deg"] = r6(fov);
            format!("{} mm (fov {} deg)", num(lens), num(fov))
        }
    };
    let text = format!(
        "cam {kind} {optics} sensor {}x{} {fit} shift ({}, {}) clip {}-{}",
        num(sensor[0]),
        num(sensor[1]),
        num(shift[0]),
        num(shift[1]),
        num(clip[0]),
        num(clip[1])
    );
    Ok((text, v))
}

/// scene with instances=true: the evaluated instance occurrences, paged.
pub fn instances(py: Python<'_>, a: &SceneArgs) -> OpResult {
    let limit = a.limit.unwrap_or(100).clamp(1, MAX_ROWS);
    let members: Option<HashSet<String>> = match &a.collection {
        Some(c) => Some(
            by_name(&bpy(py)?.path("data.collections")?, "collection", c)?
                .g("all_objects")?
                .each()?
                .iter()
                .map(|o| o.string("name"))
                .collect::<PyResult<_>>()?,
        ),
        None => None,
    };
    let mut total = 0usize;
    let mut rows: Vec<Map<String, Value>> = Vec::new();
    let mut per_instancer: BTreeMap<String, u64> = BTreeMap::new();
    each_occurrence(py, |inst, occ| {
        if !occ.instance {
            return Ok(());
        }
        if members.as_ref().is_some_and(|m| !m.contains(&occ.owner)) {
            return Ok(());
        }
        if let Some(p) = &a.name
            && !glob(p, &occ.owner)
            && !occ.prototype.as_deref().is_some_and(|x| glob(p, x))
        {
            return Ok(());
        }
        let index = total;
        total += 1;
        *per_instancer.entry(occ.owner.clone()).or_default() += 1;
        if index >= a.offset && rows.len() < limit {
            let m: Vec<Vec<f64>> = inst.g("matrix_world")?.extract()?;
            let mut row = Map::new();
            row.insert("index".into(), json!(index));
            row.insert("instancer".into(), json!(occ.owner));
            row.insert("prototype".into(), json!(occ.prototype));
            row.insert("object_type".into(), json!(occ.kind));
            row.insert("matrix".into(), matrix_json(&m));
            row.insert("persistent_id".into(), json!(persistent_id(inst)));
            rows.push(row);
        }
        Ok(())
    })?;
    // How each instancer places its instances, looked up on the originals.
    let objects = bpy(py)?.path("data.objects")?;
    let mut how: HashMap<String, (Option<&'static str>, Option<String>)> = HashMap::new();
    for row in &mut rows {
        let owner = row["instancer"].as_str().unwrap_or_default().to_string();
        if !how.contains_key(&owner) {
            let o = objects.call_method1("get", (owner.as_str(),))?;
            let found = if o.is_none() { None } else { instancing(&o)? };
            how.insert(
                owner.clone(),
                (found.as_ref().map(|f| f.0), found.and_then(|f| f.1)),
            );
        }
        let (kind, coll) = &how[&owner];
        row.insert("type".into(), json!(kind));
        row.insert("collection".into(), json!(coll));
    }

    let mut out = if total == 0 {
        "instances: none match\n".to_string()
    } else if rows.is_empty() {
        format!(
            "instances: offset {} is past the last of {total}\n",
            a.offset
        )
    } else {
        format!(
            "instances {}-{} of {total} from {} instancer(s):\n",
            (a.offset + 1).min(total),
            a.offset + rows.len(),
            per_instancer.len()
        )
    };
    if a.limit.is_some_and(|l| l > MAX_ROWS) {
        out.push_str(&format!("(limit capped at {MAX_ROWS}; page with offset)\n"));
    }
    let mut counts: Vec<(&String, &u64)> = per_instancer.iter().collect();
    counts.sort_by(|x, y| y.1.cmp(x.1).then(x.0.cmp(y.0)));
    if counts.len() > 1 {
        let shown: Vec<String> = counts
            .iter()
            .take(20)
            .map(|(n, c)| format!("{n} x{c}"))
            .collect();
        out.push_str(&format!(
            "by instancer: {}{}\n",
            shown.join(", "),
            if counts.len() > 20 { ", ..." } else { "" }
        ));
    }
    for row in &rows {
        let m = &row["matrix"];
        let loc: Vec<f64> = (0..3).map(|r| m[r][3].as_f64().unwrap_or(0.0)).collect();
        out.push_str(&format!(
            "{} > {}{}  loc {}  id {}\n",
            row["instancer"].as_str().unwrap_or_default(),
            row["prototype"].as_str().unwrap_or("(geometry)"),
            row["collection"]
                .as_str()
                .map(|c| format!("  collection {c}"))
                .unwrap_or_default(),
            list(&loc),
            row["persistent_id"]
        ));
    }
    if a.offset + rows.len() < total {
        out.push_str(&format!(
            "... {} more (use offset={})\n",
            total - a.offset - rows.len(),
            a.offset + rows.len()
        ));
    }
    Ok(Reply {
        text: out,
        data: Some(json!({
            "total": total,
            "offset": a.offset,
            "limit": limit,
            "instancers": per_instancer,
            "instances": rows,
        })),
        ..Default::default()
    })
}
