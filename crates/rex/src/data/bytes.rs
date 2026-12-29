//! The byte stream (`rex.data.bytes.v1`), which carries file transfers and tunnel connections.
//!
//! Unlike the terminal stream it runs both ways. Each side sends binary messages, and ends its
//! own direction with an empty message, a half-close. The server closes the connection with
//! status 1000 once the transfer is complete.

use super::codec::{self, ServerHandshake};
use super::{BYTES_SUBPROTOCOL, DataError};
use crate::client::{BlockRef, Client};
use crate::endpoint::Endpoint;
use crate::error::{CloseInfo, Error, Result};
use crate::transport::{self, Ws};
use bytes::Bytes;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;

/// The largest message either side sends.
pub const MAX_MESSAGE: usize = 64 * 1024;
/// The close status this client uses to abort a transfer.
const ABORT: u16 = 4001;

/// A byte stream, split into its two directions with [`BytesStream::split`] or used whole.
pub struct BytesStream {
    reader: BytesReader,
    writer: BytesWriter,
}

impl std::fmt::Debug for BytesStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BytesStream")
            .field("received", &self.reader.received)
            .field("sent", &self.writer.sent)
            .finish_non_exhaustive()
    }
}

/// The receiving half of a [`BytesStream`].
pub struct BytesReader {
    stream: SplitStream<Ws>,
    received: u64,
    remote_ended: bool,
    close: Option<CloseInfo>,
}

/// The sending half of a [`BytesStream`].
pub struct BytesWriter {
    sink: SplitSink<Ws, Message>,
    sent: u64,
    ended: bool,
}

impl BytesStream {
    /// Opens a byte stream from one of a block's data sources, such as a tunnel's `conn:` ref.
    pub async fn open(client: &Client, block: &BlockRef, data_ref_id: &str) -> Result<Self> {
        let ticket = client
            .call(crate::api::data::Connect {
                session_id: block.session_id.clone(),
                block_id: block.block_id.clone(),
                data_ref_id: data_ref_id.to_owned(),
                subprotocol: Some(BYTES_SUBPROTOCOL.to_owned()),
                channel_nonce: None,
            })
            .await?
            .ticket;
        Self::open_with_ticket(client.endpoint(), &ticket).await
    }

    /// Opens a byte stream with a ticket, such as one from `download_begin`.
    pub async fn open_with_ticket(endpoint: &Endpoint, ticket: &str) -> Result<Self> {
        let ticket = codec::decode_ticket(ticket)?;
        let mut ws = transport::open(endpoint, "/api/data", BYTES_SUBPROTOCOL).await?;
        ws.send(Message::binary(codec::encode_hello(&ticket).to_vec())).await?;
        loop {
            match ws.next().await {
                Some(Ok(Message::Binary(b))) => match codec::decode_server_handshake(&b)? {
                    ServerHandshake::Welcome(_) => break,
                    ServerHandshake::Reject(r) => return Err(Error::Data(DataError::Rejected(r))),
                },
                Some(Ok(Message::Close(frame))) => {
                    let info = frame.map(|f| CloseInfo { code: f.code.into(), reason: f.reason.to_string() });
                    return Err(Error::Data(DataError::Closed(
                        info.unwrap_or(CloseInfo { code: 1006, reason: String::new() }),
                    )));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                None => return Err(Error::ConnectionLost(None)),
            }
        }
        let (sink, stream) = ws.split();
        Ok(Self {
            reader: BytesReader { stream, received: 0, remote_ended: false, close: None },
            writer: BytesWriter { sink, sent: 0, ended: false },
        })
    }

    /// The next bytes from the other side, or `None` once it has finished sending.
    pub async fn recv(&mut self) -> Result<Option<Bytes>> {
        self.reader.recv().await
    }

    /// Sends bytes, in messages of at most 64 KiB.
    pub async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.writer.send(bytes).await
    }

    /// Tells the other side this side sends nothing more.
    pub async fn finish_sending(&mut self) -> Result<()> {
        self.writer.finish().await
    }

    /// Reads everything the other side sends, then waits for the server to complete the
    /// stream. For a download.
    pub async fn read_to_end(&mut self, limit: Option<u64>) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        while let Some(chunk) = self.recv().await? {
            if limit.is_some_and(|l| out.len() as u64 + chunk.len() as u64 > l) {
                self.writer.abort().await;
                return Err(Error::Data(DataError::Malformed(format!(
                    "the transfer is larger than the limit of {} bytes",
                    limit.unwrap_or(0)
                ))));
            }
            out.extend_from_slice(&chunk);
        }
        self.reader.wait_closed().await?;
        Ok(out)
    }

    /// Sends all of `bytes`, half-closes, and waits for the server to complete the stream. For
    /// an upload.
    pub async fn write_all_and_finish(&mut self, bytes: &[u8]) -> Result<()> {
        self.send(bytes).await?;
        self.finish_sending().await?;
        // The other side may still half-close before the server closes the stream.
        while self.reader.recv().await?.is_some() {}
        self.reader.wait_closed().await
    }

    /// Splits the stream so each direction can run on its own task, as a tunnel needs.
    pub fn split(self) -> (BytesReader, BytesWriter) {
        (self.reader, self.writer)
    }

    /// Aborts the transfer.
    pub async fn abort(mut self) {
        self.writer.abort().await;
    }
}

