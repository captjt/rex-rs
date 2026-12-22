//! An in-process Rex server for tests, behind the `testing` feature.
//!
//! It speaks the real control and data protocols over a Unix socket, so code under test uses an
//! ordinary [`crate::Client`]. You script how it answers each method, push events and
//! stream bytes, and break connections to test recovery. [`MockServer::require_attach`] makes it
//! refuse calls on a session the client hasn't attached to, as the server does.
//!
//! ```
//! # #[tokio::main(flavor = "current_thread")] async fn main() -> rex::Result<()> {
//! use rex::testing::MockServer;
//! use serde_json::json;
//!
//! let server = MockServer::start().await;
//! server.on("server.version", |_| Ok(json!({"rex_version": "test", "platform": "test", "commit": "x", "built_at": "now", "dirty": false, "api_revision": rex::api::API_REVISION})));
//! let client = server.client().await?;
//! let v = client.call(rex::api::server::Version {}).await?;
//! assert_eq!(v.rex_version, "test");
//! assert_eq!(server.requests()[0].method, "server.version");
//! # Ok(()) }
//! ```

use crate::api::events::{ServerEvent, SessionEnvelope, SessionEvent};
use crate::client::Client;
use crate::data::codec::{self, ClientHandshake, DataWelcome, RejectReason, Ticket, Token};
use crate::endpoint::Endpoint;
use crate::error::{ApiError, ErrorCode};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::{HeaderValue, StatusCode};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

type Handler = Arc<dyn Fn(Value) -> Result<Value, ApiError> + Send + Sync>;

/// A request the server received.
#[derive(Debug, Clone, PartialEq)]
pub struct Recorded {
    /// The method.
    pub method: String,
    /// Its arguments, or `Value::Null` if it sent none.
    pub payload: Value,
}

/// A hello the server received.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordedHello(pub Value);

enum ConnCmd {
    Send(Message),
    /// Drop the connection without a close frame.
    Drop,
}

struct ControlConn {
    tx: mpsc::UnboundedSender<ConnCmd>,
    seq: Arc<AtomicU64>,
}

struct StreamState {
    subprotocol: String,
    /// Every byte the stream has produced, so a RESUME can continue from any point.
    log: Vec<u8>,
    nonce: u64,
    token: Token,
    ended: Option<(u16, String)>,
    /// The live connection, if any.
    conn: Option<mpsc::UnboundedSender<ConnCmd>>,
    /// Bytes the client sent after the WELCOME.
    received_from_client: Vec<u8>,
    /// Whether the client half-closed with an empty message.
    client_finished: bool,
    changed: Arc<Notify>,
}

#[derive(Default)]
struct State {
    handlers: HashMap<String, Handler>,
    requests: Vec<Recorded>,
    hellos: Vec<Value>,
    controls: Vec<ControlConn>,
    tickets: HashMap<Ticket, usize>,
    streams: Vec<StreamState>,
    revision: (u32, u32),
    max_message_bytes: usize,
    resumable_clients: HashMap<String, String>,
    next_client: u64,
    require_attach: bool,
    /// What each client is attached to, by client ID. Attachments belong to the client, so a
    /// resumed connection keeps them.
    attachments: HashMap<String, Attachment>,
}

#[derive(Default)]
struct Attachment {
    /// Sessions attached with `session.attach` or `session.bootstrap`.
    sessions: HashSet<String>,
    /// Whether `session.attach_all` or `session.bootstrap` let the client use every session.
    all: bool,
}

/// An in-process Rex server for tests.
#[derive(Clone)]
pub struct MockServer {
    state: Arc<Mutex<State>>,
    socket: Arc<SocketDir>,
}

struct SocketDir(PathBuf);

impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl MockServer {
    /// Starts a server on a new Unix socket. It answers `server.version`-style methods only if
    /// you script them with [`MockServer::on`]; unscripted methods fail with `method_not_found`.
    pub async fn start() -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rex-rs-mock-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("create the mock server's directory");
        let path = dir.join("server.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind the mock server's socket");
        let state = Arc::new(Mutex::new(State {
            revision: (0, crate::api::API_REVISION),
            max_message_bytes: 1 << 20,
            ..Default::default()
        }));
        let server = Self { state: state.clone(), socket: Arc::new(SocketDir(dir)) };
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = state.clone();
                tokio::spawn(async move { accept(stream, state).await });
            }
        });
        server
    }

    /// The server's address.
    pub fn endpoint(&self) -> Endpoint {
        Endpoint::Unix(self.socket.0.join("server.sock"))
    }

    /// Connects a client with default options.
    pub async fn client(&self) -> crate::Result<Client> {
        Client::builder().endpoint(self.endpoint()).keepalive(None).connect().await
    }

    /// Sets the API revisions the server speaks. Defaults to `0..=API_REVISION`.
    pub fn set_revisions(&self, min: u32, max: u32) {
        self.state.lock().unwrap().revision = (min, max);
    }

    /// Sets the message limit the welcome announces. Defaults to 1 MiB.
    pub fn set_max_message_bytes(&self, n: usize) {
        self.state.lock().unwrap().max_message_bytes = n;
    }

    /// Refuses calls the way the server does when the connection isn't attached to the session
    /// they name. Off by default, because scripted tests often call methods on sessions they never
    /// attach; turn it on to catch a call made before attaching, which the server refuses.
    ///
    /// Once on, a call whose `session_id` names a session fails with `conflict` ("stream is not
    /// attached to session …") until a scripted `session.attach` or `session.bootstrap` attaches
    /// the client to it, or a `session.attach_all` succeeds. As on the server:
    ///
    /// - `session.create` doesn't attach, and `session.detach` ends an attachment.
    /// - `client.list`, `client.perform`, `session.detach`, and the attach methods don't need one.
    /// - `data.connect`, `session.own_block`, and `session.disown_block` need `session.attach` or
    ///   `session.bootstrap`; `session.attach_all` isn't enough.
    /// - Attachments belong to the client, so they survive a resumed reconnection.
    ///
    /// The mock doesn't know which sessions exist, so an unknown session fails with `conflict`
    /// where the server answers `session_not_found`.
    pub fn require_attach(&self) {
        self.state.lock().unwrap().require_attach = true;
    }

    /// Answers a method. The handler gets the request's arguments and returns the result or an
    /// error. A later call for the same method replaces the earlier handler.
    pub fn on(&self, method: &str, handler: impl Fn(Value) -> Result<Value, ApiError> + Send + Sync + 'static) {
        self.state.lock().unwrap().handlers.insert(method.to_owned(), Arc::new(handler));
    }

    /// Answers a method with a fixed result.
    pub fn reply(&self, method: &str, result: Value) {
        self.on(method, move |_| Ok(result.clone()));
    }

    /// Fails a method with an error.
    pub fn fail(&self, method: &str, code: ErrorCode, status: u16, message: &str) {
        let error = ApiError { code, status, message: message.to_owned() };
        self.on(method, move |_| Err(error.clone()));
    }

    /// Every request received so far, in order.
    pub fn requests(&self) -> Vec<Recorded> {
        self.state.lock().unwrap().requests.clone()
    }

    /// Every hello received so far.
    pub fn hellos(&self) -> Vec<Value> {
        self.state.lock().unwrap().hellos.clone()
    }

    /// Sends an event to every control connection.
    pub fn emit(&self, event: ServerEvent) {
        let payload = serde_json::to_value(&event).expect("events serialize");
        let state = self.state.lock().unwrap();
        for c in &state.controls {
            let seq = c.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let msg = json!({"type": "event", "seq": seq, "payload": payload});
            let _ = c.tx.send(ConnCmd::Send(Message::text(msg.to_string())));
        }
    }

    /// Sends a session event, such as `block_availability_changed`, to every control
    /// connection, wrapped in a `session_event` for `session_id`.
    pub fn emit_session(&self, session_id: &str, event: SessionEvent) {
        self.emit(ServerEvent::Session(SessionEnvelope { session_id: session_id.to_owned(), event }));
    }

    /// Sends a raw JSON message to every control connection, such as a message type a newer
    /// server might add.
    pub fn send_raw(&self, message: Value) {
        let state = self.state.lock().unwrap();
        for c in &state.controls {
            let _ = c.tx.send(ConnCmd::Send(Message::text(message.to_string())));
        }
    }

    /// Closes every control connection with a close frame.
    pub fn close_controls(&self, code: u16, reason: &str) {
        let state = self.state.lock().unwrap();
        for c in &state.controls {
            let frame = CloseFrame { code: code.into(), reason: reason.to_owned().into() };
            let _ = c.tx.send(ConnCmd::Send(Message::Close(Some(frame))));
        }
    }

    /// Drops every control connection without a close frame, as a network failure would.
    pub fn drop_controls(&self) {
        let mut state = self.state.lock().unwrap();
        for c in state.controls.drain(..) {
            let _ = c.tx.send(ConnCmd::Drop);
        }
    }

    /// Creates a data stream and returns its ticket, as `data.connect` or `download_begin`
    /// would. Feed it with the returned handle.
    pub fn data_stream(&self, subprotocol: &str) -> (String, MockStream) {
        self.data_stream_with_nonce(subprotocol, None)
    }

    /// Like [`MockServer::data_stream`], with the channel nonce a `data.connect` call asked for
    /// in `channel_nonce`. Without one, the server picks it.
    pub fn data_stream_with_nonce(&self, subprotocol: &str, nonce: Option<u64>) -> (String, MockStream) {
        let mut state = self.state.lock().unwrap();
        let idx = state.streams.len();
        let ticket: Ticket = rand16(idx as u64 + 1);
        state.streams.push(StreamState {
            subprotocol: subprotocol.to_owned(),
            log: Vec::new(),
            nonce: nonce.unwrap_or(0x5eed_0000 + idx as u64 + 1),
            token: rand16(idx as u64 + 1000),
            ended: None,
            conn: None,
            received_from_client: Vec::new(),
            client_finished: false,
            changed: Arc::new(Notify::new()),
        });
        state.tickets.insert(ticket, idx);
        (codec::encode_ticket(&ticket), MockStream { state: self.state.clone(), idx })
    }

    /// Answers `data.connect` with a new stream for every call, and returns the handles in the
    /// order the client asks for them. Each stream uses the subprotocol the call names, or the
    /// terminal stream's, and the channel nonce it asks for in `channel_nonce`.
    pub fn serve_terminal_streams(&self) -> mpsc::UnboundedReceiver<MockStream> {
        let (tx, rx) = mpsc::unbounded_channel();
        let server = self.clone();
        self.on("data.connect", move |p| {
            let sub = p["subprotocol"].as_str().unwrap_or(crate::data::TERMINAL_SUBPROTOCOL).to_owned();
            let nonce = match p.get("channel_nonce").and_then(Value::as_str) {
                None => None,
                Some(n) => Some(n.parse::<u64>().ok().filter(|n| *n != 0).ok_or_else(|| ApiError {
                    code: ErrorCode::BadRequest,
                    message: format!("channel_nonce {n:?} isn't a decimal number from 1 to 2^64-1"),
                    status: 400,
                })?),
            };
            let (ticket, stream) = server.data_stream_with_nonce(&sub, nonce);
            let _ = tx.send(stream);
            Ok(json!({"ticket": ticket, "expires_in_ms": 60000}))
        });
        rx
    }
}

