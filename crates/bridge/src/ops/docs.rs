//! API reference generated from the running Blender, so it is always right
//! for this exact version.

use crate::error::OpResult;
use crate::px::{Obj, Px, bpy};
use crate::rna::describe_prop;
use bmcp_proto::{DocsArgs, Reply};
use pyo3::prelude::*;
use std::sync::OnceLock;

struct Entry {
    path: String,
    desc: String,
    lower: String,
}

static INDEX: OnceLock<Vec<Entry>> = OnceLock::new();

fn entry(path: String, desc: String) -> Entry {
    let lower = format!("{} {}", path, desc).to_lowercase();
    Entry { path, desc, lower }
}

/// UI classes registered as types: not useful as API reference.
fn is_ui_type(name: &str) -> bool {
    [
        "_OT_", "_PT_", "_MT_", "_HT_", "_UL_", "_FH_", "_AST_", "_GT_", "_GGT_", "_WT_",
    ]
    .iter()
    .any(|m| name.contains(m))
}

fn build_index(py: Python<'_>) -> PyResult<Vec<Entry>> {
    let bpy = bpy(py)?;
    let mut out = Vec::new();
    let ops = bpy.g("ops")?;
    for module in ops.dir()?.iter() {
        let module: String = module.extract()?;
        if module.starts_with('_') {
            continue;
        }
        let Ok(group) = ops.getattr(module.as_str()) else {
            continue;
        };
        for name in group.dir()?.iter() {
            let name: String = name.extract()?;
            if name.starts_with('_') {
                continue;
            }
            let desc = group
                .getattr(name.as_str())
                .and_then(|op| op.call_method0("get_rna_type"))
                .and_then(|r| r.string("description"))
                .unwrap_or_default();
            out.push(entry(format!("bpy.ops.{module}.{name}"), desc));
        }
    }
    let types = bpy.g("types")?;
    for name in types.dir()?.iter() {
        let name: String = name.extract()?;
        if name.starts_with('_') || is_ui_type(&name) {
            continue;
        }
        let Ok(rna) = types
            .getattr(name.as_str())
            .and_then(|t| t.getattr("bl_rna"))
        else {
            continue;
        };
        out.push(entry(
            format!("bpy.types.{name}"),
            rna.string("description").unwrap_or_default(),
        ));
        let base = rna.opt("base").ok().flatten();
        let inherited = |coll: &str, id: &str| -> bool {
            base.as_ref().is_some_and(|b| {
                b.getattr(coll)
                    .and_then(|c| c.call_method1("get", (id,)))
                    .map(|v| !v.is_none())
                    .unwrap_or(false)
            })
        };
        for prop in rna.g("properties")?.each()? {
            let id = prop.string("identifier")?;
            if id == "rna_type" || inherited("properties", &id) {
                continue;
            }
            out.push(entry(
                format!("{name}.{id}"),
                prop.string("description").unwrap_or_default(),
            ));
        }
        for func in rna.g("functions")?.each()? {
            let id = func.string("identifier")?;
            if inherited("functions", &id) {
                continue;
            }
            out.push(entry(
                format!("{name}.{id}()"),
                func.string("description").unwrap_or_default(),
            ));
        }
    }
    Ok(out)
}

fn operator_doc(py: Python<'_>, module: &str, name: &str) -> PyResult<Option<String>> {
    let ops = bpy(py)?.g("ops")?;
    let Ok(group) = ops.getattr(module) else {
        return Ok(None);
    };
    if !group
        .dir()?
        .iter()
        .any(|n| n.extract::<String>().is_ok_and(|n| n == name))
    {
        return Ok(None);
    }
    let op = group.getattr(name)?;
    let rna = op.call_method0("get_rna_type")?;
    let mut params = Vec::new();
    let mut sig = Vec::new();
    for prop in rna.g("properties")?.each()? {
        let id = prop.string("identifier")?;
        if id == "rna_type" {
            continue;
        }
        sig.push(id);
        params.push(format!("  {}", describe_prop(&prop, true)?));
    }
    let mut out = format!(
        "bpy.ops.{module}.{name}({})\n{}\n",
        sig.join(", "),
        rna.string("description")?
    );
    if !params.is_empty() {
        out.push_str("parameters (all keyword, all optional):\n");
        out.push_str(&params.join("\n"));
        out.push('\n');
    }
    out.push_str("Returns a set such as {'FINISHED'}. Operators act on the context (active object, selection, mode).\n");
    Ok(Some(out))
}

