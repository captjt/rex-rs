//! Generates `crates/rex/src/api` from the schema snapshot.
//!
//! Inputs (all under `crates/rex/schema`):
//! - `api-help.json`: every core method and block method, with JSON Schemas (`GET /api/help`).
//! - `block-creators.json`: block events and flavor options (`block_creator.list`).
//! - `llms-derived.json`: server and session events and the ordered-method list, parsed from
//!   `llms.txt` by `llms.rs`.
//! - `source.json`: which server and API revision the snapshot came from.
//!
//! Layout of the output:
//! - A method `a.b.c` gets a params struct `api::a::b::C` and a module `api::a::b::c` that holds
//!   its `Output` and any nested types.
//! - A block method `com.x.terminal.write` gets `api::terminal::Write` and `api::terminal::write`.
//! - Block events live in `api::<creator>::events`, flavor options in `api::<creator>`.
//! - Server and session events live in `api::events`.
//! - An object or enum shape that appears under two or more methods or events is emitted once in
//!   `api::types`, named after the field it most often appears under.
//!
//! The generator fails on any schema construct it doesn't understand, so a Rex release that
//! changes the API in a new way is noticed at `cargo xtask fetch`, not at runtime.

use anyhow::{Context, Result, anyhow, bail};
use heck::{ToPascalCase, ToShoutySnakeCase, ToSnakeCase};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

const ROOT: &str = "crate::api";

/// Fields the server's schema leaves untyped, given a hand-written type instead.
///
/// Paths are `method#input/field/array_field[]/field`. Every entry must match a field in the
/// snapshot, so a server change that moves one of these is caught by the generator.
struct Override {
    path: &'static str,
    ty: &'static str,
    required: bool,
    default: bool,
    /// Serde attributes for the field, such as `default, skip_serializing_if = "..."`.
    attrs: &'static str,
}

const OVERRIDES: &[Override] = &[
    Override {
        path: "session.create#input/initial_windows[]/layout",
        ty: "crate::layout::Layout",
        required: true,
        default: false,
        attrs: "",
    },
    Override {
        path: "session.new_window#input/layout",
        ty: "crate::layout::Layout",
        required: true,
        default: false,
        attrs: "",
    },
    Override {
        path: "session.new_split#input/layout",
        ty: "crate::layout::Layout",
        required: true,
        default: false,
        attrs: "",
    },
    Override {
        path: "session.new_layer#input/layout",
        ty: "crate::layout::Layout",
        required: true,
        default: false,
        attrs: "",
    },
    // Each value is a string, a number, null, or false; null and false both unset the variable.
    // `Some(value)` sets it and `None` unsets it.
    Override {
        path: "flavor:com.superlogical.terminal.shell/env",
        ty: "std::collections::BTreeMap<String, Option<String>>",
        required: true,
        default: true,
        attrs: "default, skip_serializing_if = \"std::collections::BTreeMap::is_empty\"",
    },
];

/// Better names for shared types than the field name they most often appear under.
///
/// Keys are the names the generator would pick. An entry that matches no shared type fails the
/// generator, so a stale entry is noticed.
const SHARED_NAMES: &[(&str, &str)] = &[
    ("Ancestor", "ProcessInfo"),
    ("Info", "ClientInfo"),
    ("Error", "ReplyError"),
    ("Owner", "ReportingProcess"),
    ("Connect", "DataTicket"),
    ("SetStep", "OnboardingState"),
    ("BlobRead", "BlobPart"),
    ("Request", "PairingRequest"),
    ("Device", "PairedDevice"),
    ("Config", "ServerConfig"),
    ("Record", "ProgramStatusRecord"),
    ("Context", "TargetContext"),
    ("Scope", "TargetScope"),
    ("Api", "BlockApi"),
    ("Method", "BlockApiMethod"),
    ("View", "SessionView"),
    ("Anonymous", "PolicyRule"),
    ("At", "Cell"),
    ("Item", "DropItem"),
    ("Source", "AudioSource"),
    ("Key", "ActionKey"),
    ("Reverse", "FocusHistoryReverse"),
    ("Guest", "PairingGuest"),
];

/// Namespaces that core methods use. A block creator whose short name collides with one is an
/// error rather than a silent merge.
const RESERVED_TOP: &[&str] = &["types", "events", "contract"];

// ---------------------------------------------------------------------------------------------
// Intermediate representation
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Ty {
    Str,
    I64,
    U64,
    F64,
    Bool,
    Value,
    JsonObject,
    Empty,
    Fixed(Box<Ty>, usize),
    Vec(Box<Ty>),
    Map(Box<Ty>),
    Opt(Box<Ty>),
    Named(String),
    Boxed(Box<Ty>),
    Raw { path: String, default: bool },
}

impl Ty {
    fn render(&self) -> String {
        match self {
            Ty::Str => "String".into(),
            Ty::I64 => "i64".into(),
            Ty::U64 => "u64".into(),
            Ty::F64 => "f64".into(),
            Ty::Bool => "bool".into(),
            Ty::Value => "serde_json::Value".into(),
            Ty::JsonObject => "serde_json::Map<String, serde_json::Value>".into(),
            Ty::Empty => "crate::wire::Empty".into(),
            Ty::Fixed(t, n) => format!("[{}; {n}]", t.render()),
            Ty::Vec(t) => format!("Vec<{}>", t.render()),
            Ty::Map(t) => format!("std::collections::BTreeMap<String, {}>", t.render()),
            Ty::Opt(t) => format!("Option<{}>", t.render()),
            Ty::Named(p) => p.clone(),
            Ty::Boxed(t) => format!("Box<{}>", t.render()),
            Ty::Raw { path, .. } => path.clone(),
        }
    }
}

struct Field {
    ident: String,
    rename: Option<String>,
    ty: Ty,
    attrs: Vec<String>,
    doc: Option<String>,
}

enum Def {
    Struct(Vec<Field>),
    StrEnum(Vec<String>),
    Untagged(Vec<(String, Ty)>),
    Alias(Ty),
}

struct TypeDef {
    name: String,
    doc: Option<String>,
    def: Def,
}

#[derive(Default)]
struct Module {
    doc: Option<String>,
    types: Vec<TypeDef>,
    /// Hand-assembled items: trait impls, consts, event enums.
    code: Vec<String>,
    /// Name -> fingerprint, for names taken in this module.
    names: HashMap<String, String>,
    /// Fingerprint -> name, so one shape gets one type per module.
    by_fp: HashMap<String, String>,
}

struct Anchor {
    path: String,
    nullable: bool,
}

#[derive(Default)]
struct Gen {
    modules: BTreeMap<String, Module>,
    shared: HashMap<String, (String, String)>,
    shared_emitted: HashSet<String>,
    anchors: HashMap<String, Anchor>,
    overrides_used: HashSet<&'static str>,
}

fn full(module: &str, name: &str) -> String {
    format!("{ROOT}::{}::{name}", ns_path(module))
}

// ---------------------------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------------------------

struct CoreMethod<'a> {
    name: String,
    ns: String,
    leaf: String,
    raw: &'a Value,
}

