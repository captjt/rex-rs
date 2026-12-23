//! The control connection: one WebSocket that carries every method call and event.

use crate::api::events::ServerEvent;
use crate::endpoint::Endpoint;
use crate::error::{ApiError, CloseInfo, Error, Result};
use crate::method::{BlockMethod, Method};
use crate::transport::{self, Ws};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, Stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

/// The control connection's WebSocket subprotocol.
pub const CONTROL_SUBPROTOCOL: &str = "rex.control.v1";
const CONTROL_PATH: &str = "/api/control";
/// The server drops a connection whose hello is larger than this.
const MAX_HELLO_BYTES: usize = 512;

/// A string that is never printed, such as a reconnect token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    /// Wraps a secret.
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }
    /// The secret itself. Don't log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// What the connecting program is, shown to people in `client.list` and Rex.app.
pub use crate::api::types::ClientInfo;

impl ClientInfo {
    pub(crate) fn defaults() -> Self {
        let platform = match std::env::consts::OS {
            "macos" => "macos",
            "linux" => "linux",
            "windows" => "windows",
            "freebsd" => "freebsd",
            "ios" => "ios",
            _ => "other",
        };
        Self {
            kind: Some("other".into()),
            platform: Some(platform.into()),
            name: Some("rex-rs".into()),
            version: Some(env!("CARGO_PKG_VERSION").into()),
            label: None,
        }
    }
}

/// The server's first message on a control connection.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Welcome {
    /// Always `rex.control.v1`.
    pub protocol: String,
    /// The connection's limits.
    pub limits: Limits,
    /// Other ways to reach the same server.
    #[serde(default, deserialize_with = "crate::wire::null_as_default")]
    pub carriers: Vec<Carrier>,
    /// The client this connection serves. Left out by servers that can't resume clients.
    #[serde(default)]
    pub client: Option<WelcomeClient>,
    /// Optional behaviors the server supports.
    #[serde(default, deserialize_with = "crate::wire::null_as_default")]
    pub features: Vec<String>,
    /// The API revision every later message on this connection uses.
    #[serde(default)]
    pub api_revision: u32,
    /// The newest API revision the server speaks.
    #[serde(default)]
    pub api_server_revision: u32,
    /// The oldest API revision the server speaks.
    #[serde(default)]
    pub api_min_revision: u32,
}

/// The limits of a control connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct Limits {
    /// The largest message the server sends or accepts, in bytes. Never below 65536.
    pub max_message_bytes: usize,
}

/// Another way to reach the server, such as QUIC.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Carrier {
    /// The carrier's name.
    pub carrier: String,
    /// Its port on the host this connection reached.
    pub port: u16,
    /// TLS application protocols it accepts, most preferred first.
    #[serde(default, deserialize_with = "crate::wire::null_as_default")]
    pub alpn: Vec<String>,
}

/// The client a connection serves.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct WelcomeClient {
    /// The client's ID. It stays the same when the client reconnects.
    pub id: String,
    /// Send this in a later hello to continue this client.
    pub reconnect_token: Secret,
    /// Whether this connection continued an existing client.
    #[serde(default)]
    pub resumed: bool,
}

/// An event, with its place among the events sent on this connection.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// The event's sequence number on this connection: 1 for the first, with no gaps.
    pub seq: u64,
    /// The event.
    pub event: ServerEvent,
}

/// A successful response before it is decoded.
#[derive(Debug, Clone, PartialEq)]
pub struct RawResponse {
    /// The `seq` of the last event queued for the connection when the server started the
    /// request. Events with a higher `seq` happened after it started.
    pub seq: u64,
    /// The result. `Value::Null` if the server sent none.
    pub payload: Value,
}

/// Names one block: the session that holds it and its ID.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlockRef {
    /// The session that holds the block.
    pub session_id: String,
    /// The block's ID.
    pub block_id: String,
}

impl BlockRef {
    /// A reference to a block.
    pub fn new(session_id: impl Into<String>, block_id: impl Into<String>) -> Self {
        Self { session_id: session_id.into(), block_id: block_id.into() }
    }
}

