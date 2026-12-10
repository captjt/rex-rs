//! Data connections: WebSockets that each carry one block's byte stream, such as everything a
//! terminal's program prints.
//!
//! A stream outlives its connection. If the connection drops, [`DataStream`] resumes it on a new
//! one from the exact byte it stopped at, within the server's resume window.

pub mod bytes;
pub mod codec;
mod stream;
pub mod terminal;

pub use bytes::{BytesReader, BytesStream, BytesWriter};
pub use codec::{DataWelcome, RejectReason};
pub use stream::{DataStream, End};
pub use terminal::{TerminalChunk, TerminalStream};

use crate::error::CloseInfo;

/// The terminal stream's subprotocol.
pub const TERMINAL_SUBPROTOCOL: &str = "rex.data.terminal.v1";
/// The byte stream subprotocol, used for file transfers and tunnels.
pub const BYTES_SUBPROTOCOL: &str = "rex.data.bytes.v1";

/// A data connection failure.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DataError {
    /// The server refused the HELLO or RESUME.
    #[error("the server refused the data connection: {0}")]
    Rejected(RejectReason),
    /// A handshake message or ticket was malformed.
    #[error("malformed data handshake: {0}")]
    Malformed(String),
    /// The block has no data source with that ID, or it doesn't speak the subprotocol.
    #[error("the block has no such data source ({0})")]
    Unavailable(CloseInfo),
    /// The block failed.
    #[error("the block's data source failed ({0})")]
    Failed(CloseInfo),
    /// The server can't resume the stream, such as when more output piled up than it could keep.
    /// Open a new stream.
    #[error("the stream can't be resumed; open a new one ({0})")]
    ReconnectRequired(CloseInfo),
    /// The server stopped the stream, such as when it shuts down.
    #[error("the server stopped the stream ({0})")]
    Canceled(CloseInfo),
    /// The connection dropped and resuming it failed.
    #[error("the data connection dropped and couldn't be resumed: {0}")]
    ResumeFailed(String),
    /// The connection closed in a way the protocol doesn't describe.
    #[error("the data connection closed ({0})")]
    Closed(CloseInfo),
}
