//! `cargo xtask compat`: tests this crate against Rex servers and records the results in the
//! compatibility matrix (`compat/results.json`, rendered as `COMPATIBILITY.md`).
//!
//! For each server it checks three things:
//!
//! 1. The handshake. The crate speaks exactly one API revision. The server accepts it when the
//!    revision is within the range it speaks; a server that has dropped it refuses with 1008.
//! 2. The live test suite (`crates/rex/tests/live.rs`), run against that server.
//! 3. API drift: what the server's API has that the crate's schema snapshot doesn't. A newer
//!    server translates its messages to the crate's revision, so drift means unused features, not
//!    breakage, until the server stops speaking the revision.
//!
//! Servers come from `--server ADDR` (a running server), `--rex PATH` (a Rex binary, started
//! isolated on its own socket and state directory, then stopped), or the running server that
//! `REX_SERVER` or the default socket names.

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const RESULTS: &str = "compat/results.json";
const REPORT: &str = "COMPATIBILITY.md";

pub fn run(root: &Path, args: &[String]) -> Result<()> {
    let mut servers: Vec<Option<String>> = Vec::new();
    let mut binaries: Vec<PathBuf> = Vec::new();
    let mut live = true;
    let mut record = true;
    let mut json_out: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--server" => servers.push(Some(it.next().context("--server needs an address")?.clone())),
            "--rex" => binaries.push(PathBuf::from(it.next().context("--rex needs a path to a Rex binary")?)),
            "--no-live" => live = false,
            "--no-record" => record = false,
            "--json" => json_out = Some(PathBuf::from(it.next().context("--json needs a file path")?)),
            "--render" => return render(root),
            other => bail!("unknown argument {other}; see `cargo xtask compat --help` in xtask/src/compat.rs"),
        }
    }
    if servers.is_empty() && binaries.is_empty() {
        servers.push(None);
    }

    let mut rows = Vec::new();
    for server in &servers {
        rows.push(check(root, server.as_deref(), live)?);
    }
    for bin in &binaries {
        let isolated = Isolated::start(bin)?;
        let row = check(root, Some(&isolated.address()), live);
        drop(isolated);
        rows.push(row?);
    }

    let mut broken = false;
    for r in &rows {
        println!("{}", summary_line(r));
        broken |= r["result"] == "incompatible" || r["live"]["failed"].as_u64().unwrap_or(0) > 0;
    }
    if let Some(path) = &json_out {
        crate::write_json(path, &Value::Array(rows.clone()))?;
    }
    if record {
        let mut results = load(root)?;
        for r in rows {
            upsert(&mut results, r);
        }
        crate::write_json(&root.join(RESULTS), &results)?;
        render(root)?;
        println!("recorded in {RESULTS} and {REPORT}");
    }
    if broken {
        bail!("this crate doesn't work with at least one server");
    }
    Ok(())
}

/// Checks one server and returns its row for the matrix.
fn check(root: &Path, server: Option<&str>, live: bool) -> Result<Value> {
    let schema_dir = root.join("crates/rex/schema");
    let source = crate::read_json(&schema_dir.join("source.json"))?;
    let revision = source["api_revision"].as_u64().context("source.json has no api_revision")?;

    let probe = crate::fetch::probe(server, revision)?;
    let v = &probe.version;
    let rex_version = v["rex_version"].as_str().unwrap_or("unknown").to_owned();
    println!("checking Rex {rex_version} at {}", server.unwrap_or("the default server"));

    let (server_min, server_max, result, note) = match (&probe.welcome, &probe.refused) {
        (Some(w), _) => {
            let max = w["api_server_revision"].as_u64().unwrap_or(0);
            let min = w["api_min_revision"].as_u64().unwrap_or(0);
            let negotiated = w["api_revision"].as_u64().unwrap_or(0);
            if negotiated != revision {
                bail!("the server accepted the hello but chose revision {negotiated}, not {revision}");
            }
            let result = if max == revision { "exact" } else { "translated" };
            (Some(min), Some(max), result, String::new())
        }
        (None, Some((code, reason))) => {
            (None, v["api_revision"].as_u64(), "incompatible", format!("refused the handshake: {code} {reason}"))
        }
        (None, None) => bail!("the server closed the connection without a welcome or a reason"),
    };

    // API drift: snapshot this server into a scratch directory and compare. A server that can't
    // describe its API still gets a row, without drift.
    let drift = match drift(server, &schema_dir) {
        Ok(d) => d,
        Err(e) => {
            println!("  couldn't read the server's API description: {e:#}");
            Value::Null
        }
    };

    let live_result = if live && result != "incompatible" { Some(run_live(root, server)?) } else { None };

    Ok(json!({
        "rex_version": rex_version,
        "rex_commit": v["commit"],
        "platform": v["platform"],
        "server_revisions": [server_min, server_max],
        "rex_rs": crate_version(root)?,
        "rex_rs_commit": git_head(root),
        "api_revision": revision,
        "snapshot_rex_version": source["rex_version"],
        "result": result,
        "note": note,
        "live": live_result.unwrap_or(Value::Null),
        "api_drift": drift,
        "date": today(),
    }))
}