/// How to connect. Build one with [`Client::builder`].
#[derive(Debug, Clone)]
pub struct ClientBuilder {
    endpoint: Option<Endpoint>,
    info: ClientInfo,
    min_api_revision: u32,
    reconnect_token: Option<Secret>,
    event_capacity: usize,
    keepalive: Option<Duration>,
    keepalive_timeout: Duration,
    connect_timeout: Duration,
}

impl Default for ClientBuilder {
    fn default() -> Self {
        Self {
            endpoint: None,
            info: ClientInfo::defaults(),
            min_api_revision: crate::api::API_REVISION,
            reconnect_token: None,
            event_capacity: 16_384,
            keepalive: Some(Duration::from_secs(120)),
            keepalive_timeout: Duration::from_secs(60),
            connect_timeout: Duration::from_secs(10),
        }
    }
}

impl ClientBuilder {
    /// The server to connect to. Without one, [`Endpoint::discover`] finds it.
    pub fn endpoint(mut self, endpoint: Endpoint) -> Self {
        self.endpoint = Some(endpoint);
        self
    }

    /// The program's name, shown to people. Defaults to `rex-rs`.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.info.name = Some(name.into());
        self
    }

    /// The program's version, shown to people.
    pub fn version(mut self, version: impl Into<String>) -> Self {
        self.info.version = Some(version.into());
        self
    }

    /// What sort of program this is: `app`, `cli`, `agent`, or `other` (the default).
    pub fn kind(mut self, kind: impl Into<String>) -> Self {
        self.info.kind = Some(kind.into());
        self
    }

    /// The client's label.
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.info.label = Some(label.into());
        self
    }

    /// Replaces everything the client says about itself.
    pub fn info(mut self, info: ClientInfo) -> Self {
        self.info = info;
        self
    }

    /// The oldest API revision to accept. Defaults to [`crate::api::API_REVISION`], because the
    /// typed API describes exactly that revision. Lower it only if you use
    /// [`Client::call_raw`] against older servers and handle their shapes yourself.
    pub fn min_api_revision(mut self, revision: u32) -> Self {
        self.min_api_revision = revision;
        self
    }

    /// Continues an earlier client, keeping its ID, attachments, and script, if the server still
    /// holds it (about a minute after a connection drops).
    pub fn reconnect_token(mut self, token: Secret) -> Self {
        self.reconnect_token = Some(token);
        self
    }

    /// How many events each subscriber can fall behind before it gets
    /// [`Error::EventsLost`]. Defaults to 16384.
    pub fn event_capacity(mut self, capacity: usize) -> Self {
        self.event_capacity = capacity.max(1);
        self
    }

    /// How often to ping the server, or `None` to never ping. Defaults to 120 seconds, the
    /// server's own schedule.
    pub fn keepalive(mut self, interval: Option<Duration>) -> Self {
        self.keepalive = interval;
        self
    }

    /// How long to wait for any message after a ping before giving the connection up.
    /// Defaults to 60 seconds.
    pub fn keepalive_timeout(mut self, timeout: Duration) -> Self {
        self.keepalive_timeout = timeout;
        self
    }

    /// How long connecting and the handshake may take. Defaults to 10 seconds.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Connects.
    pub async fn connect(self) -> Result<Client> {
        let endpoint = match &self.endpoint {
            Some(e) => e.clone(),
            None => Endpoint::discover()?,
        };
        let timeout = self.connect_timeout;
        match tokio::time::timeout(timeout, Client::open(endpoint, self)).await {
            Ok(r) => r,
            Err(_) => Err(Error::Timeout(timeout)),
        }
    }
}

type Pending = HashMap<String, oneshot::Sender<Result<RawResponse>>>;

