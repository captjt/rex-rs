//! Derives machine-readable facts that the server only publishes as prose in `/llms.txt`:
//! the server and session events (which have no JSON Schema endpoint) and the list of methods
//! that run in order on a connection.
//!
//! The parser is strict on purpose. If a new Rex release writes the reference in a shape this
//! doesn't understand, `cargo xtask fetch` fails loudly instead of silently dropping fields.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};
use std::path::Path;

const DERIVED: &str = "llms-derived.json";

pub fn derive(schema_dir: &Path) -> Result<()> {
    let derived = parse_file(schema_dir)?;
    crate::write_json(&schema_dir.join(DERIVED), &derived)
}

/// Fails if `llms-derived.json` doesn't match what `llms.txt` says now.
pub fn check(schema_dir: &Path) -> Result<()> {
    let derived = parse_file(schema_dir)?;
    let on_disk = crate::read_json(&schema_dir.join(DERIVED))?;
    if derived != on_disk {
        bail!("{DERIVED} is stale; run `cargo xtask derive`");
    }
    Ok(())
}

fn parse_file(schema_dir: &Path) -> Result<Value> {
    let path = schema_dir.join("llms.txt");
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    parse(&text)
}

pub fn parse(text: &str) -> Result<Value> {
    let revision = text
        .lines()
        .find_map(|l| {
            let i = l.find("It describes API revision ")?;
            let rest = &l[i + "It describes API revision ".len()..];
            rest.trim_end_matches('.').parse::<u64>().ok()
        })
        .ok_or_else(|| anyhow!("llms.txt doesn't say which API revision it describes"))?;

    let ordered = parse_ordered(text)?;
    let events = parse_events(section(text, "## Event Reference", "## Method Reference")?)?;
    Ok(json!({
        "api_revision": revision,
        "ordered_methods": ordered,
        "events": events,
    }))
}

fn section<'a>(text: &'a str, start: &str, end: &str) -> Result<&'a str> {
    let s = text.find(&format!("\n{start}\n")).ok_or_else(|| anyhow!("no `{start}` section"))?;
    let e = text[s..].find(&format!("\n{end}\n")).map(|e| s + e).unwrap_or(text.len());
    Ok(&text[s..e])
}

fn parse_ordered(text: &str) -> Result<Vec<String>> {
    let marker = "These methods run in order: ";
    let start = text.find(marker).ok_or_else(|| anyhow!("no list of ordered methods"))? + marker.len();
    let rest = &text[start..];
    let end = rest.find(".\n").ok_or_else(|| anyhow!("unterminated list of ordered methods"))?;
    let names: Vec<String> = rest[..end].split(',').map(|s| s.trim().trim_matches('`').to_owned()).collect();
    if names.iter().any(|n| n.is_empty() || n.contains(' ')) {
        bail!("couldn't read the list of ordered methods: {}", &rest[..end]);
    }
    Ok(names)
}

fn parse_events(section: &str) -> Result<Vec<Value>> {
    let mut events = Vec::new();
    for block in section.split("\n### ").skip(1) {
        let (heading, body) = block.split_once('\n').unwrap_or((block, ""));
        let name = heading.trim().trim_matches('`');
        if name.is_empty() || name.contains(' ') {
            bail!("unexpected event heading `{heading}`");
        }
        let (prose, fields) = match body.split_once("\nFields:\n") {
            Some((p, f)) => (p, Some(f)),
            None => (body, None),
        };
        let description = prose.split("\n\n").map(str::trim).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n");
        let scope = if description.contains("This is a session event.") { "session" } else { "server" };
        let schema = match fields {
            Some(f) if f.trim() == "None." => json!({"type": "object", "properties": {}}),
            Some(f) => parse_fields(f).with_context(|| format!("in event `{name}`"))?,
            None => json!({"type": "object", "properties": {}}),
        };
        events.push(json!({
            "name": name,
            "scope": scope,
            "description": description,
            "schema": schema,
        }));
    }
    if events.is_empty() {
        bail!("found no events in the event reference");
    }
    Ok(events)
}

struct Line {
    depth: usize,
    name: String,
    schema: Value,
    required: bool,
}

fn parse_fields(text: &str) -> Result<Value> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        let indent = raw.len() - raw.trim_start().len();
        let trimmed = raw.trim_start();
        let Some(rest) = trimmed.strip_prefix("- `") else {
            bail!("unexpected line in field list: {raw}");
        };
        if indent % 2 != 0 {
            bail!("odd indentation in field list: {raw}");
        }
        let (name, rest) = rest.split_once("` (").ok_or_else(|| anyhow!("no type on line: {raw}"))?;
        let (ty, desc) = rest.split_once("): ").ok_or_else(|| anyhow!("no description on line: {raw}"))?;
        let (mut schema, required) = parse_type(ty).with_context(|| format!("field `{name}`"))?;
        schema["description"] = Value::String(desc.trim().to_owned());
        lines.push(Line { depth: indent / 2, name: name.to_owned(), schema, required });
    }
    let mut pos = 0;
    let root = build_object(&lines, &mut pos, 0)?;
    if pos != lines.len() {
        bail!("field list nests deeper than its parent near `{}`", lines[pos].name);
    }
    Ok(root)
}

