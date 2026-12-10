//! Maintainer tasks for rex-rs.
//!
//! ```text
//! cargo xtask fetch [--server ADDR | --rex PATH] [--summary FILE]
//!                                     # snapshot the API from a Rex server into crates/rex/schema
//! cargo xtask generate                # regenerate crates/rex/src/api from the snapshot
//! cargo xtask check                   # fail if the generated code is out of date with the snapshot
//! cargo xtask diff OLD_SCHEMA_DIR      # summarize API changes between two snapshots
//! cargo xtask compat [--rex PATH]...   # test against Rex servers and update COMPATIBILITY.md
//! ```
//!
//! `fetch` prints the same summary of what changed since the previous snapshot.
//!
//! `fetch` talks to the server named by `--server`, then `REX_SERVER`, then the platform's default
//! socket, the same order the library uses.

mod codegen;
mod compat;
mod diff;
mod fetch;
mod llms;

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let rest: Vec<String> = args.collect();
    let root = workspace_root();
    let schema_dir = root.join("crates/rex/schema");
    let out_dir = root.join("crates/rex/src/api");
    match cmd.as_str() {
        "fetch" => {
            // `--rex PATH` starts that Rex binary isolated, fetches from it, and stops it.
            let isolated = flag(&rest, "--rex").map(|p| compat::Isolated::start(Path::new(&p))).transpose()?;
            let server = isolated.as_ref().map(|i| i.address()).or_else(|| flag(&rest, "--server"));
            let before = diff::Surface::from_dir(&schema_dir);
            fetch::fetch(server.as_deref(), &schema_dir)?;
            drop(isolated);
            // Deriving is part of fetching, so the snapshot is always self-consistent.
            llms::derive(&schema_dir)?;
            codegen::generate(&schema_dir, &out_dir, false)?;
            println!("fetched schema into {} and regenerated", schema_dir.display());
            let after = diff::Surface::from_dir(&schema_dir).context("reading the new snapshot")?;
            let summary = match before.as_ref().and_then(|b| diff::summarize(b, &after)) {
                Some(summary) => format!("API changes:\n\n{summary}"),
                None if before.is_some() => "no API changes".to_owned(),
                None => "no earlier snapshot to compare with".to_owned(),
            };
            println!("\n{summary}");
            if let Some(path) = flag(&rest, "--summary") {
                std::fs::write(&path, format!("{summary}\n")).with_context(|| format!("writing {path}"))?;
            }
            println!("\nrun `cargo xtask compat` to record this server in COMPATIBILITY.md");
        }
        "compat" => compat::run(&root, &rest)?,
        "diff" => {
            // Compares the snapshot with the one in another checkout or git ref's files.
            let other = rest.first().map(PathBuf::from).context("usage: cargo xtask diff <old schema dir>")?;
            let old = diff::Surface::from_dir(&other).context("reading the old snapshot")?;
            let new = diff::Surface::from_dir(&schema_dir).context("reading the snapshot")?;
            println!("{}", diff::summarize(&old, &new).unwrap_or_else(|| "no API changes".into()));
        }
        "derive" => llms::derive(&schema_dir)?,
        "generate" => {
            codegen::generate(&schema_dir, &out_dir, false)?;
            println!("generated {}", out_dir.display());
        }
        "check" => {
            llms::check(&schema_dir)?;
            codegen::generate(&schema_dir, &out_dir, true)?;
            println!("generated code is up to date");
        }
        _ => bail!(
            "usage: cargo xtask <fetch [--server ADDR | --rex PATH] [--summary FILE] | derive | generate | check | diff OLD_SCHEMA_DIR | compat [--server ADDR] [--rex PATH] [--no-live] [--no-record] [--json FILE] [--render]>"
        ),
    }
    Ok(())
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1).cloned())
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("xtask lives in the workspace root").to_path_buf()
}

pub(crate) fn read_json(path: &Path) -> Result<serde_json::Value> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

pub(crate) fn write_json(path: &Path, value: &serde_json::Value) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}