/// State shared by the client handles and the connection's tasks.
struct Shared {
    /// `None` once the connection is gone; requests check this under the same lock.
    pending: Mutex<Option<Pending>>,
    events: Mutex<Option<broadcast::Sender<Event>>>,
    closed: watch::Sender<Option<Option<CloseInfo>>>,
    last_rx: Mutex<Instant>,
}

impl Shared {
    fn close_reason(&self) -> Option<CloseInfo> {
        self.closed.borrow().clone().flatten()
    }

    /// Ends the connection: fails every waiting request and ends every event stream.
    fn finish(&self, info: Option<CloseInfo>) {
        let pending = self.pending.lock().unwrap().take();
        self.events.lock().unwrap().take();
        self.closed.send_replace(Some(info.clone()));
        for (_, tx) in pending.into_iter().flatten() {
            let _ = tx.send(Err(Error::ConnectionLost(info.clone())));
        }
    }
}

struct Inner {
    out: mpsc::UnboundedSender<Message>,
    shared: Arc<Shared>,
    welcome: Welcome,
    endpoint: Endpoint,
    options: ClientBuilder,
    next_id: AtomicU64,
}

/// A connection to a Rex server. Cheap to clone; every clone shares the connection.
///
/// The connection closes when the last clone is dropped or [`Client::close`] is called.
///
/// ```no_run
/// # async fn demo() -> rex::Result<()> {
/// use rex::api;
/// let client = rex::Client::connect().await?;
/// let sessions = client.call(api::session::List {}).await?;
/// for s in sessions.sessions {
///     println!("{} {:?}", s.session_id, s.label);
/// }
/// # Ok(()) }
/// ```
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("endpoint", &self.inner.endpoint)
            .field("client_id", &self.client_id())
            .field("api_revision", &self.inner.welcome.api_revision)
            .finish_non_exhaustive()
    }
}

impl Client {
    /// Connects to the server that [`Endpoint::discover`] finds, with default options.
    pub async fn connect() -> Result<Client> {
        Self::builder().connect().await
    }

    /// Options for connecting.
    pub fn builder() -> ClientBuilder {
        ClientBuilder::default()
    }

    async fn open(endpoint: Endpoint, options: ClientBuilder) -> Result<Client> {
        let mut ws = transport::open(&endpoint, CONTROL_PATH, CONTROL_SUBPROTOCOL).await?;
        let hello = hello(&options)?;
        ws.send(Message::text(hello)).await?;
        let welcome = read_welcome(&mut ws).await?;
        if welcome.api_revision < options.min_api_revision {
            return Err(Error::NoCommonRevision(format!(
                "the server chose revision {} but this client needs at least {}",
                welcome.api_revision, options.min_api_revision
            )));
        }
        tracing::debug!(
            %endpoint,
            api_revision = welcome.api_revision,
            server_revision = welcome.api_server_revision,
            client_id = welcome.client.as_ref().map(|c| c.id.as_str()),
            resumed = welcome.client.as_ref().is_some_and(|c| c.resumed),
            "connected to Rex"
        );

        if welcome.api_server_revision > crate::api::API_REVISION {
            tracing::info!(
                server_revision = welcome.api_server_revision,
                client_revision = crate::api::API_REVISION,
                "the Rex server speaks a newer API revision; it translates messages to this client's revision"
            );
        }

        let (sink, stream) = ws.split();
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(options.event_capacity);
        let shared = Arc::new(Shared {
            pending: Mutex::new(Some(HashMap::new())),
            events: Mutex::new(Some(events)),
            closed: watch::Sender::new(None),
            last_rx: Mutex::new(Instant::now()),
        });
        let (stop_tx, stop_rx) = watch::channel(false);
        tokio::spawn(write_loop(sink, out_rx, shared.clone(), options.keepalive, options.keepalive_timeout, stop_tx));
        tokio::spawn(read_loop(stream, shared.clone(), stop_rx));

        Ok(Client {
            inner: Arc::new(Inner { out: out_tx, shared, welcome, endpoint, options, next_id: AtomicU64::new(1) }),
        })
    }

