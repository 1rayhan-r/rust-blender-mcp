//! The modifier stack: add, configure, apply, remove, reorder.

use crate::error::{OpErr, OpResult, describe, invalid};
use crate::ops::io::call_op;
use crate::ops::scene::mesh_counts;
use crate::ops::util::{object_mode, select_only};
use crate::px::{Obj, Px};
use crate::rna::assign;
use crate::{kwargs, lookup};
use bmcp_proto::{ModifierAction, ModifierArgs, Reply};
use pyo3::prelude::*;

fn title(kind: &str) -> String {
    kind.split('_')
        .map(|w| {
            let mut c = w.chars();
            match c.next() {
                Some(f) => f.to_uppercase().collect::<String>() + &c.as_str().to_lowercase(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Applies one modifier through the operator, which needs the object active.
pub fn apply_one(py: Python<'_>, o: &Obj<'_>, name: &str) -> Result<(), OpErr> {
    if let Some(d) = o.opt("data")?
        && d.i("users")? > 1
    {
        return Err(invalid(format!(
            "'{}' shares its data with {} other object(s); a modifier cannot be applied to shared data",
            o.string("name")?,
            d.i("users")? - 1
        )));
    }
    let sel = select_only(py, std::slice::from_ref(o))?;
    let res = call_op(
        py,
        "object.modifier_apply",
        &kwargs!(py, "modifier" => name),
    );
    sel.restore();
    res
}

fn counts(o: &Obj<'_>) -> String {
    match o
        .opt("data")
        .ok()
        .flatten()
        .filter(|_| o.string("type").is_ok_and(|t| t == "MESH"))
    {
        Some(mesh) => match mesh_counts(&mesh) {
            Ok((v, f, t)) => format!("{v} verts, {f} faces, {t} tris"),
            Err(_) => String::new(),
        },
        None => String::new(),
    }
}

pub fn run(py: Python<'_>, a: &ModifierArgs) -> OpResult {
    let objs = lookup::objects(py, &a.objects)?;
    let mut lines = Vec::new();
    let need_name = || {
        a.name
            .as_deref()
            .ok_or_else(|| invalid("this action needs the modifier name"))
    };
    for o in &objs {
        let oname = o.string("name")?;
        let mods = o
            .getattr("modifiers")
            .map_err(|_| invalid(format!("'{oname}' cannot have modifiers")))?;
        match a.action {
            ModifierAction::Add => {
                let kind = a
                    .kind
                    .as_deref()
                    .ok_or_else(|| invalid("add needs type (BEVEL, SUBSURF, MIRROR, ...)"))?
                    .trim()
                    .to_uppercase();
                let name = a.name.clone().unwrap_or_else(|| title(&kind));
                let m = mods.call_method1("new", (&name, &kind)).map_err(|e| {
                    let types: Vec<String> = mods
                        .path("bl_rna.functions")
                        .and_then(|f| f.get_item("new"))
                        .and_then(|f| f.g("parameters")?.get_item("type")?.g("enum_items")?.each())
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|i| i.string("identifier").ok())
                                .filter(|i| !i.starts_with("GREASE_PENCIL"))
                                .collect()
                        })
                        .unwrap_or_default();
                    if types.contains(&kind) {
                        invalid(format!(
                            "cannot add {kind} to '{oname}': {}",
                            describe(py, &e)
                        ))
                    } else {
                        invalid(format!(
                            "unknown modifier type '{kind}'. Types: {}",
                            types.join(", ")
                        ))
                    }
                })?;
                if m.is_none() {
                    return Err(invalid(format!(
                        "a {kind} modifier cannot be added to '{oname}' ({})",
                        o.string("type")?
                    )));
                }
                for (k, v) in &a.props {
                    assign(py, &m, k, v)?;
                }
                if let Some(i) = a.index {
                    let last = mods.len()? - 1;
                    mods.call_method1("move", (last, i.min(last)))?;
                }
                lines.push(format!("{oname}: added {} ({kind})", m.string("name")?));
            }
            ModifierAction::Set => {
                let m = lookup::by_name(&mods, "modifier", need_name()?)?;
                if a.props.is_empty() {
                    return Err(invalid("set needs props"));
                }
                for (k, v) in &a.props {
                    assign(py, &m, k, v)?;
                }
                lines.push(format!(
                    "{oname}: {} updated ({})",
                    m.string("name")?,
                    a.props.keys().cloned().collect::<Vec<_>>().join(", ")
                ));
            }
            ModifierAction::Apply => {
                object_mode(py)?;
                let names: Vec<String> = match &a.name {
                    Some(n) => vec![lookup::by_name(&mods, "modifier", n)?.string("name")?],
                    None => mods
                        .each()?
                        .iter()
                        .map(|m| m.string("name"))
                        .collect::<PyResult<_>>()?,
                };
                if names.is_empty() {
                    lines.push(format!("{oname}: no modifiers"));
                    continue;
                }
                for n in &names {
                    apply_one(py, o, n)?;
                }
                lines.push(format!(
                    "{oname}: applied {} -> {}",
                    names.join(", "),
                    counts(o)
                ));
            }
            ModifierAction::Remove => match &a.name {
                Some(n) => {
                    let m = lookup::by_name(&mods, "modifier", n)?;
                    mods.call_method1("remove", (m,))?;
                    lines.push(format!("{oname}: removed {n}"));
                }
                None => {
                    let n = mods.len()?;
                    mods.call_method0("clear")?;
                    lines.push(format!("{oname}: removed all {n} modifier(s)"));
                }
            },
            ModifierAction::Move => {
                let name = need_name()?;
                let to = a.index.ok_or_else(|| invalid("move needs index"))?;
                lookup::by_name(&mods, "modifier", name)?;
                let all: Vec<String> = mods
                    .each()?
                    .iter()
                    .map(|m| m.string("name"))
                    .collect::<PyResult<_>>()?;
                let from = all.iter().position(|n| n == name).unwrap_or(0);
                mods.call_method1("move", (from, to.min(all.len() - 1)))?;
                let order: Vec<String> = mods
                    .each()?
                    .iter()
                    .map(|m| m.string("name"))
                    .collect::<PyResult<_>>()?;
                lines.push(format!("{oname}: stack is now {}", order.join(" > ")));
            }
        }
    }
    crate::ops::util::update(py);
    Ok(Reply::text(lines.join("\n")))
}