pub fn generate(schema_dir: &Path, out_dir: &Path, check: bool) -> Result<()> {
    let help = crate::read_json(&schema_dir.join("api-help.json"))?;
    let creators = crate::read_json(&schema_dir.join("block-creators.json"))?;
    let derived = crate::read_json(&schema_dir.join("llms-derived.json"))?;
    let source = crate::read_json(&schema_dir.join("source.json"))?;

    let revision = source["api_revision"].as_u64().ok_or_else(|| anyhow!("source.json has no api_revision"))?;
    if derived["api_revision"].as_u64() != Some(revision) {
        bail!("llms.txt describes revision {} but the snapshot is revision {revision}", derived["api_revision"]);
    }
    let ordered: BTreeSet<String> = derived["ordered_methods"]
        .as_array()
        .ok_or_else(|| anyhow!("llms-derived.json has no ordered_methods"))?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();

    let methods = core_methods(&help)?;
    let block_types = help["block_types"].as_array().ok_or_else(|| anyhow!("api-help.json has no block_types"))?;
    let creators = creators["creators"].as_array().ok_or_else(|| anyhow!("block-creators.json has no creators"))?;
    let events = derived["events"].as_array().ok_or_else(|| anyhow!("llms-derived.json has no events"))?;

    for o in &ordered {
        if !methods.iter().any(|m| &m.name == o) {
            bail!("llms.txt says `{o}` runs in order, but /api/help has no such method");
        }
    }

    // Pass 1: find shapes worth sharing.
    let mut occ = Occurrences::default();
    for m in &methods {
        let ctx = m.name.clone();
        if let Some(s) = m.raw.get("input_schema") {
            occ.walk_top(s, &ctx, false, &m.leaf.to_pascal_case());
        }
        if let Some(s) = m.raw.get("output_schema") {
            occ.walk_top(s, &ctx, true, &m.leaf.to_pascal_case());
        }
    }
    for bt in block_types {
        for bm in bt["methods"].as_array().into_iter().flatten() {
            let ctx = bm["invoke"]["method"].as_str().unwrap_or_default().to_owned();
            let leaf = bm["name"].as_str().unwrap_or_default().to_pascal_case();
            if let Some(s) = bm.get("args_schema") {
                occ.walk_top(s, &ctx, false, &leaf);
            }
            if let Some(s) = bm.get("output_schema") {
                occ.walk_top(s, &ctx, true, &leaf);
            }
        }
    }
    for ev in events {
        let name = ev["name"].as_str().unwrap_or_default();
        occ.walk_top(&ev["schema"], &format!("event:{name}"), false, &name.to_pascal_case());
    }
    for c in creators {
        let cname = c["name"].as_str().unwrap_or_default();
        for (name, s) in c["api"]["events"].as_object().into_iter().flatten() {
            occ.walk_top(s, &format!("block_event:{cname}.{name}"), false, &name.to_pascal_case());
        }
        for f in c["flavors"].as_array().into_iter().flatten() {
            let flavor = f["flavor"].as_str().unwrap_or_default();
            if let Some(s) = f.get("options_schema") {
                occ.walk_top(s, &format!("flavor:{flavor}"), false, "Options");
            }
        }
    }

    let mut g = Gen { shared: Occurrences::rename(occ.decide())?, ..Default::default() };
    // Reserve shared names up front so nested types in `types` never take one.
    for (fp, (name, _)) in g.shared.clone() {
        let types = g.module("types");
        types.names.insert(name.clone(), fp.clone());
        types.by_fp.insert(fp, name);
    }
    g.module("types").doc = Some("Shapes that appear under more than one method or event.".into());

    // Pass 2: generate.
    for m in &methods {
        g.core_method(m, &ordered).with_context(|| format!("method {}", m.name))?;
    }
    let mut creator_mods = Vec::new();
    for bt in block_types {
        let creator = bt["creator"].as_str().ok_or_else(|| anyhow!("block type without creator"))?;
        let short = creator.rsplit('.').next().unwrap_or(creator).to_snake_case();
        if RESERVED_TOP.contains(&short.as_str())
            || methods.iter().any(|m| m.name.split('.').next() == Some(short.as_str()))
        {
            bail!("block creator `{creator}` would share the module `{short}` with core methods");
        }
        let info = creators.iter().find(|c| c["name"] == creator);
        g.creator(creator, &short, bt, info).with_context(|| format!("block creator {creator}"))?;
        creator_mods.push((creator.to_owned(), short));
    }
    for c in creators {
        let name = c["name"].as_str().unwrap_or_default();
        if !creator_mods.iter().any(|(n, _)| n == name) {
            bail!("block_creator.list has `{name}`, which /api/help has no block type for");
        }
    }
    g.events(events).context("events")?;

    for o in OVERRIDES {
        if !g.overrides_used.contains(o.path) {
            bail!("override `{}` matches no field; the server's schema moved, update OVERRIDES", o.path);
        }
    }

    let mut files = g.render(&methods, &creator_mods, &ordered, &source, revision)?;
    for (fname, text) in files.iter_mut() {
        let parsed = syn::parse_file(text).map_err(|e| {
            let line = e.span().start().line;
            let context: Vec<&str> = text.lines().skip(line.saturating_sub(4)).take(6).collect();
            anyhow!("generated {fname} doesn't parse at line {line}: {e}\n{}", context.join("\n"))
        })?;
        *text = format!("// @generated by `cargo xtask generate`. Do not edit.\n\n{}", prettyplease::unparse(&parsed));
    }
    write_or_check(out_dir, &files, check)
}

fn core_methods(help: &Value) -> Result<Vec<CoreMethod<'_>>> {
    let mut out = Vec::new();
    for m in help["methods"].as_array().ok_or_else(|| anyhow!("api-help.json has no methods"))? {
        let name = m["name"].as_str().ok_or_else(|| anyhow!("method without a name"))?.to_owned();
        if m["invoke"]["method"].as_str() != Some(name.as_str()) {
            bail!("method `{name}` is invoked as {}; only direct invocation is supported", m["invoke"]);
        }
        let segs: Vec<&str> = name.split('.').collect();
        if segs.len() < 2
            || segs
                .iter()
                .any(|s| s.is_empty() || !s.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c.is_ascii_digit()))
        {
            bail!("unexpected method name `{name}`");
        }
        if RESERVED_TOP.contains(&segs[0]) {
            bail!("method `{name}` uses a reserved namespace");
        }
        out.push(CoreMethod {
            ns: segs[..segs.len() - 1].join("::"),
            leaf: segs[segs.len() - 1].to_owned(),
            name,
            raw: m,
        });
    }
    Ok(out)
}

