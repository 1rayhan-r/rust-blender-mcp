//! The splines and profile asked for by object create kind=curve, read and
//! checked before anything is built.

use serde_json::{Map, Value};

pub type P3 = [f64; 3];

/// One spline to build.
#[derive(Debug, Clone, PartialEq)]
pub struct SplineSpec {
    /// POLY, BEZIER or NURBS.
    pub kind: String,
    pub points: Vec<P3>,
    pub closed: bool,
    /// BEZIER only: one handle per point, else automatic handles.
    pub handles_left: Option<Vec<P3>>,
    pub handles_right: Option<Vec<P3>>,
    /// One value per point.
    pub radius: Option<Vec<f64>>,
    /// One value per point, in degrees.
    pub tilt: Option<Vec<f64>>,
}

/// What sweeps along the splines.
#[derive(Debug, Clone, PartialEq)]
pub enum Profile {
    /// A curve object used as the bevel object.
    Object(String),
    /// A round bevel of this depth (metres).
    Depth(f64),
}

/// Everything a curve create takes out of options; the rest are curve
/// properties.
#[derive(Debug, Clone, PartialEq)]
pub struct CurveSpec {
    pub splines: Vec<SplineSpec>,
    pub profile: Option<Profile>,
    pub replace: bool,
}

const SPLINE_KEYS: &[&str] = &[
    "points",
    "type",
    "closed",
    "handles_left",
    "handles_right",
    "radius",
    "tilt",
];