/// One data stream on a [`MockServer`].
#[derive(Clone)]
pub struct MockStream {
    state: Arc<Mutex<State>>,
    idx: usize,
}

impl MockStream {
    /// The stream's channel nonce.
    pub fn nonce(&self) -> u64 {
        self.state.lock().unwrap().streams[self.idx].nonce
    }

    /// Appends bytes to the stream, sending them if a client is connected.
    pub fn push(&self, bytes: impl AsRef<[u8]>) {
        let mut state = self.state.lock().unwrap();
        let s = &mut state.streams[self.idx];
        s.log.extend_from_slice(bytes.as_ref());
        if let Some(conn) = &s.conn {
            let _ = conn.send(ConnCmd::Send(Message::binary(bytes.as_ref().to_vec())));
        }
    }

    /// Appends one of Rex's terminal messages, marked with the stream's nonce.
    pub fn push_rex_message(&self, message: Value) {
        let nonce = self.nonce();
        self.push(format!("\x1b_rex1;{nonce};{message}\x1b\\"));
    }

    /// Ends the stream with a close status, such as 1000 or 4000 (block closed).
    pub fn end(&self, code: u16, reason: &str) {
        let mut state = self.state.lock().unwrap();
        let s = &mut state.streams[self.idx];
        s.ended = Some((code, reason.to_owned()));
        if let Some(conn) = s.conn.take() {
            let frame = CloseFrame { code: code.into(), reason: reason.to_owned().into() };
            let _ = conn.send(ConnCmd::Send(Message::Close(Some(frame))));
        }
    }

