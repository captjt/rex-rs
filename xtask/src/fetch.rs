//! Snapshot a running server's API description.
//!
//! This deliberately does not use the `rex` library crate: the library's generated code is built
//! from what this writes, so fetching must still work when the generated code is broken.

use anyhow::{Context, Result, anyhow, bail};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest, http::HeaderValue};

enum Addr {
    Unix(PathBuf),
    Tcp(String),
}

fn resolve(explicit: Option<&str>) -> Result<Addr> {
    let raw = explicit.map(str::to_owned).or_else(|| std::env::var("REX_SERVER").ok().filter(|s| !s.is_empty()));
    let Some(raw) = raw else {
        return Ok(Addr::Unix(default_socket()?));
    };
    if let Some(rest) = raw.strip_prefix("unix://") {
        let decoded = percent_encoding::percent_decode_str(rest).decode_utf8()?;
        return Ok(Addr::Unix(PathBuf::from(decoded.as_ref())));
    }
    for scheme in ["ws://", "http://"] {
        if let Some(rest) = raw.strip_prefix(scheme) {
            return Ok(Addr::Tcp(rest.trim_end_matches('/').to_owned()));
        }
    }
    if raw.starts_with("wss://") || raw.starts_with("https://") {
        bail!("xtask fetch only supports local servers (unix sockets or plain TCP); got {raw}");
    }
    if raw.starts_with('/') || raw.starts_with('~') {
        return Ok(Addr::Unix(PathBuf::from(raw)));
    }
    Ok(Addr::Tcp(raw))
}

fn default_socket() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| anyhow!("HOME is not set"))?;
    if cfg!(target_os = "macos") {
        return Ok(home.join("Library/Application Support/rex/server.sock"));
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return Ok(PathBuf::from(dir).join("rex/server.sock"));
    }
    let state = std::env::var_os("XDG_STATE_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local/state"));
    Ok(state.join("rex/run/server.sock"))
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

async fn dial(addr: &Addr) -> Result<Box<dyn Io>> {
    Ok(match addr {
        Addr::Unix(path) => Box::new(
            tokio::net::UnixStream::connect(path).await.with_context(|| format!("connecting to {}", path.display()))?,
        ),
        Addr::Tcp(host) => {
            Box::new(tokio::net::TcpStream::connect(host).await.with_context(|| format!("connecting to {host}"))?)
        }
    })
}

fn host_header(addr: &Addr) -> &str {
    match addr {
        Addr::Unix(_) => "localhost",
        Addr::Tcp(h) => h,
    }
}

