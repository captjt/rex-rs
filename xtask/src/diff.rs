//! Summarizes how the API changed between two schema snapshots, for `cargo xtask fetch` and
//! `cargo xtask diff`.

use crate::codegen::fingerprint;
use serde_json::Value;
use std::collections::BTreeMap;

/// One snapshot's parts, keyed by name, with each value's shape fingerprint.
#[derive(Default)]
pub struct Surface {
    revision: Option<u64>,
    rex_version: Option<String>,
    sections: BTreeMap<&'static str, BTreeMap<String, String>>,
}

impl Surface {
    pub fn from_dir(dir: &std::path::Path) -> Option<Surface> {
        let help = crate::read_json(&dir.join("api-help.json")).ok()?;
        let creators = crate::read_json(&dir.join("block-creators.json")).unwrap_or(Value::Null);
        let derived = crate::read_json(&dir.join("llms-derived.json")).unwrap_or(Value::Null);
        let source = crate::read_json(&dir.join("source.json")).unwrap_or(Value::Null);
        let mut s = Surface {
            revision: source["api_revision"].as_u64(),
            rex_version: source["rex_version"].as_str().map(str::to_owned),
            ..Default::default()
        };
        let methods = s.sections.entry("methods").or_default();
        for m in help["methods"].as_array().into_iter().flatten() {
            let shape = fingerprint(&serde_json::json!([m["input_schema"], m["output_schema"]]));
            methods.insert(m["name"].as_str().unwrap_or_default().to_owned(), shape);
        }
        let block_methods = s.sections.entry("block methods").or_default();
        for bt in help["block_types"].as_array().into_iter().flatten() {
            for m in bt["methods"].as_array().into_iter().flatten() {
                let shape = fingerprint(&serde_json::json!([m["args_schema"], m["output_schema"]]));
                block_methods.insert(m["invoke"]["method"].as_str().unwrap_or_default().to_owned(), shape);
            }
        }
        let events = s.sections.entry("events").or_default();
        for e in derived["events"].as_array().into_iter().flatten() {
            events.insert(e["name"].as_str().unwrap_or_default().to_owned(), fingerprint(&e["schema"]));
        }
        let mut block_events = BTreeMap::new();
        let mut flavors = BTreeMap::new();
        for c in creators["creators"].as_array().into_iter().flatten() {
            let cname = c["name"].as_str().unwrap_or_default();
            for (name, schema) in c["api"]["events"].as_object().into_iter().flatten() {
                block_events.insert(format!("{cname}.{name}"), fingerprint(schema));
            }
            for f in c["flavors"].as_array().into_iter().flatten() {
                flavors.insert(f["flavor"].as_str().unwrap_or_default().to_owned(), fingerprint(&f["options_schema"]));
            }
        }
        s.sections.insert("block events", block_events);
        s.sections.insert("flavors", flavors);
        if let Some(ordered) = derived["ordered_methods"].as_array() {
            s.sections.insert(
                "ordered methods",
                ordered.iter().filter_map(Value::as_str).map(|m| (m.to_owned(), String::new())).collect(),
            );
        }
        Some(s)
    }
}

/// A Markdown summary of what changed, or `None` if nothing did.
pub fn summarize(old: &Surface, new: &Surface) -> Option<String> {
    let mut out = String::new();
    if old.revision != new.revision || old.rex_version != new.rex_version {
        out.push_str(&format!(
            "Rex {} (API revision {}) -> Rex {} (API revision {})\n\n",
            old.rex_version.as_deref().unwrap_or("?"),
            old.revision.map(|r| r.to_string()).unwrap_or("?".into()),
            new.rex_version.as_deref().unwrap_or("?"),
            new.revision.map(|r| r.to_string()).unwrap_or("?".into()),
        ));
    }
    let empty = BTreeMap::new();
    let mut any = false;
    for (section, new_items) in &new.sections {
        let old_items = old.sections.get(section).unwrap_or(&empty);
        let added: Vec<&String> = new_items.keys().filter(|k| !old_items.contains_key(*k)).collect();
        let removed: Vec<&String> = old_items.keys().filter(|k| !new_items.contains_key(*k)).collect();
        let changed: Vec<&String> =
            new_items.iter().filter(|(k, v)| old_items.get(*k).is_some_and(|o| o != *v)).map(|(k, _)| k).collect();
        if added.is_empty() && removed.is_empty() && changed.is_empty() {
            continue;
        }
        any = true;
        out.push_str(&format!("{section}:\n"));
        for (label, items) in [("added", added), ("removed", removed), ("changed", changed)] {
            for i in items {
                out.push_str(&format!("  {label:<8}{i}\n"));
            }
        }
    }
    (any || !out.is_empty()).then_some(out)
}

/// How many items were added, removed, and changed across every section.
pub fn counts(old: &Surface, new: &Surface) -> (usize, usize, usize) {
    let empty = BTreeMap::new();
    let (mut added, mut removed, mut changed) = (0, 0, 0);
    for (section, new_items) in &new.sections {
        let old_items = old.sections.get(section).unwrap_or(&empty);
        added += new_items.keys().filter(|k| !old_items.contains_key(*k)).count();
        removed += old_items.keys().filter(|k| !new_items.contains_key(*k)).count();
        changed += new_items.iter().filter(|(k, v)| old_items.get(*k).is_some_and(|o| o != *v)).count();
    }
    for (section, old_items) in &old.sections {
        if !new.sections.contains_key(section) {
            removed += old_items.len();
        }
    }
    (added, removed, changed)
}
