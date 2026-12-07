//! Small helpers that keep bpy access through PyO3 readable.

use pyo3::buffer::PyBuffer;
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyDict};

pub type Obj<'py> = Bound<'py, PyAny>;

pub trait Px<'py> {
    /// getattr
    fn g(&self, name: &str) -> PyResult<Obj<'py>>;
    /// getattr along a dotted path
    fn path(&self, dotted: &str) -> PyResult<Obj<'py>>;
    /// getattr, mapping Python None to Rust None
    fn opt(&self, name: &str) -> PyResult<Option<Obj<'py>>>;
    fn string(&self, name: &str) -> PyResult<String>;
    fn f(&self, name: &str) -> PyResult<f64>;
    fn i(&self, name: &str) -> PyResult<i64>;
    fn b(&self, name: &str) -> PyResult<bool>;
    /// Collects an iterable into a Vec.
    fn each(&self) -> PyResult<Vec<Obj<'py>>>;
    /// Calls a method with keyword arguments only.
    fn kw(&self, name: &str, kwargs: &Bound<'py, PyDict>) -> PyResult<Obj<'py>>;
    fn type_name(&self) -> String;
}

impl<'py> Px<'py> for Obj<'py> {
    fn g(&self, name: &str) -> PyResult<Obj<'py>> {
        self.getattr(name)
    }
    fn path(&self, dotted: &str) -> PyResult<Obj<'py>> {
        let mut cur = self.clone();
        for part in dotted.split('.') {
            cur = cur.getattr(part)?;
        }
        Ok(cur)
    }
    fn opt(&self, name: &str) -> PyResult<Option<Obj<'py>>> {
        let v = self.getattr(name)?;
        Ok(if v.is_none() { None } else { Some(v) })
    }
    fn string(&self, name: &str) -> PyResult<String> {
        self.getattr(name)?.extract()
    }
    fn f(&self, name: &str) -> PyResult<f64> {
        self.getattr(name)?.extract()
    }
    fn i(&self, name: &str) -> PyResult<i64> {
        self.getattr(name)?.extract()
    }
    fn b(&self, name: &str) -> PyResult<bool> {
        self.getattr(name)?.extract()
    }
    fn each(&self) -> PyResult<Vec<Obj<'py>>> {
        self.try_iter()?.collect()
    }
    fn kw(&self, name: &str, kwargs: &Bound<'py, PyDict>) -> PyResult<Obj<'py>> {
        self.call_method(name, (), Some(kwargs))
    }
    fn type_name(&self) -> String {
        self.get_type()
            .name()
            .map(|n| n.to_string())
            .unwrap_or_default()
    }
}

pub fn bpy(py: Python<'_>) -> PyResult<Obj<'_>> {
    Ok(py.import("bpy")?.into_any())
}

/// Builds a kwargs dict from pairs.
#[macro_export]
macro_rules! kwargs {
    ($py:expr $(, $k:literal => $v:expr)* $(,)?) => {{
        let d = pyo3::types::PyDict::new($py);
        $( d.set_item($k, $v)?; )*
        d
    }};
}

fn memoryview<'py>(obj: &Obj<'py>, fmt: &str) -> PyResult<Obj<'py>> {
    let py = obj.py();
    py.import("builtins")?
        .getattr("memoryview")?
        .call1((obj,))?
        .call_method1("cast", (fmt,))
}

/// Reads a whole property of a bpy collection in one call (no per-item Python).
/// fmt is the struct format of one element: "f", "i", "?" ...
fn foreach_get_raw<T: bytemuck::Pod>(
    coll: &Obj<'_>,
    attr: &str,
    n: usize,
    fmt: &str,
) -> PyResult<Vec<T>> {
    let py = coll.py();
    let mut out: Vec<T> = vec![T::zeroed(); n];
    if n == 0 {
        return Ok(out);
    }
    let ba = PyByteArray::new_with(py, n * size_of::<T>(), |_| Ok(()))?;
    let mv = memoryview(ba.as_any(), fmt)?;
    let res = coll.call_method1("foreach_get", (attr, &mv));
    mv.call_method0("release")?;
    res?;
    let buf = PyBuffer::<u8>::get(ba.as_any())?;
    buf.copy_to_slice(py, bytemuck::cast_slice_mut(&mut out))?;
    Ok(out)
}