    /// Drops the live connection without a close frame. The stream waits for a RESUME.
    pub fn drop_connection(&self) {
        let mut state = self.state.lock().unwrap();
        if let Some(conn) = state.streams[self.idx].conn.take() {
            let _ = conn.send(ConnCmd::Drop);
        }
    }

    /// Whether a client is connected.
    pub fn connected(&self) -> bool {
        self.state.lock().unwrap().streams[self.idx].conn.is_some()
    }

    /// Waits until a client is connected.
    pub async fn wait_connected(&self) {
        loop {
            let changed = {
                let state = self.state.lock().unwrap();
                let s = &state.streams[self.idx];
                if s.conn.is_some() {
                    return;
                }
                s.changed.clone()
            };
            let _ = tokio::time::timeout(Duration::from_millis(50), changed.notified()).await;
        }
    }

    /// Ends the server's direction of a byte stream with a half-close (an empty message).
    pub fn finish(&self) {
        self.push(b"");
    }

    /// Whether the client has half-closed its direction.
    pub fn client_finished(&self) -> bool {
        self.state.lock().unwrap().streams[self.idx].client_finished
    }

    /// Waits until the client half-closes its direction.
    pub async fn wait_client_finished(&self) {
        loop {
            let changed = {
                let state = self.state.lock().unwrap();
                let s = &state.streams[self.idx];
                if s.client_finished {
                    return;
                }
                s.changed.clone()
            };
            let _ = tokio::time::timeout(Duration::from_millis(50), changed.notified()).await;
        }
    }

    /// Bytes the client has sent on the stream.
    pub fn received_from_client(&self) -> Vec<u8> {
        self.state.lock().unwrap().streams[self.idx].received_from_client.clone()
    }
}

/// Deterministic bytes, so test runs are reproducible.
fn rand16(seed: u64) -> [u8; 16] {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03;
    std::array::from_fn(|_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x as u8
    })
}

async fn accept(stream: tokio::net::UnixStream, state: Arc<Mutex<State>>) {
    let route: Arc<Mutex<(String, Option<String>)>> = Default::default();
    let r = route.clone();
    let callback = move |req: &Request, mut resp: Response| -> Result<Response, ErrorResponse> {
        let offered: Vec<String> = req
            .headers()
            .get_all("Sec-WebSocket-Protocol")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(',').map(|s| s.trim().to_owned()))
            .collect();
        let path = req.uri().path().to_owned();
        let wanted: &[&str] = match path.as_str() {
            "/api/control" => &[crate::CONTROL_SUBPROTOCOL],
            "/api/data" => &[crate::data::TERMINAL_SUBPROTOCOL, crate::data::BYTES_SUBPROTOCOL],
            _ => {
                let mut e = ErrorResponse::new(Some("not found".into()));
                *e.status_mut() = StatusCode::NOT_FOUND;
                return Err(e);
            }
        };
        let chosen = offered.iter().find(|o| wanted.contains(&o.as_str())).cloned();
        if let Some(c) = &chosen {
            resp.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_str(c).expect("valid header"));
        }
        *r.lock().unwrap() = (path, chosen);
        Ok(resp)
    };
    let Ok(ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else { return };
    let (path, sub) = route.lock().unwrap().clone();
    match (path.as_str(), sub) {
        ("/api/control", Some(_)) => control(ws, state).await,
        ("/api/data", Some(sub)) => data(ws, state, sub).await,
        _ => {
            let mut ws = ws;
            let frame = CloseFrame { code: 1002.into(), reason: "protocol error".into() };
            let _ = ws.send(Message::Close(Some(frame))).await;
        }
    }
}