fn write_or_check(out_dir: &Path, files: &BTreeMap<String, String>, check: bool) -> Result<()> {
    let existing: BTreeSet<String> = std::fs::read_dir(out_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".rs"))
                .collect()
        })
        .unwrap_or_default();
    if check {
        let mut stale = Vec::new();
        for (name, text) in files {
            if std::fs::read_to_string(out_dir.join(name)).ok().as_deref() != Some(text.as_str()) {
                stale.push(name.clone());
            }
        }
        stale.extend(existing.iter().filter(|n| !files.contains_key(*n)).cloned());
        if !stale.is_empty() {
            bail!("generated code is stale ({}); run `cargo xtask generate`", stale.join(", "));
        }
        return Ok(());
    }
    std::fs::create_dir_all(out_dir)?;
    for name in existing.iter().filter(|n| !files.contains_key(*n)) {
        std::fs::remove_file(out_dir.join(name))?;
    }
    for (name, text) in files {
        std::fs::write(out_dir.join(name), text)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Pass 1: sharing
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Occ {
    contexts: BTreeSet<String>,
    descriptions: BTreeSet<String>,
    names: BTreeMap<String, usize>,
    total: usize,
    shareable: bool,
}

#[derive(Default)]
struct Occurrences(BTreeMap<String, Occ>);

impl Occurrences {
    fn walk_top(&mut self, s: &Value, ctx: &str, is_output: bool, name: &str) {
        // A method's params stay named after the method; its output may be shared.
        if is_output {
            self.walk(s, ctx, name);
        } else {
            self.walk_children(s, ctx);
        }
    }

    fn record(&mut self, s: &Value, ctx: &str, name: &str, shareable: bool) {
        let o = self.0.entry(fingerprint(s)).or_default();
        o.contexts.insert(ctx.to_owned());
        o.descriptions.insert(s.get("description").and_then(Value::as_str).unwrap_or_default().to_owned());
        *o.names.entry(name.to_owned()).or_default() += 1;
        o.total += 1;
        o.shareable = shareable;
    }

    fn walk(&mut self, s: &Value, ctx: &str, name: &str) {
        if s.get("$anchor").is_none() {
            if let Some(props) = s.get("properties").and_then(Value::as_object) {
                self.record(s, ctx, name, props.len() >= 2);
            } else if s.get("enum").is_some() || s.get("anyOf").is_some() {
                self.record(s, ctx, name, true);
            }
        }
        if let Some(items) = s.get("items") {
            self.walk(items, ctx, &singular(name));
        }
        if let Some(ap) = s.get("additionalProperties").filter(|v| v.is_object()) {
            self.walk(ap, ctx, &singular(name));
        }
        for v in s.get("anyOf").and_then(Value::as_array).into_iter().flatten() {
            self.walk(v, ctx, name);
        }
        self.walk_children(s, ctx);
    }

    fn walk_children(&mut self, s: &Value, ctx: &str) {
        for (k, v) in s.get("properties").and_then(Value::as_object).into_iter().flatten() {
            self.walk(v, ctx, &k.to_pascal_case());
        }
    }

    /// Picks the shapes to share, returning fingerprint -> (name, doc).
    fn decide(self) -> HashMap<String, (String, String)> {
        let mut candidates: Vec<(String, String, usize, usize, String)> = self
            .0
            .into_iter()
            .filter(|(_, o)| o.shareable && o.contexts.len() >= 2)
            .map(|(fp, o)| {
                let best = o
                    .names
                    .iter()
                    .max_by(|a, b| a.1.cmp(b.1).then(b.0.cmp(a.0)))
                    .map(|(n, _)| n.clone())
                    .unwrap_or_default();
                let used_by: Vec<String> = o.contexts.iter().map(|c| format!("`{c}`")).collect();
                // One description everywhere is safe to reuse; otherwise each says something
                // specific to its own method, so list where the shape is used instead.
                let doc = match (o.descriptions.len(), o.descriptions.iter().next()) {
                    (1, Some(d)) if !d.is_empty() => format!("{d}\n\nUsed by {}.", used_by.join(", ")),
                    _ => format!("A shape used by {}.", used_by.join(", ")),
                };
                (fp, best, o.contexts.len(), o.total, doc)
            })
            .collect();
        candidates.sort_by(|a, b| b.2.cmp(&a.2).then(b.3.cmp(&a.3)).then(a.1.cmp(&b.1)).then(a.0.cmp(&b.0)));
        let mut taken = HashSet::new();
        let mut shared = HashMap::new();
        for (fp, name, _, _, doc) in candidates {
            if taken.insert(name.clone()) {
                shared.insert(fp, (name, doc));
            }
        }
        shared
    }

    /// Applies [`SHARED_NAMES`], failing on stale or colliding entries.
    fn rename(mut shared: HashMap<String, (String, String)>) -> Result<HashMap<String, (String, String)>> {
        for (from, to) in SHARED_NAMES {
            if shared.values().any(|(n, _)| n == to) {
                bail!("SHARED_NAMES renames {from} to {to}, but a shared type already has that name");
            }
            let entry = shared.values_mut().find(|(n, _)| n == from).ok_or_else(|| {
                anyhow!("SHARED_NAMES has `{from}`, which is no longer a shared type; update the table")
            })?;
            entry.0 = (*to).to_owned();
        }
        Ok(shared)
    }
}

/// A schema's shape, without descriptions, with keys sorted. Whether the shape itself may be null
/// belongs to the field that holds it, so a top-level `null` in `type` is ignored.
pub(crate) fn fingerprint(s: &Value) -> String {
    let mut s = s.clone();
    if let Some(Value::Array(types)) = s.get("type") {
        let rest: Vec<Value> = types.iter().filter(|t| *t != "null").cloned().collect();
        s["type"] = if rest.len() == 1 { rest[0].clone() } else { Value::Array(rest) };
    }
    // Keywords that don't change the generated Rust type are left out, so the same shape from
    // two sources (JSON Schema and the prose event reference) gets one type.
    fn canon(v: &Value) -> Value {
        match v {
            Value::Object(m) => {
                let sorted: BTreeMap<String, Value> = m
                    .iter()
                    .filter(|(k, v)| match k.as_str() {
                        "description" | "default" | "maximum" | "examples" | "title" => false,
                        "additionalProperties" => **v != Value::Bool(false),
                        _ => true,
                    })
                    .map(|(k, v)| match k.as_str() {
                        // Only whether an integer can be negative matters.
                        "minimum" => ("nonnegative".to_owned(), Value::Bool(v.as_f64().is_some_and(|m| m >= 0.0))),
                        _ => (k.clone(), canon(v)),
                    })
                    .collect();
                Value::Object(sorted.into_iter().collect())
            }
            Value::Array(a) => Value::Array(a.iter().map(canon).collect()),
            other => other.clone(),
        }
    }
    canon(&s).to_string()
}

fn singular(name: &str) -> String {
    for (suffix, repl) in [("ies", "y"), ("sses", "ss"), ("xes", "x"), ("ches", "ch"), ("shes", "sh"), ("ses", "s")] {
        if let Some(stem) = name.strip_suffix(suffix).filter(|s| !s.is_empty()) {
            return format!("{stem}{repl}");
        }
    }
    if name.ends_with("ss") || name.ends_with("us") || name.ends_with("is") {
        return name.to_owned();
    }
    match name.strip_suffix('s') {
        Some(stem) if !stem.is_empty() => stem.to_owned(),
        _ => format!("{name}Item"),
    }
}

// ---------------------------------------------------------------------------------------------
// Pass 2: types
// ---------------------------------------------------------------------------------------------

fn types_of(s: &Value) -> Result<(Vec<String>, bool)> {
    let list: Vec<String> = match s.get("type") {
        None => return Ok((vec![], false)),
        Some(Value::String(t)) => vec![t.clone()],
        Some(Value::Array(ts)) => ts
            .iter()
            .map(|t| t.as_str().map(str::to_owned).ok_or_else(|| anyhow!("non-string type")))
            .collect::<Result<_>>()?,
        Some(other) => bail!("unexpected type {other}"),
    };
    let nullable = list.iter().any(|t| t == "null");
    let rest: Vec<String> = list.into_iter().filter(|t| t != "null").collect();
    if rest.len() > 1 {
        // A union of scalars, such as string-or-number, has no natural Rust type.
        return Ok((vec!["any".into()], nullable));
    }
    Ok((rest, nullable))
}

impl Gen {
    fn module(&mut self, path: &str) -> &mut Module {
        self.modules.entry(path.to_owned()).or_default()
    }

    /// Picks a name for a new type in a module, trying longer names from the hint chain when the
    /// short one is taken by a different shape.
    fn reserve(&mut self, module: &str, chain: &[String], fp: &str) -> String {
        let m = self.module(module);
        for n in 1..=chain.len() {
            let candidate: String = chain[chain.len() - n..].concat();
            match m.names.get(&candidate) {
                None => {
                    m.names.insert(candidate.clone(), fp.to_owned());
                    m.by_fp.insert(fp.to_owned(), candidate.clone());
                    return candidate;
                }
                Some(existing) if existing == fp => return candidate,
                _ => {}
            }
        }
        let base = chain.concat();
        for i in 2.. {
            let candidate = format!("{base}{i}");
            if !m.names.contains_key(&candidate) {
                m.names.insert(candidate.clone(), fp.to_owned());
                m.by_fp.insert(fp.to_owned(), candidate.clone());
                return candidate;
            }
        }
        unreachable!()
    }

    /// Resolves a schema to a type, generating named types as needed. Returns the type without
    /// its nullability, and whether `null` is allowed.
    fn resolve(&mut self, s: &Value, module: &str, chain: &[String], path: &str) -> Result<(Ty, bool)> {
        if let Some(r) = s.get("$ref") {
            let r = r.as_str().ok_or_else(|| anyhow!("$ref isn't a string at {path}"))?;
            let anchor =
                r.strip_prefix('#').ok_or_else(|| anyhow!("only #anchor refs are supported, got {r} at {path}"))?;
            let a = self.anchors.get(anchor).ok_or_else(|| anyhow!("$ref to unknown anchor {anchor} at {path}"))?;
            return Ok((Ty::Boxed(Box::new(Ty::Named(a.path.clone()))), a.nullable));
        }
        if let Some(variants) = s.get("anyOf").and_then(Value::as_array) {
            // Only anyOf between structured shapes becomes an enum; anything else is plain JSON.
            let structured = variants.iter().all(|v| {
                types_of(v).is_ok_and(|(t, null)| !null && t.len() == 1 && (t[0] == "object" || t[0] == "array"))
            });
            if !structured {
                return Ok((Ty::Value, false));
            }
            return Ok((self.untagged(s, variants, module, chain, path)?, false));
        }
        let (types, nullable) = types_of(s).with_context(|| format!("at {path}"))?;
        let Some(t) = types.first() else {
            if s.get("properties").is_some() || s.get("items").is_some() || s.get("enum").is_some() {
                bail!("schema has structure but no type at {path}");
            }
            return Ok((Ty::Value, false));
        };
        let ty = match t.as_str() {
            "string" if s.get("enum").is_some() => self.str_enum(s, module, chain, path)?,
            "string" => Ty::Str,
            "integer" => {
                if s.get("minimum").and_then(Value::as_f64).is_some_and(|m| m >= 0.0) {
                    Ty::U64
                } else {
                    Ty::I64
                }
            }
            "number" => Ty::F64,
            "boolean" => Ty::Bool,
            "any" => Ty::Value,
            "array" => {
                let items = s.get("items").ok_or_else(|| anyhow!("array without items at {path}"))?;
                let mut item_chain = chain.to_vec();
                if let Some(last) = item_chain.last_mut() {
                    *last = singular(last);
                }
                let (item, item_null) = self.resolve(items, module, &item_chain, &format!("{path}[]"))?;
                let item = if item_null && !matches!(item, Ty::Value) { Ty::Opt(Box::new(item)) } else { item };
                let fixed = match (s.get("minItems").and_then(Value::as_u64), s.get("maxItems").and_then(Value::as_u64))
                {
                    (Some(a), Some(b)) if a == b && a <= 16 && matches!(item, Ty::F64 | Ty::I64 | Ty::U64) => {
                        Some(a as usize)
                    }
                    _ => None,
                };
                match fixed {
                    Some(n) => Ty::Fixed(Box::new(item), n),
                    None => Ty::Vec(Box::new(item)),
                }
            }
            "object" => {
                let has_props = s.get("properties").and_then(Value::as_object).is_some_and(|p| !p.is_empty());
                if let Some(anchor) = s.get("$anchor").and_then(Value::as_str) {
                    return Ok((self.anchored(s, anchor, nullable, path)?, nullable));
                }
                if has_props {
                    self.object(s, module, chain, path)?
                } else {
                    match s.get("additionalProperties") {
                        Some(Value::Object(ap)) => {
                            let mut v_chain = chain.to_vec();
                            if let Some(last) = v_chain.last_mut() {
                                *last = singular(last);
                            }
                            let (v, v_null) =
                                self.resolve(&Value::Object(ap.clone()), module, &v_chain, &format!("{path}{{}}"))?;
                            Ty::Map(Box::new(if v_null && !matches!(v, Ty::Value) { Ty::Opt(Box::new(v)) } else { v }))
                        }
                        Some(Value::Bool(false))
                            if s.get("properties").is_some() || s.get("additionalProperties").is_some() =>
                        {
                            Ty::Empty
                        }
                        _ => Ty::JsonObject,
                    }
                }
            }
            other => bail!("unsupported type `{other}` at {path}"),
        };
        Ok((ty, nullable))
    }

    fn anchored(&mut self, s: &Value, anchor: &str, nullable: bool, path: &str) -> Result<Ty> {
        if let Some(a) = self.anchors.get(anchor) {
            return Ok(Ty::Named(a.path.clone()));
        }
        let name = anchor.to_pascal_case();
        let fp = fingerprint(s);
        let module = "types";
        if self.module(module).names.get(&name).is_some_and(|f| *f != fp)
            || self.shared.values().any(|(n, _)| *n == name)
        {
            bail!("anchor `{anchor}` collides with another type named {name}");
        }
        self.module(module).names.insert(name.clone(), fp.clone());
        self.module(module).by_fp.insert(fp, name.clone());
        let path_ty = full(module, &name);
        self.anchors.insert(anchor.to_owned(), Anchor { path: path_ty.clone(), nullable });
        self.emit_struct(s, module, &name, std::slice::from_ref(&name), path)?;
        Ok(Ty::Named(path_ty))
    }

    fn object(&mut self, s: &Value, module: &str, chain: &[String], path: &str) -> Result<Ty> {
        let fp = fingerprint(s);
        if let Some((name, doc)) = self.shared.get(&fp).cloned() {
            if self.shared_emitted.insert(fp.clone()) {
                self.emit_struct(s, "types", &name, std::slice::from_ref(&name), path)?;
                if let Some(t) = self.module("types").types.iter_mut().find(|t| t.name == name) {
                    t.doc = Some(doc);
                }
            }
            return Ok(Ty::Named(full("types", &name)));
        }
        if let Some(name) = self.module(module).by_fp.get(&fp).cloned() {
            return Ok(Ty::Named(full(module, &name)));
        }
        let name = self.reserve(module, chain, &fp);
        let mut own_chain = chain.to_vec();
        if let Some(last) = own_chain.last_mut() {
            *last = name.clone();
        }
        self.emit_struct(s, module, &name, &own_chain, path)?;
        Ok(Ty::Named(full(module, &name)))
    }

    fn str_enum(&mut self, s: &Value, module: &str, chain: &[String], path: &str) -> Result<Ty> {
        let values: Vec<String> = s["enum"]
            .as_array()
            .ok_or_else(|| anyhow!("enum isn't an array at {path}"))?
            .iter()
            .map(|v| v.as_str().map(str::to_owned).ok_or_else(|| anyhow!("non-string enum value at {path}")))
            .collect::<Result<_>>()?;
        let fp = fingerprint(s);
        let (module, name, doc) = if let Some((name, doc)) = self.shared.get(&fp).cloned() {
            if !self.shared_emitted.insert(fp.clone()) {
                return Ok(Ty::Named(full("types", &name)));
            }
            ("types".to_owned(), name, Some(doc))
        } else {
            if let Some(name) = self.module(module).by_fp.get(&fp).cloned() {
                return Ok(Ty::Named(full(module, &name)));
            }
            (module.to_owned(), self.reserve(module, chain, &fp), Some(describe(s, path)))
        };
        self.module(&module).types.push(TypeDef { name: name.clone(), doc, def: Def::StrEnum(values) });
        Ok(Ty::Named(full(&module, &name)))
    }

    fn untagged(&mut self, s: &Value, variants: &[Value], module: &str, chain: &[String], path: &str) -> Result<Ty> {
        let fp = fingerprint(s);
        let (module, name, doc) = if let Some((name, doc)) = self.shared.get(&fp).cloned() {
            if !self.shared_emitted.insert(fp.clone()) {
                return Ok(Ty::Named(full("types", &name)));
            }
            ("types".to_owned(), name, Some(doc))
        } else {
            if let Some(name) = self.module(module).by_fp.get(&fp).cloned() {
                return Ok(Ty::Named(full(module, &name)));
            }
            (module.to_owned(), self.reserve(module, chain, &fp), Some(describe(s, path)))
        };
        let idx = self.module(&module).types.len();
        self.module(&module).types.push(TypeDef { name: name.clone(), doc, def: Def::Untagged(vec![]) });
        let mut out = Vec::new();
        for (i, v) in variants.iter().enumerate() {
            let kind = types_of(v).ok().and_then(|(t, _)| t.first().cloned()).unwrap_or_default().to_pascal_case();
            let vchain = vec![format!("{name}{kind}")];
            let (ty, null) = self.resolve(v, &module, &vchain, &format!("{path}|{i}"))?;
            if null {
                bail!("nullable anyOf variant at {path}");
            }
            let vname = match &ty {
                Ty::Fixed(..) => "Array",
                Ty::Vec(_) => "List",
                Ty::Named(_) | Ty::JsonObject | Ty::Empty | Ty::Map(_) => "Object",
                Ty::Str => "String",
                Ty::I64 | Ty::U64 | Ty::F64 => "Number",
                Ty::Bool => "Bool",
                _ => bail!("unsupported anyOf variant at {path}"),
            };
            if out.iter().any(|(n, _)| n == vname) {
                bail!("two anyOf variants of the same kind at {path}");
            }
            out.push((vname.to_owned(), ty));
        }
        self.module(&module).types[idx].def = Def::Untagged(out);
        Ok(Ty::Named(full(&module, &name)))
    }

    fn emit_struct(&mut self, s: &Value, module: &str, name: &str, chain: &[String], path: &str) -> Result<()> {
        let idx = self.module(module).types.len();
        let doc = Some(describe(s, path));
        self.module(module).types.push(TypeDef { name: name.to_owned(), doc, def: Def::Struct(vec![]) });
        let fields = self.fields(s, module, chain, path)?;
        self.module(module).types[idx].def = Def::Struct(fields);
        Ok(())
    }

    fn fields(&mut self, s: &Value, module: &str, chain: &[String], path: &str) -> Result<Vec<Field>> {
        let required: HashSet<&str> =
            s.get("required").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).collect();
        let mut fields = Vec::new();
        for (key, fs) in s.get("properties").and_then(Value::as_object).into_iter().flatten() {
            let fpath = format!("{path}/{key}");
            let is_required = required.contains(key.as_str());
            let (ident, rename) = field_ident(key)?;
            let doc = Some(
                fs.get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("The `{key}` field.")),
            );
            if let Some(o) = OVERRIDES.iter().find(|o| o.path == fpath) {
                self.overrides_used.insert(o.path);
                let ty = Ty::Raw { path: o.ty.to_owned(), default: o.default };
                let (ty, attrs) = if o.required {
                    (ty, if o.attrs.is_empty() { vec![] } else { vec![o.attrs.to_owned()] })
                } else {
                    (Ty::Opt(Box::new(ty)), vec!["default".into(), "skip_serializing_if = \"Option::is_none\"".into()])
                };
                fields.push(Field { ident, rename, ty, attrs, doc });
                continue;
            }
            let fchain = [chain.to_vec(), vec![key.to_pascal_case()]].concat();
            let (base, nullable) = self.resolve(fs, module, &fchain, &fpath)?;
            let mut attrs: Vec<String> = Vec::new();
            let ty = match base {
                Ty::Vec(_) | Ty::Map(_) => {
                    if nullable {
                        attrs.push("default".into());
                        attrs.push("deserialize_with = \"crate::wire::null_as_default\"".into());
                    } else if !is_required {
                        attrs.push("default".into());
                    }
                    if !is_required {
                        let check = if matches!(base, Ty::Vec(_)) {
                            "Vec::is_empty"
                        } else {
                            "std::collections::BTreeMap::is_empty"
                        };
                        attrs.push(format!("skip_serializing_if = \"{check}\""));
                    }
                    base
                }
                Ty::Value => {
                    if !is_required {
                        attrs.push("default".into());
                        attrs.push("skip_serializing_if = \"serde_json::Value::is_null\"".into());
                    }
                    base
                }
                other if nullable || !is_required => {
                    attrs.push("default".into());
                    if !is_required {
                        attrs.push("skip_serializing_if = \"Option::is_none\"".into());
                    }
                    Ty::Opt(Box::new(other))
                }
                other => other,
            };
            fields.push(Field { ident, rename, ty, attrs, doc });
        }
        Ok(fields)
    }

    /// Generates the params struct, the `Output`, and the `Method` impl for one core method.
    fn core_method(&mut self, m: &CoreMethod, ordered: &BTreeSet<String>) -> Result<()> {
        let params = m.leaf.to_pascal_case();
        let leaf_mod = format!("{}::{}", m.ns, m.leaf);
        let mut doc = m.raw["description"].as_str().unwrap_or_default().to_owned();
        let _ = write!(doc, "\n\nCalls `{}`. The result is [`{}::Output`].", m.name, m.leaf);
        if ordered.contains(&m.name) {
            doc.push_str("\n\nRuns in order with the other ordered methods on its connection: the server waits for the ordered call before it to finish.");
        }
        if m.raw["local"].as_bool() == Some(true) {
            doc.push_str("\n\nThe server accepts it only over its local socket.");
        }
        append_notes(&mut doc, &m.raw["validation_notes"], &m.raw["request_example"], "Example arguments");
        self.top_params(m.raw.get("input_schema"), &m.ns, &params, &leaf_mod, doc, &format!("{}#input", m.name))?;
        self.top_output(
            m.raw.get("output_schema"),
            &leaf_mod,
            &params,
            &m.raw["response_example"],
            &format!("{}#output", m.name),
        )?;
        self.module(&m.ns).code.push(format!(
            "impl crate::method::Method for {params} {{ const NAME: &'static str = {name:?}; const ORDERED: bool = {ord}; type Output = {leaf}::Output; }}",
            name = m.name,
            ord = ordered.contains(&m.name),
            leaf = ident_for(&m.leaf),
        ));
        self.module(&leaf_mod).doc = Some(format!("Types for [`super::{params}`] (`{}`).", m.name));
        Ok(())
    }

    fn top_params(
        &mut self,
        schema: Option<&Value>,
        module: &str,
        name: &str,
        nested_mod: &str,
        doc: String,
        path: &str,
    ) -> Result<()> {
        let doc = if doc.trim().is_empty() { format!("Appears at `{path}`.") } else { doc };
        let empty = serde_json::json!({"type": "object", "properties": {}});
        let s = schema.unwrap_or(&empty);
        let (types, _) = types_of(s)?;
        if types.first().map(String::as_str) != Some("object") && !types.is_empty() {
            bail!("{path} isn't an object");
        }
        let fp = format!("top:{path}");
        if self.module(module).names.insert(name.to_owned(), fp).is_some() {
            bail!("two types named {module}::{name}");
        }
        let idx = self.module(module).types.len();
        self.module(module).types.push(TypeDef { name: name.to_owned(), doc: Some(doc), def: Def::Struct(vec![]) });
        let fields = self.fields(s, nested_mod, &[name.to_owned()], path)?;
        self.module(module).types[idx].def = Def::Struct(fields);
        Ok(())
    }

    fn top_output(
        &mut self,
        schema: Option<&Value>,
        module: &str,
        hint: &str,
        example: &Value,
        path: &str,
    ) -> Result<()> {
        let mut doc = String::from("The result.");
        append_notes(&mut doc, &Value::Null, example, "Example");
        let Some(s) = schema else {
            self.module(module).types.push(TypeDef {
                name: "Output".into(),
                doc: Some("The result, which the server doesn't describe with a schema.".into()),
                def: Def::Alias(Ty::Value),
            });
            return Ok(());
        };
        let has_props = s.get("properties").and_then(Value::as_object).is_some_and(|p| !p.is_empty());
        if has_props {
            if let Some((name, _)) = self.shared.get(&fingerprint(s)).cloned() {
                let ty = self.object(s, module, &[name], path)?;
                self.module(module).types.push(TypeDef { name: "Output".into(), doc: Some(doc), def: Def::Alias(ty) });
                return Ok(());
            }
            self.module(module).names.insert("Output".into(), format!("top:{path}"));
            let idx = self.module(module).types.len();
            self.module(module).types.push(TypeDef { name: "Output".into(), doc: Some(doc), def: Def::Struct(vec![]) });
            let fields = self.fields(s, module, &[hint.to_owned()], path)?;
            self.module(module).types[idx].def = Def::Struct(fields);
        } else {
            let (ty, nullable) = self.resolve(s, module, &[hint.to_owned()], path)?;
            let ty = if nullable { Ty::Opt(Box::new(ty)) } else { ty };
            self.module(module).types.push(TypeDef { name: "Output".into(), doc: Some(doc), def: Def::Alias(ty) });
        }
        Ok(())
    }

    fn creator(&mut self, creator: &str, short: &str, bt: &Value, info: Option<&Value>) -> Result<()> {
        let title = info.and_then(|i| i["title"].as_str()).unwrap_or(creator);
        let desc = info.and_then(|i| i["description"].as_str()).unwrap_or("");
        self.module(short).doc = Some(format!("{title} blocks (`{creator}`).\n\n{desc}"));
        self.module(short).code.push(format!("/// The creator's name.\npub const CREATOR: &str = {creator:?};"));

        for bm in bt["methods"].as_array().ok_or_else(|| anyhow!("block type without methods"))? {
            let short_name = bm["name"].as_str().ok_or_else(|| anyhow!("block method without a name"))?;
            let full_name = bm["invoke"]["method"].as_str().ok_or_else(|| anyhow!("block method without invoke"))?;
            if full_name != format!("{creator}.{short_name}") {
                bail!("block method {short_name} is invoked as {full_name}");
            }
            let params = short_name.to_pascal_case();
            let leaf_mod = format!("{short}::{}", short_name.to_snake_case());
            let mut doc = bm["description"].as_str().unwrap_or_default().to_owned();
            let _ = write!(
                doc,
                "\n\nCalls `{full_name}` on a block. The result is [`{}::Output`].",
                short_name.to_snake_case()
            );
            append_notes(&mut doc, &bm["validation_notes"], &Value::Null, "");
            self.top_params(bm.get("args_schema"), short, &params, &leaf_mod, doc, &format!("{full_name}#input"))?;
            self.top_output(bm.get("output_schema"), &leaf_mod, &params, &Value::Null, &format!("{full_name}#output"))?;
            self.module(short).code.push(format!(
                "impl crate::method::BlockMethod for {params} {{ const CREATOR: &'static str = {creator:?}; const NAME: &'static str = {full_name:?}; const SHORT_NAME: &'static str = {short_name:?}; type Output = {leaf}::Output; }}",
                leaf = ident_for(&short_name.to_snake_case()),
            ));
            self.module(&leaf_mod).doc = Some(format!("Types for [`super::{params}`] (`{full_name}`)."));
        }

        let Some(info) = info else { return Ok(()) };
        for f in info["flavors"].as_array().into_iter().flatten() {
            let flavor = f["flavor"].as_str().ok_or_else(|| anyhow!("flavor without a name"))?;
            let fname = f["name"].as_str().ok_or_else(|| anyhow!("flavor without a short name"))?;
            let fdesc = f["description"].as_str().unwrap_or_default();
            self.module(short).code.push(format!(
                "#[doc = {doc:?}]\npub const {konst}_FLAVOR: &str = {flavor:?};",
                doc = format!(" The `{fname}` flavor. {fdesc}"),
                konst = fname.to_shouty_snake_case(),
            ));
            if let Some(s) = f.get("options_schema") {
                let name = format!("{}Options", fname.to_pascal_case());
                let doc =
                    format!("Options for the `{flavor}` flavor, for [`crate::layout::Layout`] block nodes.\n\n{fdesc}");
                let nested = format!("{short}::{}_options", fname.to_snake_case());
                self.top_params(Some(s), short, &name, &nested, doc, &format!("flavor:{flavor}"))?;
                self.module(short).code.push(format!(
                    "impl crate::layout::FlavorOptions for {name} {{ const FLAVOR: &'static str = {flavor:?}; }}"
                ));
                self.module(&nested).doc = Some(format!("Types for [`super::{name}`]."));
            }
        }

        let events = info["api"]["events"].as_object();
        if let Some(events) = events.filter(|e| !e.is_empty()) {
            let emod = format!("{short}::events");
            self.module(&emod).doc =
                Some(format!("Events that `{creator}` blocks send, inside a session's `block_event`."));
            let mut variants = Vec::new();
            for (ename, s) in events {
                let sname = ename.to_pascal_case();
                let doc = s["description"].as_str().unwrap_or_default().to_owned();
                let nested = format!("{emod}::{}", ename.to_snake_case());
                self.top_params(
                    Some(s),
                    &emod,
                    &sname,
                    &nested,
                    doc.clone(),
                    &format!("block_event:{creator}.{ename}"),
                )?;
                variants.push((ename.clone(), sname, doc));
            }
            self.module(&emod).code.push(event_enum(
                "Event",
                "An event from a block of this creator.",
                &variants,
                None,
            ));
        }
        Ok(())
    }

    fn events(&mut self, events: &[Value]) -> Result<()> {
        self.module("events").doc = Some("Server and session events, sent on the control connection.".into());
        let mut server = Vec::new();
        let mut session = Vec::new();
        for ev in events {
            let name = ev["name"].as_str().ok_or_else(|| anyhow!("event without a name"))?;
            let sname = name.to_pascal_case();
            let doc = ev["description"].as_str().unwrap_or_default().to_owned();
            let nested = format!("events::{}", name.to_snake_case());
            self.top_params(Some(&ev["schema"]), "events", &sname, &nested, doc.clone(), &format!("event:{name}"))?;
            match ev["scope"].as_str() {
                Some("server") => server.push((name.to_owned(), sname, doc)),
                Some("session") => session.push((name.to_owned(), sname, doc)),
                other => bail!("event {name} has scope {other:?}"),
            }
        }
        if server.iter().chain(&session).any(|(n, _, _)| n == "session_event") {
            bail!("an event is named session_event, which the envelope already uses");
        }
        self.module("events").code.push(event_enum(
            "ServerEvent",
            "An event on the control connection: a server event, or a session event inside its envelope.",
            &server,
            Some(("session_event", "Session", "SessionEnvelope", "An event that happened in a session.")),
        ));
        self.module("events").code.push(event_enum(
            "SessionEvent",
            "An event that happened in a session.",
            &session,
            None,
        ));
        self.module("events").code.push(
            "/// The `session_event` wrapper: which session an event came from.\n\
             #[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]\n\
             pub struct SessionEnvelope {\n\
                 /// The session the event happened in.\n\
                 pub session_id: String,\n\
                 /// The event.\n\
                 pub event: SessionEvent,\n\
             }"
            .into(),
        );
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Rendering
    // -----------------------------------------------------------------------------------------

    fn defaultable(&self, ty: &Ty, defs: &HashMap<String, &TypeDef>, seen: &mut HashSet<String>) -> bool {
        match ty {
            Ty::Named(p) => {
                if !seen.insert(p.clone()) {
                    return true;
                }
                match defs.get(p).map(|d| &d.def) {
                    Some(Def::Struct(fields)) => fields.iter().all(|f| self.defaultable(&f.ty, defs, seen)),
                    Some(Def::Alias(t)) => self.defaultable(t, defs, seen),
                    _ => false,
                }
            }
            Ty::Boxed(t) => self.defaultable(t, defs, seen),
            Ty::Raw { default, .. } => *default,
            _ => true,
        }
    }

    fn render(
        &self,
        methods: &[CoreMethod],
        creators: &[(String, String)],
        ordered: &BTreeSet<String>,
        source: &Value,
        revision: u64,
    ) -> Result<BTreeMap<String, String>> {
        let mut defs: HashMap<String, &TypeDef> = HashMap::new();
        for (path, m) in &self.modules {
            for t in &m.types {
                defs.insert(full(path, &t.name), t);
            }
        }

        // Build a module tree so nested modules render inline in their top-level file.
        #[derive(Default)]
        struct Node {
            code: String,
            doc: Option<String>,
            children: BTreeMap<String, Node>,
        }
        let mut root = Node::default();
        for (path, m) in &self.modules {
            let mut node = &mut root;
            for seg in path.split("::") {
                node = node.children.entry(seg.to_owned()).or_default();
            }
            node.doc = Some(m.doc.clone().unwrap_or_else(|| format!("Methods named `{}.*`.", path.replace("::", "."))));
            for t in &m.types {
                node.code.push_str(&self.render_type(path, t, &defs));
            }
            for c in &m.code {
                node.code.push_str(c);
                node.code.push('\n');
            }
        }
        fn render_node(name: &str, node: &Node, out: &mut String) {
            if let Some(d) = &node.doc {
                out.push_str(&doc_attrs(d));
            }
            let _ = writeln!(out, "pub mod {} {{", ident_for(name));
            out.push_str(&node.code);
            for (n, c) in &node.children {
                render_node(n, c, out);
            }
            out.push_str("}\n");
        }

        let mut files = BTreeMap::new();
        let mut mod_rs = String::new();
        let rex_version = source["rex_version"].as_str().unwrap_or("unknown");
        let _ = write!(
            mod_rs,
            "#![doc = {doc:?}]\n#![allow(rustdoc::invalid_html_tags, rustdoc::broken_intra_doc_links, rustdoc::bare_urls, clippy::large_enum_variant, clippy::doc_lazy_continuation, clippy::too_long_first_doc_paragraph)]\n",
            doc = format!(
                " Typed API generated from Rex {rex_version}, API revision {revision}.\n\n Every core method has a params struct that implements [`crate::Method`]; block methods\n implement [`crate::BlockMethod`]. Shapes shared between methods live in [`types`]."
            ),
        );
        let _ = writeln!(
            mod_rs,
            "/// The API revision these types describe. The client asks the server for exactly this revision, and\n/// newer servers translate their messages to it.\npub const API_REVISION: u32 = {revision};"
        );
        let _ = writeln!(
            mod_rs,
            "/// The Rex version the schema snapshot was taken from.\npub const SNAPSHOT_REX_VERSION: &str = {rex_version:?};"
        );
        let names: Vec<String> = methods.iter().map(|m| format!("{:?}", m.name)).collect();
        let _ = writeln!(
            mod_rs,
            "/// Every core method at [`API_REVISION`].\npub const METHODS: &[&str] = &[{}];",
            names.join(", ")
        );
        let ord: Vec<String> = ordered.iter().map(|m| format!("{m:?}")).collect();
        let _ = writeln!(
            mod_rs,
            "/// Methods the server runs one at a time, in the order they arrive on a connection.\npub const ORDERED_METHODS: &[&str] = &[{}];",
            ord.join(", ")
        );

        for (name, node) in &root.children {
            let mut text = String::from(
                "#![allow(rustdoc::invalid_html_tags, rustdoc::broken_intra_doc_links, rustdoc::bare_urls, clippy::doc_lazy_continuation, clippy::too_long_first_doc_paragraph, clippy::large_enum_variant)]\n",
            );
            if let Some(d) = &node.doc {
                text.push_str(&inner_doc_attrs(d));
            }
            text.push_str(&node.code);
            for (n, c) in &node.children {
                render_node(n, c, &mut text);
            }
            let _ = writeln!(mod_rs, "pub mod {};", ident_for(name));
            files.insert(format!("{name}.rs"), text);
        }

        // Typed block events, keyed by creator.
        let with_events: Vec<&(String, String)> =
            creators.iter().filter(|(_, s)| self.modules.contains_key(&format!("{s}::events"))).collect();
        let mut be = String::from(
            "/// A `block_event` decoded by its creator. See [`events::BlockEvent::decode`].\n#[derive(Debug, Clone, PartialEq)]\n#[non_exhaustive]\npub enum BlockEventKind {\n",
        );
        for (c, s) in &with_events {
            let _ = writeln!(
                be,
                "#[doc = {:?}] {}({}::events::Event),",
                format!(" An event from a `{c}` block."),
                s.to_pascal_case(),
                ident_for(s)
            );
        }
        be.push_str("/// An event from a creator this crate doesn't know.\nOther {\n/// The creator that made the block.\ncreator: String,\n/// The event's name.\nname: String,\n/// The event's fields.\npayload: serde_json::Value,\n},\n}\n");
        be.push_str("impl events::BlockEvent {\n/// Decodes the event's payload using its creator's schema.\npub fn decode(&self) -> BlockEventKind {\nmatch self.creator_name.as_deref() {\n");
        for (c, s) in &with_events {
            let _ = writeln!(
                be,
                "Some({c:?}) => BlockEventKind::{}({}::events::Event::from_parts(&self.name, self.payload.clone())),",
                s.to_pascal_case(),
                ident_for(s)
            );
        }
        be.push_str("_ => BlockEventKind::Other { creator: self.creator_name.clone().unwrap_or_default(), name: self.name.clone(), payload: self.payload.clone() },\n}\n}\n}\n");
        mod_rs.push_str(&be);

        // Contract hooks: decode and re-encode a value through a method's types, for tests that
        // check every server example against the generated code.
        let mut c = String::from(
            "#[doc(hidden)]\npub mod contract {\nuse serde_json::Value;\nfn rt<T: serde::Serialize + serde::de::DeserializeOwned>(v: Value) -> Result<Value, serde_json::Error> { serde_json::to_value(serde_json::from_value::<T>(v)?) }\n",
        );
        c.push_str("/// Round-trips a method's arguments. `None` if the method is unknown.\npub fn params(method: &str, v: Value) -> Option<Result<Value, serde_json::Error>> {\nSome(match method {\n");
        for m in methods {
            let _ = writeln!(c, "{:?} => rt::<super::{}::{}>(v),", m.name, ns_path(&m.ns), m.leaf.to_pascal_case());
        }
        c.push_str("_ => return None,\n})\n}\n");
        c.push_str("/// Round-trips a method's result. `None` if the method is unknown.\npub fn output(method: &str, v: Value) -> Option<Result<Value, serde_json::Error>> {\nSome(match method {\n");
        for m in methods {
            let _ = writeln!(c, "{:?} => rt::<super::{}::{}::Output>(v),", m.name, ns_path(&m.ns), ident_for(&m.leaf));
        }
        c.push_str("_ => return None,\n})\n}\n");
        for (kind, suffix) in [("block_params", ""), ("block_output", "::Output")] {
            let _ = write!(
                c,
                "/// Round-trips a block method's {}. `None` if the method is unknown.\npub fn {kind}(method: &str, v: Value) -> Option<Result<Value, serde_json::Error>> {{\nSome(match method {{\n",
                if suffix.is_empty() { "arguments" } else { "result" }
            );
            for (path, m) in &self.modules {
                for code in &m.code {
                    if let Some(rest) = code.strip_prefix("impl crate::method::BlockMethod for ") {
                        let ty = rest.split_whitespace().next().unwrap_or_default();
                        let name = code
                            .split("const NAME: &'static str = ")
                            .nth(1)
                            .and_then(|r| r.split(';').next())
                            .unwrap_or_default();
                        let target = if suffix.is_empty() {
                            format!("super::{}::{ty}", ns_path(path))
                        } else {
                            format!("super::{}::{}{suffix}", ns_path(path), ident_for(&ty.to_snake_case()))
                        };
                        let _ = writeln!(c, "{name} => rt::<{target}>(v),");
                    }
                }
            }
            c.push_str("_ => return None,\n})\n}\n");
        }
        c.push_str("}\n");
        mod_rs.push_str(&c);
        files.insert("mod.rs".into(), mod_rs);
        Ok(files)
    }

    fn render_type(&self, module: &str, t: &TypeDef, defs: &HashMap<String, &TypeDef>) -> String {
        let mut out = String::new();
        if let Some(d) = &t.doc {
            out.push_str(&doc_attrs(d));
        }
        match &t.def {
            Def::Struct(fields) => {
                let default = self.defaultable(&Ty::Named(full(module, &t.name)), defs, &mut HashSet::new());
                let _ = writeln!(
                    out,
                    "#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize{})]\npub struct {} {{",
                    if default { ", Default" } else { "" },
                    t.name
                );
                for f in fields {
                    if let Some(d) = &f.doc {
                        out.push_str(&doc_attrs(d));
                    }
                    let mut attrs = f.attrs.clone();
                    if let Some(r) = &f.rename {
                        attrs.insert(0, format!("rename = {r:?}"));
                    }
                    if !attrs.is_empty() {
                        let _ = writeln!(out, "#[serde({})]", attrs.join(", "));
                    }
                    let _ = writeln!(out, "pub {}: {},", f.ident, f.ty.render());
                }
                out.push_str("}\n");
            }
            Def::StrEnum(values) => {
                let _ = writeln!(out, "pub enum {} {{", t.name);
                let mut seen = HashSet::new();
                for v in values {
                    let mut variant = v.to_pascal_case();
                    if variant.is_empty() || variant.starts_with(|c: char| c.is_ascii_digit()) {
                        variant = format!("V{variant}");
                    }
                    if variant == "Unknown" || variant == "Self" {
                        variant.push('_');
                    }
                    assert!(seen.insert(variant.clone()), "duplicate enum variant {variant} in {}", t.name);
                    let _ = writeln!(out, "{variant} => {v:?},");
                }
                out.push_str("}\n");
                // Wrap the enum in the macro that adds `Unknown(String)` and serde impls.
                out = format!("crate::wire::string_enum! {{\n{out}}}\n");
            }
            Def::Untagged(variants) => {
                let _ = writeln!(
                    out,
                    "#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]\n#[serde(untagged)]\npub enum {} {{",
                    t.name
                );
                for (n, ty) in variants {
                    let _ = writeln!(out, "#[doc = \" The {} form.\"]\n{n}({}),", n.to_lowercase(), ty.render());
                }
                out.push_str("}\n");
            }
            Def::Alias(ty) => {
                let _ = writeln!(out, "pub type {} = {};", t.name, ty.render());
            }
        }
        out
    }
}