fn drift(server: Option<&str>, schema_dir: &Path) -> Result<Value> {
    let scratch = scratch_dir("rexdrift")?;
    let result = (|| {
        crate::fetch::fetch(server, &scratch)?;
        crate::llms::derive(&scratch)?;
        let old = crate::diff::Surface::from_dir(schema_dir).context("reading the snapshot")?;
        let new = crate::diff::Surface::from_dir(&scratch).context("reading the server's API")?;
        let (added, removed, changed) = crate::diff::counts(&old, &new);
        Ok(json!({"added": added, "removed": removed, "changed": changed}))
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

fn run_live(root: &Path, server: Option<&str>) -> Result<Value> {
    let mut cmd = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.current_dir(root)
        .args(["test", "-p", "rex-rs", "--test", "live", "--", "--test-threads=1"])
        .env("REX_LIVE", "1")
        .stdin(Stdio::null());
    if let Some(s) = server {
        cmd.env("REX_SERVER", s);
    }
    let out = cmd.output().context("running the live tests")?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut passed = 0;
    let mut failures = Vec::new();
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("test ") {
            if rest.ends_with("... ok") {
                passed += 1;
            } else if rest.ends_with("... FAILED") {
                failures.push(rest.trim_end_matches(" ... FAILED").to_owned());
            }
        }
    }
    if passed == 0 && failures.is_empty() {
        bail!("the live tests didn't run:\n{}", String::from_utf8_lossy(&out.stderr));
    }
    Ok(json!({"passed": passed, "failed": failures.len(), "failures": failures}))
}

/// A Rex server started from a binary on its own socket, state directory, and empty config, so
/// it touches nothing of the user's. Stopped when dropped.
pub(crate) struct Isolated {
    dir: PathBuf,
    child: Child,
}

impl Isolated {
    pub(crate) fn start(binary: &Path) -> Result<Self> {
        if !binary.exists() {
            bail!("no Rex binary at {}", binary.display());
        }
        // Unix socket paths are limited to about 100 bytes, so use a short temporary directory.
        let dir = scratch_dir("rexc")?;
        std::fs::create_dir_all(dir.join("state"))?;
        std::fs::write(dir.join("init.lua"), "")?;
        let log = std::fs::File::create(dir.join("server.log"))?;
        let child = Command::new(binary)
            .args(["server", "run", "--listen"])
            .arg(format!("unix://{}", dir.join("s.sock").display()))
            .arg("--state-dir")
            .arg(dir.join("state"))
            .arg("--config")
            .arg(dir.join("init.lua"))
            .arg("--restore=false")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .with_context(|| format!("starting {}", binary.display()))?;
        let me = Self { dir, child };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !me.dir.join("s.sock").exists() {
            if Instant::now() > deadline {
                let log = std::fs::read_to_string(me.dir.join("server.log")).unwrap_or_default();
                return Err(anyhow!("the server didn't start:\n{log}"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(me)
    }

    pub(crate) fn address(&self) -> String {
        format!("unix://{}", self.dir.join("s.sock").display())
    }
}

impl Drop for Isolated {
    fn drop(&mut self) {
        // SIGTERM lets it shut down cleanly; it saves nothing because it restores nothing.
        let _ = Command::new("kill").arg(self.child.id().to_string()).status();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn scratch_dir(prefix: &str) -> Result<PathBuf> {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn crate_version(root: &Path) -> Result<String> {
    let manifest = std::fs::read_to_string(root.join("crates/rex/Cargo.toml"))?;
    manifest
        .lines()
        .find_map(|l| l.strip_prefix("version = ").map(|v| v.trim_matches('"').to_owned()))
        .context("no version in crates/rex/Cargo.toml")
}

fn git_head(root: &Path) -> Value {
    Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| Value::String(String::from_utf8_lossy(&o.stdout).trim().to_owned()))
        .unwrap_or(Value::Null)
}

fn today() -> String {
    Command::new("date")
        .args(["-u", "+%Y-%m-%d"])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn load(root: &Path) -> Result<Value> {
    let path = root.join(RESULTS);
    if !path.exists() {
        std::fs::create_dir_all(path.parent().unwrap())?;
        return Ok(json!({"results": []}));
    }
    crate::read_json(&path)
}

/// Replaces the row for the same Rex version, platform, and rex-rs version, or adds one.
fn upsert(results: &mut Value, row: Value) {
    let rows = results["results"].as_array_mut().expect("results is an array");
    let key = |r: &Value| (r["rex_version"].clone(), r["platform"].clone(), r["rex_rs"].clone());
    rows.retain(|r| key(r) != key(&row));
    rows.push(row);
    rows.sort_by(|a, b| {
        version_key(b["rex_version"].as_str())
            .cmp(&version_key(a["rex_version"].as_str()))
            .then(version_key(b["rex_rs"].as_str()).cmp(&version_key(a["rex_rs"].as_str())))
            .then(a["platform"].as_str().cmp(&b["platform"].as_str()))
    });
}

fn version_key(v: Option<&str>) -> Vec<u64> {
    v.unwrap_or("").split(['.', '-', '+']).map(|p| p.parse().unwrap_or(0)).collect()
}

fn result_text(r: &Value) -> String {
    let failed = r["live"]["failed"].as_u64().unwrap_or(0);
    match r["result"].as_str() {
        Some("incompatible") => format!("❌ incompatible: {}", r["note"].as_str().unwrap_or("")),
        _ if failed > 0 => format!("❌ {failed} live tests fail"),
        Some("exact") if r["live"].is_null() => "✅ same revision (live tests not run)".into(),
        Some("exact") => "✅ same revision".into(),
        Some("translated") if r["live"].is_null() => "✅ newer server, translated (live tests not run)".into(),
        Some("translated") => "✅ newer server, translated".into(),
        _ => "?".into(),
    }
}

fn summary_line(r: &Value) -> String {
    format!(
        "  Rex {} ({}): {}",
        r["rex_version"].as_str().unwrap_or("?"),
        r["platform"].as_str().unwrap_or("?"),
        result_text(r)
    )
}

fn revisions(r: &Value) -> String {
    match (r["server_revisions"][0].as_u64(), r["server_revisions"][1].as_u64()) {
        (Some(a), Some(b)) => format!("{a}–{b}"),
        (None, Some(b)) => format!("…–{b}"),
        _ => "?".into(),
    }
}

/// Writes `COMPATIBILITY.md` from `compat/results.json`.
pub fn render(root: &Path) -> Result<()> {
    let results = load(root)?;
    let rows = results["results"].as_array().cloned().unwrap_or_default();
    let mut md = String::from(
        "# Compatibility\n\n\
         <!-- Generated by `cargo xtask compat` from compat/results.json. Don't edit by hand. -->\n\n\
         Each rex-rs release is generated from one Rex API revision and speaks only that revision. A\n\
         Rex server works with it when the server still speaks that revision: a server on the same\n\
         revision answers directly, and a newer one translates its messages to it. A server that no\n\
         longer speaks the revision, or an older one that doesn't speak it yet, refuses the connection\n\
         and the client returns `Error::NoCommonRevision`.\n\n\
         *API drift* counts the methods, events, and options a server has that differ from the\n\
         rex-rs snapshot (added, removed, changed). On a newer server that means features rex-rs\n\
         doesn't expose yet, not breakage; `cargo xtask fetch` regenerates the crate to use them.\n\n\
         ## rex-rs releases\n\n\
         | rex-rs | API revision | Generated from |\n| --- | --- | --- |\n",
    );
    let mut seen = std::collections::BTreeSet::new();
    for r in &rows {
        let v = r["rex_rs"].as_str().unwrap_or("?");
        if seen.insert(v.to_owned()) {
            md.push_str(&format!(
                "| {v} | {} | Rex {} |\n",
                r["api_revision"],
                r["snapshot_rex_version"].as_str().unwrap_or("?")
            ));
        }
    }
    md.push_str(
        "\n## Tested servers\n\n\
         | Rex | Platform | Server speaks revisions | rex-rs | Result | Live tests | API drift (+ / − / ~) | Tested |\n\
         | --- | --- | --- | --- | --- | --- | --- | --- |\n",
    );
    for r in &rows {
        let live = match r["live"].as_object() {
            Some(l) => {
                format!("{}/{}", l["passed"], l["passed"].as_u64().unwrap_or(0) + l["failed"].as_u64().unwrap_or(0))
            }
            None => "not run".into(),
        };
        let d = &r["api_drift"];
        let drift = if d.is_null() {
            "unknown".to_owned()
        } else {
            format!("{} / {} / {}", d["added"], d["removed"], d["changed"])
        };
        md.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |\n",
            r["rex_version"].as_str().unwrap_or("?"),
            r["platform"].as_str().unwrap_or("?"),
            revisions(r),
            r["rex_rs"].as_str().unwrap_or("?"),
            result_text(r),
            live,
            drift,
            r["date"].as_str().unwrap_or("?"),
        ));
    }
    md.push_str(
        "\n## Adding results\n\n\
         ```sh\n\
         cargo xtask compat                      # the running server (REX_SERVER or the default socket)\n\
         cargo xtask compat --rex /path/to/rex   # a Rex binary, started isolated and stopped after\n\
         cargo xtask compat --server ADDR        # any running server\n\
         ```\n\n\
         Add `--no-live` to check only the handshake and drift. Commit `compat/results.json` and this file.\n",
    );
    std::fs::write(root.join(REPORT), md)?;
    Ok(())
}