/// A minimal HTTP/1.1 GET, enough for the server's help endpoints.
async fn http_get(addr: &Addr, path: &str) -> Result<Vec<u8>> {
    let mut io = dial(addr).await?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: {}\r\nAccept: */*\r\nConnection: close\r\n\r\n", host_header(addr));
    io.write_all(req.as_bytes()).await?;
    let mut raw = Vec::new();
    io.read_to_end(&mut raw).await?;
    let split =
        raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or_else(|| anyhow!("malformed HTTP response for {path}"))?;
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body = raw[split + 4..].to_vec();
    let status = head.lines().next().unwrap_or_default();
    if !status.contains(" 200") {
        bail!("GET {path}: {status}");
    }
    let chunked = head.lines().any(|l| {
        l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.to_ascii_lowercase().contains("chunked")
    });
    if chunked { dechunk(&body) } else { Ok(body) }
}

fn dechunk(mut body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body.windows(2).position(|w| w == b"\r\n").ok_or_else(|| anyhow!("bad chunk"))?;
        let size_str = std::str::from_utf8(&body[..line_end])?;
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("").trim(), 16)?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&body[..size]);
        body = &body[size + 2..];
    }
}

/// Calls one control method on a fresh connection.
async fn control_call(addr: &Addr, method: &str, payload: Value) -> Result<(Value, Value)> {
    let io = dial(addr).await?;
    let mut req = format!("ws://{}/api/control", host_header(addr)).into_client_request()?;
    req.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static("rex.control.v1"));
    let (mut ws, _) = tokio_tungstenite::client_async(req, io).await?;
    // Claim every revision up to a very large one, so the server answers in its newest shapes.
    let hello = json!({
        "type": "hello",
        "api_revision": 1_000_000,
        "client": {"kind": "other", "name": "rex-rs-xtask"},
    });
    ws.send(Message::text(hello.to_string())).await?;
    ws.send(Message::text(json!({"type": "request", "id": "1", "method": method, "payload": payload}).to_string()))
        .await?;
    let mut welcome = Value::Null;
    while let Some(msg) = ws.next().await {
        let Message::Text(text) = msg? else { continue };
        let v: Value = serde_json::from_str(&text)?;
        match v["type"].as_str() {
            Some("welcome") => welcome = v,
            Some("response") if v["id"] == "1" => {
                if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
                    bail!("{method} failed: {err}");
                }
                let _ = ws.close(None).await;
                return Ok((welcome, v["payload"].clone()));
            }
            _ => {}
        }
    }
    bail!("connection closed before {method} answered")
}

/// Removes fields that differ between machines, so a snapshot only changes when the API does.
fn scrub(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.remove("host_id");
            map.values_mut().for_each(scrub);
        }
        Value::Array(items) => items.iter_mut().for_each(scrub),
        _ => {}
    }
}

pub fn fetch(server: Option<&str>, schema_dir: &Path) -> Result<()> {
    let addr = resolve(server)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        std::fs::create_dir_all(schema_dir)?;
        let help: Value = serde_json::from_slice(&http_get(&addr, "/api/help").await?)?;
        let llms = http_get(&addr, "/llms.txt").await?;
        let (welcome, version) = control_call(&addr, "server.version", json!({})).await?;
        let (_, mut creators) = control_call(&addr, "block_creator.list", json!({})).await?;
        scrub(&mut creators);
        let revision = welcome["api_revision"].as_u64().ok_or_else(|| anyhow!("welcome has no api_revision"))?;
        if version["api_revision"].as_u64() != Some(revision) {
            bail!("server negotiated revision {revision} but reports {}", version["api_revision"]);
        }
        crate::write_json(&schema_dir.join("api-help.json"), &help)?;
        crate::write_json(&schema_dir.join("block-creators.json"), &creators)?;
        std::fs::write(schema_dir.join("llms.txt"), &llms)?;
        crate::write_json(
            &schema_dir.join("source.json"),
            &json!({
                "api_revision": revision,
                "rex_version": version["rex_version"],
                "commit": version["commit"],
            }),
        )?;
        println!("server {} (api revision {revision})", version["rex_version"].as_str().unwrap_or("?"));
        Ok(())
    })
}

/// What a server said to a client that speaks exactly one API revision.
pub struct Probe {
    /// The welcome, if the server accepted the revision.
    pub welcome: Option<Value>,
    /// The close status and reason, if it refused.
    pub refused: Option<(u16, String)>,
    /// `server.version`, read at the server's newest revision.
    pub version: Value,
}

/// Connects as a client that speaks only `revision`, the way the library does, and reports
/// whether the server accepts it.
pub fn probe(server: Option<&str>, revision: u64) -> Result<Probe> {
    let addr = resolve(server)?;
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let io = dial(&addr).await?;
        let mut req = format!("ws://{}/api/control", host_header(&addr)).into_client_request()?;
        req.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static("rex.control.v1"));
        let (mut ws, _) = tokio_tungstenite::client_async(req, io).await?;
        let hello = json!({
            "type": "hello",
            "api_revision": revision,
            "api_min_revision": revision,
            "client": {"kind": "other", "name": "rex-rs-xtask-compat"},
        });
        ws.send(Message::text(hello.to_string())).await?;
        let (mut welcome, mut refused) = (None, None);
        while let Some(msg) = ws.next().await {
            match msg {
                Ok(Message::Text(t)) => {
                    welcome = Some(serde_json::from_str::<Value>(&t)?);
                    break;
                }
                Ok(Message::Close(f)) => {
                    refused =
                        Some(f.map(|f| (u16::from(f.code), f.reason.to_string())).unwrap_or((1005, String::new())));
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    refused = Some((1006, e.to_string()));
                    break;
                }
            }
        }
        let _ = ws.close(None).await;
        let (_, version) = control_call(&addr, "server.version", json!({})).await?;
        Ok(Probe { welcome, refused, version })
    })
}
