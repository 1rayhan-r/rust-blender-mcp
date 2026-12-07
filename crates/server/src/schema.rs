//! Shrinks the JSON schemas of the tools. The list of tools travels in every
//! session and costs context, and schemars is generous: a `default: null` for
//! each optional field, a `format` for each number, one object per documented
//! enum variant. None of that tells a model anything the rest does not.
//!
//! Nothing is dropped that carries meaning: variant docs move into the
//! description of their enum, and every real default stays.

use rmcp::model::Tool;
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// Compacts the input schema of a tool in place.
pub fn compact_tool(tool: &mut Tool) {
    let mut schema = Value::Object(tool.input_schema.as_ref().clone());
    compact(&mut schema);
    if let Value::Object(map) = schema {
        tool.input_schema = Arc::new(map);
    }
}

pub fn compact(schema: &mut Value) {
    if let Value::Object(map) = schema {
        map.remove("$schema");
    }
    walk(schema);
}

fn walk(v: &mut Value) {
    match v {
        Value::Object(map) => {
            let unsigned = map
                .get("format")
                .and_then(Value::as_str)
                .is_some_and(|f| f.starts_with("uint"));
            // Defaults that say "nothing" are what omitting the field already means.
            if map.get("default").is_some_and(|d| {
                d.is_null()
                    || matches!(d, Value::Bool(false))
                    || d.as_array().is_some_and(Vec::is_empty)
                    || d.as_object().is_some_and(Map::is_empty)
            }) {
                map.remove("default");
            }
            // An optional field is simply left out: no need to also allow null.
            if let Some(Value::Array(kinds)) = map.get("type")
                && kinds.len() == 2
                && kinds.iter().any(|k| k == "null")
                && let Some(kind) = kinds.iter().find(|k| *k != "null").cloned()
            {
                map.insert("type".into(), kind);
            }
            // The same for a referenced type: `anyOf: [X, null]` is just X.
            if let Some(Value::Array(options)) = map.get("anyOf")
                && let [first, second] = options.as_slice()
            {
                let is_null = |v: &Value| {
                    v.as_object().is_some_and(|o| {
                        o.len() == 1 && o.get("type").and_then(Value::as_str) == Some("null")
                    })
                };
                let kept = if is_null(second) {
                    Some(first)
                } else if is_null(first) {
                    Some(second)
                } else {
                    None
                };
                if let Some(Value::Object(inner)) = kept.cloned()
                    && inner.keys().all(|k| !map.contains_key(k))
                {
                    map.remove("anyOf");
                    map.extend(inner);
                }
            }
            if let Some(Value::String(text)) = map.get_mut("description") {
                *text = one_line(text);
            }
            if map
                .get("format")
                .and_then(Value::as_str)
                .is_some_and(is_numeric_format)
            {
                map.remove("format");
            }
            if unsigned && map.get("minimum").and_then(Value::as_f64) == Some(0.0) {
                map.remove("minimum");
            }
            fold_variants(map);
            for child in map.values_mut() {
                walk(child);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(walk),
        _ => {}
    }
}

fn is_numeric_format(f: &str) -> bool {
    matches!(f, "float" | "double") || f.starts_with("uint") || f.starts_with("int")
}

/// `oneOf` of string constants (one object per documented variant) becomes a
/// single `enum` whose description lists the variant docs.
fn fold_variants(map: &mut Map<String, Value>) {
    let Some(Value::Array(variants)) = map.get("oneOf") else {
        return;
    };
    let mut names: Vec<Value> = Vec::new();
    let mut docs: Vec<String> = Vec::new();
    for variant in variants {
        let Some(obj) = variant.as_object() else {
            return;
        };
        if obj.get("type").and_then(Value::as_str) != Some("string")
            || obj
                .keys()
                .any(|k| !matches!(k.as_str(), "type" | "const" | "enum" | "description"))
        {
            return;
        }
        if let Some(Value::Array(list)) = obj.get("enum") {
            names.extend(list.iter().cloned());
        } else if let Some(name) = obj.get("const") {
            names.push(name.clone());
            if let (Some(doc), Some(n)) = (
                obj.get("description").and_then(Value::as_str),
                name.as_str(),
            ) {
                docs.push(format!("{n}: {}", one_line(doc)));
            }
        } else {
            return;
        }
    }
    map.remove("oneOf");
    map.insert("type".into(), json!("string"));
    map.insert("enum".into(), Value::Array(names));
    if !docs.is_empty() {
        let own = map
            .get("description")
            .and_then(Value::as_str)
            .map(|d| format!("{} ", one_line(d)))
            .unwrap_or_default();
        map.insert(
            "description".into(),
            json!(format!("{own}{}", docs.join(" | "))),
        );
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variants_fold_into_one_enum_and_boilerplate_goes() {
        let mut schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$defs": {"M": {"oneOf": [
                {"type": "string", "enum": ["a", "b"]},
                {"description": "Does\nc.", "type": "string", "const": "c"}
            ]}},
            "type": "object",
            "properties": {
                "n": {"type": ["integer", "null"], "format": "uint32", "minimum": 0, "default": null},
                "d": {"type": "boolean", "default": true},
                "m": {"$ref": "#/$defs/M", "default": "a"}
            }
        });
        compact(&mut schema);
        assert!(schema.get("$schema").is_none());
        assert_eq!(
            schema["$defs"]["M"],
            json!({"type": "string", "enum": ["a", "b", "c"], "description": "c: Does c."})
        );
        let n = &schema["properties"]["n"];
        assert!(
            n.get("format").is_none() && n.get("minimum").is_none() && n.get("default").is_none()
        );
        assert_eq!(schema["properties"]["d"]["default"], true);
        assert_eq!(schema["properties"]["m"]["default"], "a");
    }

    #[test]
    fn an_optional_reference_is_just_the_reference() {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "pose": {"description": "Free view.", "anyOf": [{"$ref": "#/$defs/P"}, {"type": "null"}]},
                "mode": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/M"}]},
                "either": {"anyOf": [{"type": "string"}, {"type": "integer"}]},
                "clash": {"type": "object", "anyOf": [{"type": "string"}, {"type": "null"}]}
            }
        });
        compact(&mut schema);
        let props = &schema["properties"];
        assert_eq!(
            props["pose"],
            json!({"description": "Free view.", "$ref": "#/$defs/P"})
        );
        assert_eq!(props["mode"], json!({"$ref": "#/$defs/M"}));
        // Real alternatives, and a key that would collide, stay as they are.
        assert_eq!(props["either"]["anyOf"].as_array().unwrap().len(), 2);
        assert!(props["clash"].get("anyOf").is_some());
    }
}