    /// Opens a new connection that continues this client, with its ID, attachments, and
    /// script, using the newest reconnect token. Use it after [`Error::ConnectionLost`].
    ///
    /// Events from while the client had no connection are lost, and `seq` starts again at 1, so
    /// read the state again. Check [`Client::resumed`] on the new client: if the server no longer
    /// held this one, the new connection is a fresh client with no attachments.
    pub async fn reconnect(&self) -> Result<Client> {
        let mut options = self.inner.options.clone();
        options.reconnect_token = self.inner.welcome.client.as_ref().map(|c| c.reconnect_token.clone());
        options.endpoint = Some(self.inner.endpoint.clone());
        options.connect().await
    }

    /// The server's welcome.
    pub fn welcome(&self) -> &Welcome {
        &self.inner.welcome
    }

    /// This client's ID, if the server resumes clients.
    pub fn client_id(&self) -> Option<&str> {
        self.inner.welcome.client.as_ref().map(|c| c.id.as_str())
    }

    /// Whether this connection continued an earlier client.
    pub fn resumed(&self) -> bool {
        self.inner.welcome.client.as_ref().is_some_and(|c| c.resumed)
    }

    /// The API revision this connection uses.
    pub fn api_revision(&self) -> u32 {
        self.inner.welcome.api_revision
    }

    /// The newest API revision the server speaks.
    ///
    /// When it is above [`crate::api::API_REVISION`], the server translates every message to this
    /// crate's revision, so everything keeps working, but methods and fields added since then
    /// aren't in the generated types. `COMPATIBILITY.md` records which Rex releases have been tested.
    pub fn server_api_revision(&self) -> u32 {
        self.inner.welcome.api_server_revision
    }

    /// The server this client is connected to.
    pub fn endpoint(&self) -> &Endpoint {
        &self.inner.endpoint
    }

    /// Whether the connection is gone.
    pub fn is_closed(&self) -> bool {
        self.inner.shared.closed.borrow().is_some()
    }

    /// Waits until the connection is gone, and returns how it closed, if the server said.
    pub async fn closed(&self) -> Option<CloseInfo> {
        let mut rx = self.inner.shared.closed.subscribe();
        let state = rx.wait_for(Option::is_some).await;
        state.ok().and_then(|s| s.clone().flatten())
    }