pub fn foreach_get_f32(coll: &Obj<'_>, attr: &str, n: usize) -> PyResult<Vec<f32>> {
    foreach_get_raw(coll, attr, n, "f")
}

/// Mesh index properties are unsigned in Blender while most other ints are
/// signed, and a mismatch is rejected, so remember which format each
/// property takes.
fn int_format(attr: &str, first_try: bool) -> &'static str {
    const UNSIGNED: &[&str] = &[
        "loop_total",
        "loop_start",
        "vertex_index",
        "edge_index",
        "vertices",
        "material_index",
    ];
    if UNSIGNED.contains(&attr) == first_try {
        "I"
    } else {
        "i"
    }
}

pub fn foreach_get_i32(coll: &Obj<'_>, attr: &str, n: usize) -> PyResult<Vec<i32>> {
    foreach_get_raw(coll, attr, n, int_format(attr, true))
        .or_else(|_| foreach_get_raw(coll, attr, n, int_format(attr, false)))
}

/// 16-bit integer properties (the custom normal attribute of a mesh).
pub fn foreach_get_i16(coll: &Obj<'_>, attr: &str, n: usize) -> PyResult<Vec<i16>> {
    foreach_get_raw(coll, attr, n, "h")
}

pub fn foreach_get_bool(coll: &Obj<'_>, attr: &str, n: usize) -> PyResult<Vec<u8>> {
    foreach_get_raw(coll, attr, n, "?")
}

fn foreach_set_raw<T: bytemuck::Pod>(
    coll: &Obj<'_>,
    attr: &str,
    data: &[T],
    fmt: &str,
) -> PyResult<()> {
    if data.is_empty() {
        return Ok(());
    }
    let py = coll.py();
    let bytes = PyBytes::new(py, bytemuck::cast_slice(data));
    let mv = memoryview(bytes.as_any(), fmt)?;
    let res = coll.call_method1("foreach_set", (attr, &mv));
    mv.call_method0("release")?;
    res.map(|_| ())
}

pub fn foreach_set_f32(coll: &Obj<'_>, attr: &str, data: &[f32]) -> PyResult<()> {
    foreach_set_raw(coll, attr, data, "f")
}

pub fn foreach_set_i32(coll: &Obj<'_>, attr: &str, data: &[i32]) -> PyResult<()> {
    foreach_set_raw(coll, attr, data, int_format(attr, true))
        .or_else(|_| foreach_set_raw(coll, attr, data, int_format(attr, false)))
}

pub fn foreach_set_bool(coll: &Obj<'_>, attr: &str, data: &[u8]) -> PyResult<()> {
    foreach_set_raw(coll, attr, data, "?")
}

/// Trims floats for compact, stable text output.
pub fn num(v: f64) -> String {
    if !v.is_finite() {
        return v.to_string();
    }
    let r = (v * 1000.0).round() / 1000.0;
    if r == 0.0 {
        return "0".into();
    }
    let s = format!("{r:.3}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

pub fn vec3(v: [f32; 3]) -> String {
    format!(
        "({}, {}, {})",
        num(v[0] as f64),
        num(v[1] as f64),
        num(v[2] as f64)
    )
}

/// Temporary property changes, undone in reverse order by restore().
#[derive(Default)]
pub struct Saved<'py> {
    items: Vec<(Obj<'py>, String, Obj<'py>)>,
}

impl<'py> Saved<'py> {
    fn previous_value(target: &Obj<'py>, attr: &str) -> PyResult<Obj<'py>> {
        let old = target.getattr(attr)?;
        // Vectors and similar are views onto the property: keep a detached
        // copy. Never copy anything else: on a datablock, copy() duplicates it.
        Ok(match old.type_name().as_str() {
            "Vector" | "Color" | "Euler" | "Quaternion" | "Matrix" => old.call_method0("copy")?,
            "bpy_prop_array" => old
                .py()
                .import("builtins")?
                .getattr("tuple")?
                .call1((&old,))?,
            _ => old,
        })
    }

    /// Remember a property that another RNA setter may change as a side effect.
    pub fn remember(&mut self, target: &Obj<'py>, attr: &str) -> PyResult<()> {
        let old = Self::previous_value(target, attr)?;
        self.items.push((target.clone(), attr.to_string(), old));
        Ok(())
    }

    pub fn set<V: IntoPyObject<'py>>(
        &mut self,
        target: &Obj<'py>,
        attr: &str,
        value: V,
    ) -> PyResult<()> {
        let old = Self::previous_value(target, attr)?;
        target.setattr(attr, value)?;
        self.items.push((target.clone(), attr.to_string(), old));
        Ok(())
    }

    /// Like set, but silently skips properties this Blender does not have.
    pub fn try_set<V: IntoPyObject<'py>>(&mut self, target: &Obj<'py>, attr: &str, value: V) {
        let _ = self.set(target, attr, value);
    }

    pub fn restore(self) {
        for (target, attr, old) in self.items.into_iter().rev() {
            let _ = target.setattr(attr.as_str(), old);
        }
    }
}