impl BytesReader {
    /// The next bytes from the other side, or `None` once it has finished sending.
    pub async fn recv(&mut self) -> Result<Option<Bytes>> {
        if self.remote_ended || self.close.is_some() {
            return Ok(None);
        }
        loop {
            match self.stream.next().await {
                Some(Ok(Message::Binary(b))) if b.is_empty() => {
                    self.remote_ended = true;
                    return Ok(None);
                }
                Some(Ok(Message::Binary(b))) => {
                    self.received += b.len() as u64;
                    return Ok(Some(b));
                }
                Some(Ok(Message::Text(_))) => {
                    return Err(Error::Data(DataError::Malformed(
                        "the server sent a text message on a byte stream".into(),
                    )));
                }
                Some(Ok(Message::Close(frame))) => {
                    let info = frame
                        .map(|f| CloseInfo { code: f.code.into(), reason: f.reason.to_string() })
                        .unwrap_or(CloseInfo { code: 1005, reason: String::new() });
                    if info.code == 1000 {
                        // The server completed the stream; anything not half-closed is still done.
                        self.close = Some(info);
                        return Ok(None);
                    }
                    self.close = Some(info.clone());
                    return Err(Error::Data(close_error(info)));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                None => {
                    return Err(Error::Data(DataError::ResumeFailed(
                        "the byte stream dropped before it finished".into(),
                    )));
                }
            }
        }
    }

    /// Waits for the server to close the stream, and fails unless it completed it.
    pub async fn wait_closed(&mut self) -> Result<()> {
        loop {
            if let Some(info) = &self.close {
                return if info.code == 1000 { Ok(()) } else { Err(Error::Data(close_error(info.clone()))) };
            }
            match self.stream.next().await {
                Some(Ok(Message::Close(frame))) => {
                    self.close = Some(
                        frame
                            .map(|f| CloseInfo { code: f.code.into(), reason: f.reason.to_string() })
                            .unwrap_or(CloseInfo { code: 1005, reason: String::new() }),
                    );
                }
                Some(Ok(Message::Binary(b))) if b.is_empty() => self.remote_ended = true,
                Some(Ok(Message::Binary(_))) => {
                    return Err(Error::Data(DataError::Malformed("the server sent bytes after its half-close".into())));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.into()),
                None => {
                    return Err(Error::Data(DataError::ResumeFailed(
                        "the byte stream dropped before it finished".into(),
                    )));
                }
            }
        }
    }

    /// How many bytes this has received.
    pub fn received(&self) -> u64 {
        self.received
    }
}

impl BytesWriter {
    /// Sends bytes, in messages of at most 64 KiB. Sending nothing sends no message, since an
    /// empty message would end this direction.
    pub async fn send(&mut self, bytes: &[u8]) -> Result<()> {
        if self.ended {
            return Err(Error::Data(DataError::Malformed("this side already finished sending".into())));
        }
        for chunk in bytes.chunks(MAX_MESSAGE) {
            self.sink.send(Message::binary(chunk.to_vec())).await?;
            self.sent += chunk.len() as u64;
        }
        Ok(())
    }

    /// Ends this direction with a half-close.
    pub async fn finish(&mut self) -> Result<()> {
        if !self.ended {
            self.ended = true;
            self.sink.send(Message::binary(Vec::new())).await?;
        }
        Ok(())
    }

    /// Aborts the transfer.
    pub async fn abort(&mut self) {
        let frame = CloseFrame { code: ABORT.into(), reason: "aborted".into() };
        let _ = tokio::time::timeout(Duration::from_secs(2), self.sink.send(Message::Close(Some(frame)))).await;
    }

    /// How many bytes this has sent.
    pub fn sent(&self) -> u64 {
        self.sent
    }
}

fn close_error(info: CloseInfo) -> DataError {
    match (info.code, info.reason.as_str()) {
        (_, "data provider unavailable") => DataError::Unavailable(info),
        (_, "data provider failed") => DataError::Failed(info),
        (1001, _) => DataError::Canceled(info),
        (1013, _) => DataError::ReconnectRequired(info),
        _ => DataError::Closed(info),
    }
}

/// A new data ref such as `download:<uuid>`, in the lower-case canonical form the server wants.
pub(crate) fn new_ref(kind: &str) -> String {
    format!("{kind}:{}", uuid::Uuid::new_v4().hyphenated())
}