fn function_doc(func: &Obj<'_>) -> PyResult<String> {
    let mut args = Vec::new();
    let mut rets = Vec::new();
    let mut lines = Vec::new();
    for p in func.g("parameters")?.each()? {
        let id = p.string("identifier")?;
        if p.b("is_output")? {
            rets.push(id);
        } else if p.b("is_required").unwrap_or(false) {
            args.push(id);
        } else {
            args.push(format!("{id}=..."));
        }
        lines.push(format!(
            "    {}{}",
            if p.b("is_output")? { "returns " } else { "" },
            describe_prop(&p, !p.b("is_output")?)?
        ));
    }
    let mut out = format!("{}({})", func.string("identifier")?, args.join(", "));
    if !rets.is_empty() {
        out.push_str(&format!(" -> {}", rets.join(", ")));
    }
    let desc = func.string("description").unwrap_or_default();
    if !desc.is_empty() {
        out.push_str(&format!(" - {desc}"));
    }
    for l in lines {
        out.push('\n');
        out.push_str(&l);
    }
    Ok(out)
}

fn type_doc(py: Python<'_>, name: &str, member: Option<&str>) -> PyResult<Option<String>> {
    let types = bpy(py)?.g("types")?;
    let Ok(rna) = types.getattr(name).and_then(|t| t.getattr("bl_rna")) else {
        return Ok(None);
    };
    if let Some(member) = member {
        let member = member.trim_end_matches("()");
        if let Ok(p) = rna.g("properties")?.get_item(member) {
            return Ok(Some(format!("{name}.{}\n", describe_prop(&p, false)?)));
        }
        if let Ok(f) = rna.g("functions")?.get_item(member) {
            return Ok(Some(format!("{name}.{}\n", function_doc(&f)?)));
        }
        return Ok(None);
    }
    let mut out = format!("bpy.types.{name}");
    let mut chain = Vec::new();
    let mut base = rna.opt("base")?;
    while let Some(b) = base {
        chain.push(b.string("identifier")?);
        base = b.opt("base")?;
    }
    if !chain.is_empty() {
        out.push_str(&format!("({})", chain.join(" < ")));
    }
    out.push_str(&format!(
        "\n{}\n",
        rna.string("description").unwrap_or_default()
    ));
    let props = rna.g("properties")?.each()?;
    let mut lines = Vec::new();
    for p in &props {
        if p.string("identifier")? != "rna_type" {
            lines.push(format!("  {}", describe_prop(p, false)?));
        }
    }
    if !lines.is_empty() {
        out.push_str(&format!(
            "properties (inherited included):\n{}\n",
            lines.join("\n")
        ));
    }
    let funcs = rna.g("functions")?.each()?;
    if !funcs.is_empty() {
        out.push_str("functions:\n");
        for f in &funcs {
            out.push_str(&format!("  {}\n", function_doc(f)?));
        }
    }
    Ok(Some(out))
}

fn search(py: Python<'_>, query: &str, limit: usize) -> PyResult<String> {
    let index = match INDEX.get() {
        Some(i) => i,
        None => {
            let built = build_index(py)?;
            INDEX.get_or_init(|| built)
        }
    };
    let tokens: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(|t| t.to_string())
        .collect();
    let mut hits: Vec<(i32, &Entry)> = index
        .iter()
        .filter(|e| tokens.iter().all(|t| e.lower.contains(t)))
        .map(|e| {
            let path = e.path.to_lowercase();
            let in_path = tokens.iter().filter(|t| path.contains(t.as_str())).count() as i32;
            (in_path * 1000 - e.path.len() as i32, e)
        })
        .collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.path.cmp(&b.1.path)));
    if hits.is_empty() {
        return Ok(format!(
            "No API entries match '{query}'. Try fewer or different words.\n"
        ));
    }
    let total = hits.len();
    let mut out = String::new();
    for (_, e) in hits.into_iter().take(limit) {
        let desc: String = e.desc.chars().take(110).collect();
        out.push_str(&format!(
            "{}{}\n",
            e.path,
            if desc.is_empty() {
                String::new()
            } else {
                format!(" - {desc}")
            }
        ));
    }
    if total > limit {
        out.push_str(&format!(
            "... {} more; refine the query. Ask for one entry by name for full details.\n",
            total - limit
        ));
    }
    Ok(out)
}

pub fn run(py: Python<'_>, a: &DocsArgs) -> OpResult {
    let q = a.query.trim();
    let q = q
        .strip_prefix("bpy.ops.")
        .or_else(|| q.strip_prefix("bpy.types."))
        .unwrap_or(q);
    let simple = !q.is_empty()
        && q.chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '.' || c == '(' || c == ')');
    if simple {
        if let Some((left, right)) = q.split_once('.') {
            if let Some(doc) = operator_doc(py, left, right)? {
                return Ok(Reply::text(doc));
            }
            if let Some(doc) = type_doc(py, left, Some(right))? {
                return Ok(Reply::text(doc));
            }
        } else if let Some(doc) = type_doc(py, q, None)? {
            return Ok(Reply::text(doc));
        }
    }
    let words = q.replace(['.', '(', ')'], " ");
    Ok(Reply::text(search(
        py,
        &words,
        a.limit.unwrap_or(25).clamp(1, 200),
    )?))
}