    /// Closes the connection. The server forgets this client at once, rather than holding it
    /// for a reconnect.
    pub async fn close(&self) {
        let _ = self.inner.out.send(Message::Close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() })));
        let _ = tokio::time::timeout(Duration::from_secs(5), self.closed()).await;
    }

    /// Subscribes to events. Only events that arrive after this call are delivered, so subscribe
    /// before the request whose effects you want to see, such as `session.attach`.
    pub fn events(&self) -> Events {
        let rx = match &*self.inner.shared.events.lock().unwrap() {
            Some(tx) => tx.subscribe(),
            // Already closed: hand out a receiver whose sender is gone, so it ends at once.
            None => broadcast::channel(1).1,
        };
        Events { rx, shared: self.inner.shared.clone() }
    }

    /// Calls a method by name with JSON arguments, and returns the JSON result with its `seq`.
    pub async fn call_raw(&self, method: &str, payload: Value) -> Result<RawResponse> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let mut request = json!({"type": "request", "id": id, "method": method});
        if !payload.is_null() {
            request["payload"] = payload;
        }
        let text = request.to_string();
        let limit = self.inner.welcome.limits.max_message_bytes;
        if text.len() > limit {
            return Err(Error::RequestTooLarge { method: method.to_owned(), size: text.len(), limit });
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.inner.shared.pending.lock().unwrap();
            let Some(pending) = pending.as_mut() else {
                return Err(Error::ConnectionLost(self.inner.shared.close_reason()));
            };
            pending.insert(id.clone(), tx);
        }
        let _guard = PendingGuard { shared: &self.inner.shared, id: &id };
        tracing::trace!(method, id, "request");
        if self.inner.out.send(Message::text(text)).is_err() {
            return Err(Error::ConnectionLost(self.inner.shared.close_reason()));
        }
        let result = rx.await.unwrap_or_else(|_| Err(Error::ConnectionLost(self.inner.shared.close_reason())));
        result.map_err(|e| match e {
            Error::Api { error, .. } => Error::Api { method: method.to_owned(), error },
            other => other,
        })
    }

    /// Calls a method and decodes its result, also returning the response's `seq`.
    ///
    /// Events with a `seq` at or below the returned one are already part of the result; apply
    /// only later ones on top of it.
    pub async fn call_with_seq<M: Method>(&self, params: M) -> Result<(u64, M::Output)> {
        let payload =
            serde_json::to_value(&params).map_err(|source| Error::Encode { method: M::NAME.into(), source })?;
        let resp = self.call_raw(M::NAME, payload).await?;
        Ok((resp.seq, decode::<M::Output>(M::NAME, resp.payload)?))
    }

    /// Calls a method and decodes its result.
    pub async fn call<M: Method>(&self, params: M) -> Result<M::Output> {
        Ok(self.call_with_seq(params).await?.1)
    }

    /// Calls a block's method, such as [`crate::api::terminal::Write`].
    pub async fn call_block<M: BlockMethod>(&self, block: &BlockRef, args: M) -> Result<M::Output> {
        self.call_block_named(block, M::NAME, &args).await
    }

    /// Calls a block method by its full name, for a method that several creators provide in the
    /// same shape, such as `drop`, on a block whose creator is known only at run time.
    pub(crate) async fn call_block_named<A: Serialize, O: serde::de::DeserializeOwned>(
        &self,
        block: &BlockRef,
        method: &str,
        args: &A,
    ) -> Result<O> {
        let args = serde_json::to_value(args).map_err(|source| Error::Encode { method: method.into(), source })?;
        let payload = json!({"session_id": block.session_id, "block_id": block.block_id, "args": args});
        let resp = self.call_raw(method, payload).await?;
        decode::<O>(method, resp.payload)
    }

    /// Attaches to a session with `session.attach` and returns its view.
    ///
    /// A connection must attach to a session before it can call methods that name it, open
    /// data connections to its blocks, or own them. It then receives the session's events.
    pub async fn attach(&self, session_id: &str) -> Result<crate::api::types::SessionView> {
        Ok(self.call(crate::api::session::Attach { session_id: session_id.to_owned() }).await?.view)
    }

    /// Calls a method, giving up after `timeout`. The server may still finish the request.
    pub async fn call_timeout<M: Method>(&self, params: M, timeout: Duration) -> Result<M::Output> {
        tokio::time::timeout(timeout, self.call(params)).await.map_err(|_| Error::Timeout(timeout))?
    }
}

fn decode<T: serde::de::DeserializeOwned>(method: &str, payload: Value) -> Result<T> {
    // A successful response may leave its payload out when the method returns nothing.
    let input = if payload.is_null() { Value::Object(Default::default()) } else { payload };
    serde_json::from_value::<T>(input.clone()).map_err(|source| Error::Decode {
        method: method.to_owned(),
        source,
        payload: input,
    })
}

/// Removes a request's entry if its future is dropped before the response arrives.
struct PendingGuard<'a> {
    shared: &'a Shared,
    id: &'a str,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if let Some(p) = self.shared.pending.lock().unwrap().as_mut() {
            p.remove(self.id);
        }
    }
}

fn hello(options: &ClientBuilder) -> Result<String> {
    let mut hello = json!({
        "type": "hello",
        "api_revision": crate::api::API_REVISION,
        "api_min_revision": options.min_api_revision,
        "client": options.info,
    });
    if let Some(token) = &options.reconnect_token {
        hello["reconnect_token"] = Value::String(token.expose().to_owned());
    }
    let text = hello.to_string();
    if text.len() > MAX_HELLO_BYTES {
        return Err(Error::Handshake(format!(
            "the hello is {} bytes, over the server's limit of {MAX_HELLO_BYTES}; shorten the client's name, version, or label",
            text.len()
        )));
    }
    Ok(text)
}