/// An enum over a set of events, tagged on the wire as `{"type": name, "payload": {...}}`, that
/// keeps events it can't decode as `Other`.
fn event_enum(
    name: &str,
    doc: &str,
    variants: &[(String, String, String)],
    envelope: Option<(&str, &str, &str, &str)>,
) -> String {
    let mut s = String::new();
    let _ = writeln!(s, "{}#[derive(Debug, Clone, PartialEq)]\n#[non_exhaustive]\npub enum {name} {{", doc_attrs(doc));
    for (wire, v, d) in variants {
        let d = if d.trim().is_empty() { format!("The `{wire}` event.") } else { d.clone() };
        let _ = writeln!(s, "{}{v}({v}),", doc_attrs(&d));
    }
    if let Some((_, v, ty, d)) = envelope {
        let _ = writeln!(s, "{}{v}({ty}),", doc_attrs(d));
    }
    s.push_str("/// An event this crate doesn't know, or one whose payload didn't match its schema.\nOther(crate::wire::RawEvent),\n}\n");

    let _ = writeln!(s, "impl {name} {{");
    s.push_str("/// Decodes an event from its name and payload. Never fails: anything that doesn't decode is kept as [`Self::Other`].\npub fn from_parts(name: &str, payload: serde_json::Value) -> Self {\nmatch name {\n");
    for (wire, v, _) in variants {
        let _ = writeln!(s, "{wire:?} => crate::wire::decode_event(name, payload, Self::{v}, Self::Other),");
    }
    if let Some((wire, v, _, _)) = envelope {
        let _ = writeln!(s, "{wire:?} => crate::wire::decode_event(name, payload, Self::{v}, Self::Other),");
    }
    s.push_str("_ => Self::Other(crate::wire::RawEvent::new(name, payload)),\n}\n}\n");
    s.push_str(
        "/// The event's name on the wire, such as `session_created`.\npub fn name(&self) -> &str {\nmatch self {\n",
    );
    for (wire, v, _) in variants {
        let _ = writeln!(s, "Self::{v}(_) => {wire:?},");
    }
    if let Some((wire, v, _, _)) = envelope {
        let _ = writeln!(s, "Self::{v}(_) => {wire:?},");
    }
    s.push_str("Self::Other(raw) => &raw.name,\n}\n}\n");
    s.push_str("/// The event's payload as JSON.\npub fn payload(&self) -> serde_json::Value {\nmatch self {\n");
    for (_, v, _) in variants {
        let _ = writeln!(s, "Self::{v}(p) => serde_json::to_value(p).unwrap_or_default(),");
    }
    if let Some((_, v, _, _)) = envelope {
        let _ = writeln!(s, "Self::{v}(p) => serde_json::to_value(p).unwrap_or_default(),");
    }
    s.push_str("Self::Other(raw) => raw.payload.clone(),\n}\n}\n}\n");
    let _ = writeln!(
        s,
        "impl serde::Serialize for {name} {{ fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {{ crate::wire::RawEvent::new(self.name(), self.payload()).serialize(s) }} }}\n\
         impl<'de> serde::Deserialize<'de> for {name} {{ fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {{ let raw = crate::wire::RawEvent::deserialize(d)?; Ok(Self::from_parts(&raw.name, raw.payload)) }} }}"
    );
    s
}

