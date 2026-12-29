//! Errors.

use crate::endpoint::InvalidEndpoint;
use serde::{Deserialize, Serialize};

crate::wire::string_enum! {
    /// The kind of failure the server reported. Branch on this, not on the message.
    pub enum ErrorCode {
        BadRequest => "bad_request",
        NotFound => "not_found",
        MethodNotFound => "method_not_found",
        SessionNotFound => "session_not_found",
        Conflict => "conflict",
        NotSupported => "not_supported",
        Refused => "refused",
        ClientUnavailable => "client_unavailable",
        TooLarge => "too_large",
        RevisionTooLow => "revision_too_low",
        Timeout => "timeout",
        BlockUnavailable => "block_unavailable",
        PluginNotFound => "plugin_not_found",
        PluginDisabled => "plugin_disabled",
        PluginsNotRunning => "plugins_not_running",
        BlockedByDevicePolicy => "blocked_by_device_policy",
        Internal => "internal",
    }
}

/// An error the server returned for a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code} ({status}): {message}")]
pub struct ApiError {
    /// What kind of failure it was. For a code this crate doesn't know, go by [`Self::status`].
    pub code: ErrorCode,
    /// What went wrong, for people. Its wording can change between releases.
    pub message: String,
    /// A number with the meaning of an HTTP status, such as 404.
    pub status: u16,
}

/// How a WebSocket connection was closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseInfo {
    /// The close status, such as 1008.
    pub code: u16,
    /// The reason the server gave.
    pub reason: String,
}

impl std::fmt::Display for CloseInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.reason.is_empty() {
            write!(f, "status {}", self.code)
        } else {
            write!(f, "status {}: {}", self.code, self.reason)
        }
    }
}

/// Anything that can go wrong talking to a Rex server.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The server answered a request with an error.
    #[error("{method}: {error}")]
    Api {
        /// The method that failed.
        method: String,
        /// The server's error.
        error: ApiError,
    },

    /// The server address couldn't be read.
    #[error(transparent)]
    Endpoint(#[from] InvalidEndpoint),

    /// Couldn't reach the server.
    #[error("couldn't connect to {endpoint}: {source}")]
    Connect {
        /// Where it tried to connect.
        endpoint: String,
        /// Why it failed.
        #[source]
        source: std::io::Error,
    },

    /// The WebSocket layer failed.
    #[error("websocket: {0}")]
    WebSocket(#[from] Box<tokio_tungstenite::tungstenite::Error>),

    /// The server didn't complete the handshake as the protocol describes.
    #[error("handshake failed: {0}")]
    Handshake(String),

    /// The server and this client share no API revision.
    #[error("the server and this client share no API revision: {0}")]
    NoCommonRevision(String),

    /// The connection dropped. Requests that were waiting may or may not have run on the server;
    /// check the state before sending them again.
    #[error("connection lost{}", .0.as_ref().map(|c| format!(" ({c})")).unwrap_or_default())]
    ConnectionLost(Option<CloseInfo>),

    /// The connection was closed by this client.
    #[error("connection closed")]
    Closed,

    /// A request is larger than the server accepts. Nothing was sent.
    #[error("{method}: the request is {size} bytes, over the server's limit of {limit}")]
    RequestTooLarge {
        /// The method.
        method: String,
        /// The encoded request's size.
        size: usize,
        /// The server's limit.
        limit: usize,
    },

    /// Arguments couldn't be encoded as JSON.
    #[error("{method}: couldn't encode the arguments: {source}")]
    Encode {
        /// The method.
        method: String,
        /// Why.
        #[source]
        source: serde_json::Error,
    },

    /// A result didn't match the generated types. The raw payload is kept for inspection.
    #[error("{method}: the result didn't match its schema: {source}")]
    Decode {
        /// The method.
        method: String,
        /// Why.
        #[source]
        source: serde_json::Error,
        /// The result as the server sent it.
        payload: serde_json::Value,
    },

    /// A reply was valid for its schema but left out something the call needs, such as the ID
    /// of a block it created.
    #[error("{method}: {detail}")]
    Incomplete {
        /// The method.
        method: String,
        /// What was missing.
        detail: String,
    },

    /// A wait ran out of time. For a request, the server may still finish it.
    #[error("timed out after {0:?}")]
    Timeout(std::time::Duration),

    /// An event subscriber fell behind and missed events. Read the state again.
    #[error("missed {0} events; read the state again")]
    EventsLost(u64),

    /// A data connection failed.
    #[error(transparent)]
    Data(#[from] crate::data::DataError),

    /// An I/O error outside of connecting.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl From<tokio_tungstenite::tungstenite::Error> for Error {
    fn from(e: tokio_tungstenite::tungstenite::Error) -> Self {
        Error::WebSocket(Box::new(e))
    }
}

impl Error {
    /// The server's error, if this is one.
    pub fn api(&self) -> Option<&ApiError> {
        match self {
            Error::Api { error, .. } => Some(error),
            _ => None,
        }
    }

    /// The server's error code, if this is a server error.
    pub fn code(&self) -> Option<&ErrorCode> {
        self.api().map(|e| &e.code)
    }

    /// Whether the server said something the request names doesn't exist: a session, block,
    /// window, method, or anything else with status 404.
    pub fn is_not_found(&self) -> bool {
        self.api().is_some_and(|e| e.status == 404)
    }

    /// Whether the request may succeed later, once the state changes: a `conflict`,
    /// `client_unavailable`, `block_unavailable`, or a server `timeout`.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self.code(),
            Some(ErrorCode::Conflict | ErrorCode::ClientUnavailable | ErrorCode::BlockUnavailable | ErrorCode::Timeout)
        )
    }

    /// Whether the connection is gone, so the client must reconnect.
    pub fn is_disconnect(&self) -> bool {
        matches!(self, Error::ConnectionLost(_) | Error::Closed)
    }
}

/// A `Result` with this crate's [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;