type ServerWs = tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>;

/// Runs a connection's writer: forwards queued messages until told to drop or close.
fn spawn_writer(
    mut sink: futures_util::stream::SplitSink<ServerWs, Message>,
    mut rx: mpsc::UnboundedReceiver<ConnCmd>,
) -> Arc<Notify> {
    let dropped = Arc::new(Notify::new());
    let d = dropped.clone();
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                ConnCmd::Send(m) => {
                    let close = matches!(m, Message::Close(_));
                    if sink.send(m).await.is_err() || close {
                        break;
                    }
                }
                ConnCmd::Drop => {
                    d.notify_one();
                    return;
                }
            }
        }
        let _ = sink.close().await;
    });
    dropped
}

async fn control(ws: ServerWs, state: Arc<Mutex<State>>) {
    let (sink, mut stream) = ws.split();
    let (tx, rx) = mpsc::unbounded_channel();
    let dropped = spawn_writer(sink, rx);

    // The hello.
    let hello = match tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<Value>(&t).unwrap_or(Value::Null),
        _ => return,
    };
    if hello["type"] != "hello" {
        let frame = CloseFrame { code: 1002.into(), reason: "protocol error".into() };
        let _ = tx.send(ConnCmd::Send(Message::Close(Some(frame))));
        return;
    }
    let (welcome, seq, client_id) = {
        let mut st = state.lock().unwrap();
        st.hellos.push(hello.clone());
        let (srv_min, srv_max) = st.revision;
        let cli_max = hello["api_revision"].as_u64().unwrap_or(0) as u32;
        let cli_min = hello["api_min_revision"].as_u64().unwrap_or(0) as u32;
        let chosen = cli_max.min(srv_max);
        if chosen < cli_min.max(srv_min) {
            let side = if cli_min > srv_max { "update the server" } else { "update the client" };
            let frame = CloseFrame { code: 1008.into(), reason: format!("no common API revision: {side}").into() };
            let _ = tx.send(ConnCmd::Send(Message::Close(Some(frame))));
            return;
        }
        let presented = hello["reconnect_token"].as_str().map(str::to_owned);
        let (client_id, resumed) = match presented.and_then(|t| st.resumable_clients.remove(&t)) {
            Some(id) => (id, true),
            None => {
                st.next_client += 1;
                (format!("client:mock-{}", st.next_client), false)
            }
        };
        st.next_client += 1;
        let token = format!("token-{}", st.next_client);
        st.resumable_clients.insert(token.clone(), client_id.clone());
        let seq = Arc::new(AtomicU64::new(0));
        st.controls.push(ControlConn { tx: tx.clone(), seq: seq.clone() });
        let welcome = json!({
            "type": "welcome",
            "protocol": crate::CONTROL_SUBPROTOCOL,
            "limits": {"max_message_bytes": st.max_message_bytes},
            "client": {"id": client_id, "reconnect_token": token, "resumed": resumed},
            "api_revision": chosen,
            "api_server_revision": srv_max,
            "api_min_revision": srv_min,
        });
        (welcome, seq, client_id)
    };
    let _ = tx.send(ConnCmd::Send(Message::text(welcome.to_string())));

    loop {
        let msg = tokio::select! {
            m = stream.next() => m,
            _ = dropped.notified() => return,
        };
        let Some(Ok(msg)) = msg else { break };
        let text = match msg {
            Message::Text(t) => t,
            Message::Close(_) => break,
            Message::Binary(_) => {
                let frame = CloseFrame { code: 1003.into(), reason: "protocol error".into() };
                let _ = tx.send(ConnCmd::Send(Message::Close(Some(frame))));
                break;
            }
            _ => continue,
        };
        let Ok(req) = serde_json::from_str::<Value>(&text) else { continue };
        if req["type"] != "request" {
            continue;
        }
        let id = req["id"].clone();
        let method = req["method"].as_str().unwrap_or_default().to_owned();
        let payload = req.get("payload").cloned().unwrap_or(Value::Null);
        let (handler, refused) = {
            let mut st = state.lock().unwrap();
            st.requests.push(Recorded { method: method.clone(), payload: payload.clone() });
            let refused = if st.require_attach { attach_refusal(&st, &client_id, &method, &payload) } else { None };
            (st.handlers.get(&method).cloned(), refused)
        };
        let tx = tx.clone();
        let seq = seq.clone();
        let (state, client_id) = (state.clone(), client_id.clone());
        // Run handlers concurrently, as the server does, so responses can arrive out of order.
        tokio::spawn(async move {
            let result = match (refused, handler) {
                (Some(e), _) => Err(e),
                (None, Some(h)) => h(payload.clone()),
                (None, None) => Err(ApiError {
                    code: ErrorCode::MethodNotFound,
                    status: 404,
                    message: format!("unknown method {method}"),
                }),
            };
            if let Ok(result) = &result {
                record_attachment(&state, &client_id, &method, &payload, result);
            }
            let seq = seq.load(Ordering::SeqCst);
            let resp = match result {
                Ok(p) => json!({"type": "response", "id": id, "seq": seq, "payload": p}),
                Err(e) => json!({"type": "response", "id": id, "seq": seq, "error": e}),
            };
            let _ = tx.send(ConnCmd::Send(Message::text(resp.to_string())));
        });
    }
    let mut st = state.lock().unwrap();
    st.controls.retain(|c| !c.tx.same_channel(&tx));
}