fn build_object(lines: &[Line], pos: &mut usize, depth: usize) -> Result<Value> {
    let mut props = Map::new();
    let mut required = Vec::new();
    while *pos < lines.len() && lines[*pos].depth == depth {
        let line = &lines[*pos];
        *pos += 1;
        let mut schema = line.schema.clone();
        if *pos < lines.len() && lines[*pos].depth == depth + 1 {
            let child = build_object(lines, pos, depth + 1)?;
            attach_children(&mut schema, child).with_context(|| format!("field `{}`", line.name))?;
        } else if *pos < lines.len() && lines[*pos].depth > depth + 1 {
            bail!("field `{}` skips a level of nesting", lines[*pos].name);
        }
        if line.required {
            required.push(Value::String(line.name.clone()));
        }
        props.insert(line.name.clone(), schema);
    }
    let mut obj = json!({"type": "object", "properties": props});
    if !required.is_empty() {
        obj["required"] = Value::Array(required);
    }
    Ok(obj)
}

fn attach_children(schema: &mut Value, child: Value) -> Result<()> {
    let is = |s: &Value, t: &str| match &s["type"] {
        Value::String(x) => x == t,
        Value::Array(xs) => xs.iter().any(|x| x == t),
        _ => false,
    };
    if is(schema, "object") {
        schema["properties"] = child["properties"].clone();
        if let Some(r) = child.get("required") {
            schema["required"] = r.clone();
        }
        return Ok(());
    }
    if is(schema, "array") && is(&schema["items"], "object") {
        schema["items"]["properties"] = child["properties"].clone();
        if let Some(r) = child.get("required") {
            schema["items"]["required"] = r.clone();
        }
        return Ok(());
    }
    bail!("only objects and arrays of objects can have nested fields")
}

/// Reads a type such as `string, required`, `integer or null`, or `array of objects or null`.
fn parse_type(raw: &str) -> Result<(Value, bool)> {
    let mut s = raw.trim();
    let required = if let Some(rest) = s.strip_suffix(", required") {
        s = rest;
        true
    } else {
        false
    };
    let mut nullable = false;
    for suffix in [", or null", " or null"] {
        if let Some(rest) = s.strip_suffix(suffix) {
            s = rest;
            nullable = true;
            break;
        }
    }
    let mut schema = if let Some(item) = s.strip_prefix("array of ") {
        let (item_ty, item_null) = match item.strip_suffix(" or nulls") {
            Some(i) => (i, true),
            None => (item, false),
        };
        let item_ty = match item_ty {
            "strings" => "string",
            "integers" => "integer",
            "numbers" => "number",
            "booleans" => "boolean",
            "objects" => "object",
            other => bail!("unknown array item type `{other}` in `{raw}`"),
        };
        let items = if item_null { json!({"type": [item_ty, "null"]}) } else { json!({"type": item_ty}) };
        json!({"type": "array", "items": items})
    } else {
        match s {
            "string" | "integer" | "number" | "boolean" | "object" => json!({"type": s}),
            "any" => json!({}),
            other => bail!("unknown type `{other}` in `{raw}`"),
        }
    };
    if nullable {
        let base = schema["type"].clone();
        if base.is_null() {
            bail!("`any or null` isn't a type");
        }
        schema["type"] = json!([base, "null"]);
    }
    Ok((schema, required))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types() {
        assert_eq!(parse_type("string, required").unwrap(), (json!({"type": "string"}), true));
        assert_eq!(parse_type("integer or null").unwrap().0, json!({"type": ["integer", "null"]}));
        assert_eq!(
            parse_type("array of strings or nulls, or null, required").unwrap(),
            (json!({"type": [ "array", "null"], "items": {"type": ["string", "null"]}}), true)
        );
        assert!(parse_type("tuple").is_err());
    }

    #[test]
    fn nested_fields() {
        let text = "\n- `a` (object, required): A.\n  - `b` (string): B.\n- `c` (array of objects or null): C.\n  - `d` (integer, required): D.\n";
        let v = parse_fields(text).unwrap();
        assert_eq!(v["required"], json!(["a"]));
        assert_eq!(v["properties"]["a"]["properties"]["b"]["type"], "string");
        assert_eq!(v["properties"]["c"]["items"]["required"], json!(["d"]));
    }
}