fn append_notes(doc: &mut String, notes: &Value, example: &Value, example_title: &str) {
    if let Some(notes) = notes.as_array().filter(|n| !n.is_empty()) {
        doc.push_str("\n\n# Notes\n");
        for n in notes.iter().filter_map(Value::as_str) {
            let _ = write!(doc, "\n- {n}");
        }
    }
    if let Some(ex) = example.as_str().filter(|e| !e.is_empty()) {
        let _ = write!(doc, "\n\n# {example_title}\n\n```json\n{ex}\n```");
    }
}

fn doc_attrs(doc: &str) -> String {
    doc.lines().map(|l| format!("#[doc = {:?}]\n", format!(" {l}").trim_end())).collect::<String>()
}

fn inner_doc_attrs(doc: &str) -> String {
    doc.lines().map(|l| format!("#![doc = {:?}]\n", format!(" {l}").trim_end())).collect::<String>()
}

const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "dyn", "else", "enum", "extern", "false", "fn", "for", "if",
    "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return", "static", "struct", "trait",
    "true", "type", "unsafe", "use", "where", "while", "abstract", "become", "box", "do", "final", "gen", "macro",
    "override", "priv", "try", "typeof", "unsized", "virtual", "yield",
];

fn ident_for(name: &str) -> String {
    if KEYWORDS.contains(&name) { format!("r#{name}") } else { name.to_owned() }
}