/// The error the server gives a call naming a session the client isn't attached to, if this one
/// does. See [`MockServer::require_attach`].
fn attach_refusal(st: &State, client_id: &str, method: &str, payload: &Value) -> Option<ApiError> {
    const EXEMPT: &[&str] = &[
        "session.attach",
        "session.attach_all",
        "session.bootstrap",
        "session.detach",
        "client.list",
        "client.perform",
    ];
    if EXEMPT.contains(&method) {
        return None;
    }
    // client.action and client.key skip the check when they address the server.
    if method.starts_with("client.") && payload.get("server").is_some_and(|v| !v.is_null()) {
        return None;
    }
    let session_id = payload["session_id"].as_str()?;
    let attachment = st.attachments.get(client_id);
    let attached = attachment.is_some_and(|a| a.sessions.contains(session_id));
    let all = attachment.is_some_and(|a| a.all);
    let not_attached = || ApiError {
        code: ErrorCode::Conflict,
        status: 409,
        message: format!("stream is not attached to session {session_id}"),
    };
    match method {
        _ if attached => None,
        _ if !all => Some(not_attached()),
        "data.connect" => Some(not_attached()),
        "session.own_block" | "session.disown_block" => Some(ApiError {
            code: ErrorCode::BadRequest,
            status: 400,
            message: "the caller must be a client attached to the session".to_owned(),
        }),
        _ => None,
    }
}

/// Notes what a successful call attached or detached.
fn record_attachment(state: &Mutex<State>, client_id: &str, method: &str, payload: &Value, result: &Value) {
    let mut st = state.lock().unwrap();
    let session_id = payload["session_id"].as_str().map(str::to_owned);
    match method {
        "session.attach" => {
            let a = st.attachments.entry(client_id.to_owned()).or_default();
            a.sessions.extend(session_id);
        }
        "session.attach_all" => st.attachments.entry(client_id.to_owned()).or_default().all = true,
        "session.bootstrap" => {
            let a = st.attachments.entry(client_id.to_owned()).or_default();
            a.all = true;
            let selected = std::iter::once(&result["selected_session"]);
            let listed = result["attached_sessions"].as_array().into_iter().flatten();
            for entry in selected.chain(listed) {
                if let Some(id) = entry["session"]["session_id"].as_str() {
                    a.sessions.insert(id.to_owned());
                }
            }
        }
        "session.detach" => {
            if let (Some(a), Some(id)) = (st.attachments.get_mut(client_id), session_id) {
                a.sessions.remove(&id);
            }
        }
        "session.destroy" => {
            if let Some(id) = session_id {
                for a in st.attachments.values_mut() {
                    a.sessions.remove(&id);
                }
            }
        }
        _ => {}
    }
}