async fn read_welcome(ws: &mut Ws) -> Result<Welcome> {
    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Text(text) => {
                let v: Value = serde_json::from_str(&text)
                    .map_err(|e| Error::Handshake(format!("the first message isn't JSON: {e}")))?;
                if v["type"] != "welcome" {
                    return Err(Error::Handshake(format!("expected a welcome, got {}", v["type"])));
                }
                let welcome: Welcome =
                    serde_json::from_value(v).map_err(|e| Error::Handshake(format!("malformed welcome: {e}")))?;
                if welcome.protocol != CONTROL_SUBPROTOCOL {
                    return Err(Error::Handshake(format!("unexpected protocol {}", welcome.protocol)));
                }
                return Ok(welcome);
            }
            Message::Close(frame) => {
                let info = frame.map(|f| CloseInfo { code: f.code.into(), reason: f.reason.to_string() });
                if let Some(i) =
                    info.as_ref().filter(|i| i.code == 1008 && i.reason.starts_with("no common API revision"))
                {
                    return Err(Error::NoCommonRevision(i.reason.clone()));
                }
                return Err(Error::ConnectionLost(info));
            }
            _ => {}
        }
    }
    Err(Error::ConnectionLost(None))
}

async fn write_loop(
    mut sink: SplitSink<Ws, Message>,
    mut out: mpsc::UnboundedReceiver<Message>,
    shared: Arc<Shared>,
    keepalive: Option<Duration>,
    keepalive_timeout: Duration,
    stop: watch::Sender<bool>,
) {
    let interval = keepalive.unwrap_or(Duration::from_secs(3600 * 24 * 365));
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
    let mut closed = shared.closed.subscribe();
    let mut closed_sel = shared.closed.subscribe();
    loop {
        tokio::select! {
            msg = out.recv() => match msg {
                Some(m) => {
                    let is_close = matches!(m, Message::Close(_));
                    if sink.send(m).await.is_err() {
                        break;
                    }
                    if is_close {
                        // Keep the sink open until the reader sees the server's close.
                        let _ = closed.wait_for(Option::is_some).await.map(|_| ());
                        break;
                    }
                }
                None => {
                    // Every client handle is gone.
                    let _ = sink.send(Message::Close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() }))).await;
                    let _ = tokio::time::timeout(Duration::from_secs(5), async { let _ = closed.wait_for(Option::is_some).await; }).await;
                    break;
                }
            },
            _ = ticker.tick(), if keepalive.is_some() => {
                let idle = shared.last_rx.lock().unwrap().elapsed();
                if idle > interval + keepalive_timeout {
                    tracing::warn!(?idle, "Rex server stopped answering pings");
                    break;
                }
                if sink.send(Message::Ping(Default::default())).await.is_err() {
                    break;
                }
            }
            _ = async { let _ = closed_sel.wait_for(Option::is_some).await; } => break,
        }
    }
    let _ = stop.send(true);
}

async fn read_loop(mut stream: SplitStream<Ws>, shared: Arc<Shared>, mut stop: watch::Receiver<bool>) {
    let mut close = None;
    loop {
        let msg = tokio::select! {
            msg = stream.next() => msg,
            _ = stop.wait_for(|s| *s) => break,
        };
        let Some(msg) = msg else { break };
        let msg = match msg {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!(error = %e, "control connection failed");
                break;
            }
        };
        *shared.last_rx.lock().unwrap() = Instant::now();
        match msg {
            Message::Text(text) => handle_text(&shared, &text),
            Message::Close(frame) => {
                close = frame.map(|f| CloseInfo { code: f.code.into(), reason: f.reason.to_string() });
                break;
            }
            // Pings are answered by the WebSocket layer; pongs only refresh `last_rx`.
            _ => {}
        }
    }
    tracing::debug!(close = ?close, "control connection closed");
    shared.finish(close);
}