fn ns_path(ns: &str) -> String {
    ns.split("::").map(ident_for).collect::<Vec<_>>().join("::")
}

/// A type's doc: its schema description, or where in the API it appears.
fn describe(s: &Value, path: &str) -> String {
    match s.get("description").and_then(Value::as_str) {
        Some(d) if !d.trim().is_empty() => d.to_owned(),
        _ => format!("Appears at `{path}`."),
    }
}

/// A Rust field name for a JSON key, and the serde rename if they differ.
fn field_ident(key: &str) -> Result<(String, Option<String>)> {
    let snake = key.to_snake_case();
    if snake.is_empty() {
        bail!("empty field name");
    }
    let snake = if snake.starts_with(|c: char| c.is_ascii_digit()) { format!("f_{snake}") } else { snake };
    let ident = match snake.as_str() {
        "self" | "super" | "crate" | "Self" => format!("{snake}_"),
        _ => ident_for(&snake),
    };
    let rename = (snake != key).then(|| key.to_owned());
    Ok((ident, rename))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singulars() {
        assert_eq!(singular("Windows"), "Window");
        assert_eq!(singular("Entries"), "Entry");
        assert_eq!(singular("Processes"), "Process");
        assert_eq!(singular("Status"), "Status");
        assert_eq!(singular("Data"), "DataItem");
    }

    #[test]
    fn fingerprints_ignore_descriptions_and_key_order() {
        let a = serde_json::json!({"type": "object", "description": "x", "properties": {"a": {"type": "string"}, "b": {"type": "string"}}});
        let b = serde_json::json!({"properties": {"b": {"type": "string", "description": "y"}, "a": {"type": "string"}}, "type": "object"});
        assert_eq!(fingerprint(&a), fingerprint(&b));
    }
}