fn point(p: &Value, what: &str) -> Result<P3, String> {
    let f: Vec<f64> = p
        .as_array()
        .map(|v| v.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    let ok = p.as_array().is_some_and(|v| v.len() == f.len());
    match f.as_slice() {
        [x, y] if ok => Ok([*x, *y, 0.0]),
        [x, y, z] if ok => Ok([*x, *y, *z]),
        _ => Err(format!("{what}: each point is [x, y, z], got {p}")),
    }
}

fn points(v: &Value, what: &str) -> Result<Vec<P3>, String> {
    let items = v
        .as_array()
        .ok_or_else(|| format!("{what}: a list of [x, y, z] points"))?;
    let pts: Vec<P3> = items
        .iter()
        .map(|p| point(p, what))
        .collect::<Result<_, _>>()?;
    if pts.iter().flatten().any(|c| !c.is_finite()) {
        return Err(format!("{what}: coordinates must be finite"));
    }
    Ok(pts)
}

fn kind(v: Option<&Value>, default: &str, what: &str) -> Result<String, String> {
    let t = match v {
        None => default.to_string(),
        Some(Value::String(t)) => t.trim().to_uppercase(),
        Some(other) => return Err(format!("{what}: POLY, BEZIER or NURBS, got {other}")),
    };
    if matches!(t.as_str(), "POLY" | "BEZIER" | "NURBS") {
        Ok(t)
    } else {
        Err(format!("unknown {what} '{t}' (POLY, BEZIER or NURBS)"))
    }
}

fn flag(v: Option<&Value>, default: bool, what: &str) -> Result<bool, String> {
    match v {
        None => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(other) => Err(format!("{what}: true or false, got {other}")),
    }
}

/// A number for every point, or one per point.
fn per_point(v: Option<&Value>, n: usize, what: &str) -> Result<Option<Vec<f64>>, String> {
    let vals = match v {
        None => return Ok(None),
        Some(Value::Number(x)) => vec![x.as_f64().unwrap_or(f64::NAN); n],
        Some(Value::Array(items)) => {
            let vals: Vec<f64> = items.iter().filter_map(Value::as_f64).collect();
            if vals.len() != items.len() || vals.len() != n {
                return Err(format!(
                    "{what}: one number for all points or one per point ({n}), got {} value(s)",
                    items.len()
                ));
            }
            vals
        }
        Some(other) => {
            return Err(format!(
                "{what}: a number or a list of numbers, got {other}"
            ));
        }
    };
    if vals.iter().any(|x| !x.is_finite()) {
        return Err(format!("{what}: values must be finite"));
    }
    Ok(Some(vals))
}

fn spline(
    s: &Value,
    i: usize,
    default_kind: &str,
    default_closed: bool,
) -> Result<SplineSpec, String> {
    let at = format!("options.splines[{i}]");
    let Some(obj) = s.as_object() else {
        return Err(format!(
            "{at}: an object {{points, type, closed, handles_left, handles_right, radius, tilt}}"
        ));
    };
    if let Some(k) = obj.keys().find(|k| !SPLINE_KEYS.contains(&k.as_str())) {
        return Err(format!(
            "{at}: unknown key '{k}' (keys: {})",
            SPLINE_KEYS.join(", ")
        ));
    }
    let pts = points(
        obj.get("points")
            .ok_or_else(|| format!("{at}.points: a list of [x, y, z] points"))?,
        &format!("{at}.points"),
    )?;
    if pts.len() < 2 {
        return Err(format!("{at}.points: a spline needs at least two points"));
    }
    let kind = kind(obj.get("type"), default_kind, &format!("{at}.type"))?;
    let closed = flag(obj.get("closed"), default_closed, &format!("{at}.closed"))?;
    let mut handles = [None, None];
    for (slot, key) in handles.iter_mut().zip(["handles_left", "handles_right"]) {
        if let Some(v) = obj.get(key) {
            if kind != "BEZIER" {
                return Err(format!("{at}.{key}: handles only apply to BEZIER splines"));
            }
            let h = points(v, &format!("{at}.{key}"))?;
            if h.len() != pts.len() {
                return Err(format!(
                    "{at}.{key}: {} handle(s) for {} point(s): give one per point",
                    h.len(),
                    pts.len()
                ));
            }
            *slot = Some(h);
        }
    }
    let [handles_left, handles_right] = handles;
    let radius = per_point(obj.get("radius"), pts.len(), &format!("{at}.radius"))?;
    if radius.as_ref().is_some_and(|r| r.iter().any(|x| *x < 0.0)) {
        return Err(format!("{at}.radius: radii cannot be negative"));
    }
    Ok(SplineSpec {
        kind,
        closed,
        handles_left,
        handles_right,
        radius,
        tilt: per_point(obj.get("tilt"), pts.len(), &format!("{at}.tilt"))?,
        points: pts,
    })
}

/// Takes points or splines, spline_type, closed, profile and replace out
/// of `opts`, leaving the curve properties.
pub fn parse(opts: &mut Map<String, Value>) -> Result<CurveSpec, String> {
    let default_kind = kind(
        opts.remove("spline_type").as_ref(),
        "POLY",
        "options.spline_type",
    )?;
    let closed = flag(opts.remove("closed").as_ref(), false, "options.closed")?;
    let replace = flag(opts.remove("replace").as_ref(), false, "options.replace")?;
    let splines = match (opts.remove("points"), opts.remove("splines")) {
        (Some(_), Some(_)) => {
            return Err(
                "give options.points (one spline) or options.splines (several), not both".into(),
            );
        }
        (Some(p), None) => {
            let pts = points(&p, "options.points")?;
            if pts.len() < 2 {
                return Err("options.points: a curve needs at least two points".into());
            }
            vec![SplineSpec {
                kind: default_kind,
                points: pts,
                closed,
                handles_left: None,
                handles_right: None,
                radius: None,
                tilt: None,
            }]
        }
        (None, Some(Value::Array(items))) if !items.is_empty() => items
            .iter()
            .enumerate()
            .map(|(i, s)| spline(s, i, &default_kind, closed))
            .collect::<Result<_, _>>()?,
        (None, Some(_)) => {
            return Err("options.splines: a non-empty list of {points, type, closed, ...}".into());
        }
        (None, None) => {
            return Err("a curve needs options.points or options.splines".into());
        }
    };
    let profile = match opts.remove("profile") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) if !name.trim().is_empty() => {
            Some(Profile::Object(name.trim().to_string()))
        }
        Some(Value::Number(d)) => match d.as_f64() {
            Some(d) if d.is_finite() && d >= 0.0 => Some(Profile::Depth(d)),
            _ => return Err("options.profile: a depth must be 0 or more metres".into()),
        },
        Some(other) => {
            return Err(format!(
                "options.profile: the name of a curve object to sweep, or a round bevel depth in metres, got {other}"
            ));
        }
    };
    Ok(CurveSpec {
        splines,
        profile,
        replace,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn opts(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn single_spline_options_still_work() {
        let mut o = opts(
            json!({"points": [[0, 0], [1, 0, 2]], "spline_type": "nurbs",
                                "closed": true, "bevel_depth": 0.1}),
        );
        let c = parse(&mut o).unwrap();
        assert_eq!(c.splines.len(), 1);
        let s = &c.splines[0];
        assert_eq!((s.kind.as_str(), s.closed), ("NURBS", true));
        assert_eq!(s.points, vec![[0.0, 0.0, 0.0], [1.0, 0.0, 2.0]]);
        assert!(!c.replace && c.profile.is_none());
        // Only the curve properties are left.
        assert_eq!(o.keys().collect::<Vec<_>>(), vec!["bevel_depth"]);
    }

    #[test]
    fn several_splines_with_handles_radius_and_tilt() {
        let mut o = opts(json!({
            "spline_type": "BEZIER",
            "splines": [
                {"points": [[0, 0, 0], [2, 0, 0]], "handles_left": [[-1, 0, 0], [1, 0, 0]],
                 "handles_right": [[1, 0, 0], [3, 0, 0]], "radius": [1, 0.5], "tilt": 45},
                {"points": [[0, 1, 0], [1, 1, 0], [1, 2, 0]], "type": "poly", "closed": true}
            ],
            "profile": "Kerb_Profile",
            "replace": true
        }));
        let c = parse(&mut o).unwrap();
        assert!(o.is_empty());
        assert!(c.replace);
        assert_eq!(c.profile, Some(Profile::Object("Kerb_Profile".into())));
        let (a, b) = (&c.splines[0], &c.splines[1]);
        assert_eq!(a.kind, "BEZIER");
        assert_eq!(a.radius, Some(vec![1.0, 0.5]));
        assert_eq!(a.tilt, Some(vec![45.0, 45.0]));
        assert_eq!(a.handles_right.as_ref().unwrap()[1], [3.0, 0.0, 0.0]);
        assert_eq!(
            (b.kind.as_str(), b.closed, b.points.len()),
            ("POLY", true, 3)
        );
        let mut d = opts(json!({"points": [[0, 0, 0], [1, 0, 0]], "profile": 0.05}));
        assert_eq!(parse(&mut d).unwrap().profile, Some(Profile::Depth(0.05)));
    }

    #[test]
    fn bad_splines_name_what_is_wrong() {
        let err = |v: Value| parse(&mut opts(v)).unwrap_err();
        assert!(err(json!({"splines": [{"points": [[0, 0, 0]]}]})).contains("at least two points"));
        assert!(
            err(json!({"splines": [{"points": [[0, 0, 0], [1, 0, 0]],
                                    "handles_left": [[0, 0, 0]], "type": "BEZIER"}]}))
            .contains("1 handle(s) for 2 point(s)")
        );
        assert!(
            err(json!({"splines": [{"points": [[0, 0, 0], [1, 0, 0]],
                                    "handles_left": [[0, 0, 0], [1, 0, 0]]}]}))
            .contains("only apply to BEZIER")
        );
        assert!(
            err(json!({"splines": [{"points": [[0, 0, 0], [1, 0, 0]], "radius": [1, 2, 3]}]}))
                .contains("one per point (2)")
        );
        assert!(
            err(json!({"splines": [{"points": [[0, 0, 0], [1, 0, 0]], "width": 2}]}))
                .contains("unknown key 'width'")
        );
        assert!(
            err(json!({"splines": [{"points": [[0, 0, 0], [1, 0, 0]], "type": "arc"}]}))
                .contains("POLY, BEZIER or NURBS")
        );
        assert!(err(json!({"points": [[0, 0], [1, 1]], "splines": []})).contains("not both"));
        assert!(err(json!({"splines": []})).contains("non-empty"));
        assert!(err(json!({"points": [[0, 0], [1, 1]], "profile": -1})).contains("0 or more"));
        assert!(err(json!({"points": [[0, 0], [1, "a"]]})).contains("[x, y, z]"));
    }
}