async fn data(ws: ServerWs, state: Arc<Mutex<State>>, sub: String) {
    let (sink, mut stream) = ws.split();
    let (tx, rx) = mpsc::unbounded_channel();
    let dropped = spawn_writer(sink, rx);
    let reject = |reason: RejectReason, code: u16| {
        let _ = tx.send(ConnCmd::Send(Message::binary(codec::encode_reject(reason).to_vec())));
        let frame = CloseFrame { code: code.into(), reason: "data handshake rejected".into() };
        let _ = tx.send(ConnCmd::Send(Message::Close(Some(frame))));
    };
    let first = match tokio::time::timeout(Duration::from_secs(5), stream.next()).await {
        Ok(Some(Ok(Message::Binary(b)))) => b,
        _ => return reject(RejectReason::Malformed, 1002),
    };
    let idx;
    let offset;
    {
        let mut st = state.lock().unwrap();
        match codec::decode_client_handshake(&first) {
            Ok(ClientHandshake::Hello(ticket)) => match st.tickets.remove(&ticket) {
                Some(i) => {
                    idx = i;
                    offset = 0;
                }
                None => {
                    drop(st);
                    return reject(RejectReason::InvalidTicket, 1008);
                }
            },
            Ok(ClientHandshake::Resume(token, received)) => match st.streams.iter().position(|s| s.token == token) {
                Some(i) if received as usize <= st.streams[i].log.len() => {
                    idx = i;
                    offset = received as usize;
                }
                Some(_) => {
                    drop(st);
                    return reject(RejectReason::Malformed, 1002);
                }
                None => {
                    drop(st);
                    return reject(RejectReason::InvalidTicket, 1008);
                }
            },
            Err(_) => {
                drop(st);
                return reject(RejectReason::Malformed, 1002);
            }
        }
        let s = &mut st.streams[idx];
        if s.subprotocol != sub {
            drop(st);
            return reject(RejectReason::WrongSubprotocol, 1008);
        }
        if s.conn.is_some() {
            drop(st);
            return reject(RejectReason::AlreadyConnected, 1008);
        }
        // A new token for every WELCOME, as the server does.
        s.token = rand16(u64::from_le_bytes(s.token[..8].try_into().unwrap()) ^ 0xabcdef);
        let welcome = DataWelcome { reconnect_token: s.token, resume_window: Duration::from_secs(60), nonce: s.nonce };
        let _ = tx.send(ConnCmd::Send(Message::binary(codec::encode_welcome(&welcome).to_vec())));
        if offset < s.log.len() {
            let _ = tx.send(ConnCmd::Send(Message::binary(s.log[offset..].to_vec())));
        }
        if let Some((code, reason)) = &s.ended {
            let frame = CloseFrame { code: (*code).into(), reason: reason.clone().into() };
            let _ = tx.send(ConnCmd::Send(Message::Close(Some(frame))));
        } else {
            s.conn = Some(tx.clone());
        }
        s.changed.notify_waiters();
    }
    loop {
        let msg = tokio::select! {
            m = stream.next() => m,
            _ = dropped.notified() => break,
        };
        match msg {
            Some(Ok(Message::Binary(b))) => {
                let mut st = state.lock().unwrap();
                let s = &mut st.streams[idx];
                if b.is_empty() {
                    s.client_finished = true;
                } else {
                    s.received_from_client.extend_from_slice(&b);
                }
                s.changed.notify_waiters();
            }
            Some(Ok(Message::Close(frame))) => {
                if frame.is_some_and(|f| u16::from(f.code) == 1000) {
                    state.lock().unwrap().streams[idx].ended = Some((1000, String::new()));
                }
                break;
            }
            Some(Ok(_)) => {}
            _ => break,
        }
    }
    let mut st = state.lock().unwrap();
    if st.streams[idx].conn.as_ref().is_some_and(|c| c.same_channel(&tx)) {
        st.streams[idx].conn = None;
    }
}
