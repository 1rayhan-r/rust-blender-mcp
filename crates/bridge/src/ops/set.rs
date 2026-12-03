//! Generic property writer: the counterpart of inspect.

use crate::error::{OpResult, invalid};
use crate::lookup;
use crate::rna::{assign, fmt_value, resolve, split_path};
use bmcp_proto::{Reply, SetArgs};
use pyo3::prelude::*;

pub fn run(py: Python<'_>, a: &SetArgs) -> OpResult {
    if a.values.is_empty() {
        return Err(invalid("values is empty"));
    }
    let target = lookup::target(py, &a.target)?;
    let mut lines = vec![fmt_value(&target)];
    for (path, value) in &a.values {
        let (head, key) = split_path(path);
        let owner = match head {
            Some(h) => resolve(&target, h)?,
            None => target.clone(),
        };
        let read = || {
            if key.starts_with('[') {
                resolve(&target, path).ok()
            } else {
                owner.getattr(key).ok()
            }
        };
        let old = read().map(|v| fmt_value(&v));
        assign(py, &owner, key, value)?;
        let new = read().map(|v| fmt_value(&v)).unwrap_or_default();
        lines.push(match old {
            Some(old) if old != new => format!("  {path}: {old} -> {new}"),
            Some(_) => format!("  {path}: {new} (unchanged)"),
            None => format!("  {path}: {new} (new)"),
        });
    }
    crate::ops::util::update(py);
    Ok(Reply::text(lines.join("\n")))
}