/// JSON value to a Python object (arrays become lists).
pub fn json_to_py<'py>(py: Python<'py>, v: &serde_json::Value) -> PyResult<Obj<'py>> {
    use pyo3::types::PyList;
    use serde_json::Value;
    Ok(match v {
        Value::Null => py.None().into_bound(py),
        Value::Bool(b) => b.into_pyobject(py)?.to_owned().into_any(),
        Value::Number(n) => match n.as_i64() {
            Some(i) => i.into_pyobject(py)?.into_any(),
            None => n.as_f64().unwrap_or(0.0).into_pyobject(py)?.into_any(),
        },
        Value::String(s) => s.into_pyobject(py)?.into_any(),
        Value::Array(items) => {
            let list = PyList::empty(py);
            for item in items {
                list.append(json_to_py(py, item)?)?;
            }
            list.into_any()
        }
        Value::Object(map) => {
            let dict = PyDict::new(py);
            for (k, item) in map {
                dict.set_item(k, json_to_py(py, item)?)?;
            }
            dict.into_any()
        }
    })
}

fn round4(v: f64) -> serde_json::Value {
    let r = (v * 10000.0).round() / 10000.0;
    if r.fract() == 0.0 && r.abs() < 1e15 {
        serde_json::json!(r as i64)
    } else {
        serde_json::json!(r)
    }
}

/// A bpy property value to JSON: numbers rounded, vectors as arrays,
/// datablocks by name.
pub fn py_to_json(v: &Obj<'_>) -> serde_json::Value {
    use serde_json::Value;
    if v.is_none() {
        return Value::Null;
    }
    match v.type_name().as_str() {
        "bool" => return Value::Bool(v.is_truthy().unwrap_or(false)),
        "int" => {
            return v
                .extract::<i64>()
                .map(|i| serde_json::json!(i))
                .unwrap_or(Value::Null);
        }
        "float" => return v.extract::<f64>().map(round4).unwrap_or(Value::Null),
        "str" => return Value::String(v.extract().unwrap_or_default()),
        "set" | "frozenset" => {
            let mut items: Vec<String> = v
                .each()
                .unwrap_or_default()
                .iter()
                .map(|i| i.to_string())
                .collect();
            items.sort();
            return serde_json::json!(items);
        }
        _ => {}
    }
    if v.getattr("bl_rna").is_ok() {
        return match v.getattr("name").and_then(|n| n.extract::<String>()) {
            Ok(name) => Value::String(name),
            Err(_) => Value::Null,
        };
    }
    if let Ok(vals) = v.extract::<Vec<f64>>() {
        return Value::Array(vals.into_iter().map(round4).collect());
    }
    if let Ok(rows) = v.extract::<Vec<Vec<f64>>>() {
        return Value::Array(
            rows.into_iter()
                .map(|r| Value::Array(r.into_iter().map(round4).collect()))
                .collect(),
        );
    }
    Value::String(v.to_string())
}