fn handle_text(shared: &Shared, text: &str) {
    let v: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(error = %e, "ignoring a control message that isn't JSON");
            return;
        }
    };
    match v["type"].as_str() {
        Some("response") => {
            let Some(id) = v["id"].as_str() else { return };
            let tx = shared.pending.lock().unwrap().as_mut().and_then(|p| p.remove(id));
            let Some(tx) = tx else { return };
            let seq = v["seq"].as_u64().unwrap_or(0);
            let result = match v.get("error").filter(|e| !e.is_null()) {
                Some(err) => match serde_json::from_value::<ApiError>(err.clone()) {
                    Ok(error) => Err(Error::Api { method: String::new(), error }),
                    Err(e) => Err(Error::Handshake(format!("malformed error in a response: {e}"))),
                },
                None => Ok(RawResponse { seq, payload: v.get("payload").cloned().unwrap_or(Value::Null) }),
            };
            let _ = tx.send(result);
        }
        Some("event") => {
            let seq = v["seq"].as_u64().unwrap_or(0);
            let event = match serde_json::from_value::<ServerEvent>(v["payload"].clone()) {
                Ok(e) => e,
                Err(e) => {
                    tracing::warn!(error = %e, "ignoring a malformed event");
                    return;
                }
            };
            if let Some(tx) = &*shared.events.lock().unwrap() {
                let _ = tx.send(Event { seq, event });
            }
        }
        // A newer server may add message types; skip them.
        _ => {}
    }
}

/// A subscription to a connection's events, from [`Client::events`].
///
/// It ends with [`Error::ConnectionLost`] when the connection does, and yields
/// [`Error::EventsLost`] if it falls more than the event capacity behind.
pub struct Events {
    rx: broadcast::Receiver<Event>,
    shared: Arc<Shared>,
}

impl Events {
    /// The next event.
    pub async fn recv(&mut self) -> Result<Event> {
        match self.rx.recv().await {
            Ok(e) => Ok(e),
            Err(broadcast::error::RecvError::Lagged(n)) => Err(Error::EventsLost(n)),
            Err(broadcast::error::RecvError::Closed) => Err(Error::ConnectionLost(self.shared.close_reason())),
        }
    }

    /// Waits for the first event that `matches` accepts, skipping others.
    pub async fn wait_for<T>(&mut self, mut matches: impl FnMut(&Event) -> Option<T>) -> Result<T> {
        loop {
            let e = self.recv().await?;
            if let Some(t) = matches(&e) {
                return Ok(t);
            }
        }
    }

    /// Like [`Events::wait_for`], giving up after `timeout`.
    pub async fn wait_for_timeout<T>(
        &mut self,
        timeout: Duration,
        matches: impl FnMut(&Event) -> Option<T>,
    ) -> Result<T> {
        tokio::time::timeout(timeout, self.wait_for(matches)).await.map_err(|_| Error::Timeout(timeout))?
    }

    /// The events as a `Stream`. It ends after the connection does.
    pub fn into_stream(self) -> impl Stream<Item = Result<Event>> + Send + Unpin {
        Box::pin(futures_util::stream::unfold((self, false), |(mut ev, done)| async move {
            if done {
                return None;
            }
            match ev.recv().await {
                Err(e @ Error::ConnectionLost(_)) => Some((Err(e), (ev, true))),
                r => Some((r, (ev, false))),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_fits_and_carries_the_revision() {
        let text = hello(&ClientBuilder::default()).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["api_revision"], crate::api::API_REVISION);
        assert_eq!(v["api_min_revision"], crate::api::API_REVISION);
        assert!(text.len() <= MAX_HELLO_BYTES);
    }

    #[test]
    fn oversized_hello_is_refused() {
        let b = ClientBuilder::default().name("x".repeat(600));
        assert!(matches!(hello(&b), Err(Error::Handshake(_))));
    }

    #[test]
    fn secrets_dont_print() {
        assert_eq!(format!("{:?}", Secret::new("tok")), "Secret(..)");
    }
}
