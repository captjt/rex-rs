use super::DataError;
use super::codec::{self, DataWelcome, ServerHandshake, Ticket};
use crate::api;
use crate::client::{BlockRef, Client};
use crate::endpoint::Endpoint;
use crate::error::{CloseInfo, Error, Result};
use crate::transport::{self, Ws};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

const DATA_PATH: &str = "/api/data";

/// Why a stream ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum End {
    /// The stream finished (status 1000), such as a download that sent all its bytes.
    Finished,
    /// The block closed (status 4000). Don't reconnect.
    BlockClosed,
}

/// One block's byte stream over a data connection.
///
/// Read it with [`DataStream::next_chunk`]. When the connection drops without the server ending
/// the stream, it resumes on a new connection, counting exactly the bytes already returned, so
/// nothing is lost or repeated.
pub struct DataStream {
    ws: Option<Ws>,
    endpoint: Endpoint,
    subprotocol: &'static str,
    welcome: DataWelcome,
    received: u64,
    resumes: u32,
    end: Option<End>,
}

impl std::fmt::Debug for DataStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataStream")
            .field("endpoint", &self.endpoint)
            .field("subprotocol", &self.subprotocol)
            .field("received", &self.received)
            .field("end", &self.end)
            .finish_non_exhaustive()
    }
}

impl DataStream {
    /// Opens a stream from one of a block's data sources.
    ///
    /// The client must be attached to the block's session with `session.attach` or
    /// `session.bootstrap`; `session.attach_all` isn't enough.
    pub async fn open(client: &Client, block: &BlockRef, data_ref_id: &str, subprotocol: &'static str) -> Result<Self> {
        let ticket = client
            .call(api::data::Connect {
                session_id: block.session_id.clone(),
                block_id: block.block_id.clone(),
                data_ref_id: data_ref_id.to_owned(),
                subprotocol: Some(subprotocol.to_owned()),
                channel_nonce: None,
            })
            .await?
            .ticket;
        Self::open_with_ticket(client.endpoint().clone(), &ticket, subprotocol).await
    }

    /// Opens a stream with a ticket from `data.connect` or a block method such as
    /// `download_begin`. A ticket works once, even if the handshake fails.
    pub async fn open_with_ticket(endpoint: Endpoint, ticket: &str, subprotocol: &'static str) -> Result<Self> {
        let ticket: Ticket = codec::decode_ticket(ticket)?;
        let mut ws = transport::open(&endpoint, DATA_PATH, subprotocol).await?;
        ws.send(Message::binary(codec::encode_hello(&ticket).to_vec())).await?;
        let welcome = read_handshake(&mut ws).await?;
        Ok(Self { ws: Some(ws), endpoint, subprotocol, welcome, received: 0, resumes: 0, end: None })
    }

    /// The channel nonce from the server's WELCOME.
    pub fn nonce(&self) -> u64 {
        self.welcome.nonce
    }

    /// How many stream bytes this has returned.
    pub fn received(&self) -> u64 {
        self.received
    }

    /// How many times the stream has been resumed on a new connection.
    pub fn resumes(&self) -> u32 {
        self.resumes
    }

    /// Why the stream ended, once [`DataStream::next_chunk`] has returned `None`.
    pub fn end(&self) -> Option<&End> {
        self.end.as_ref()
    }

    /// The next bytes of the stream, or `None` once it has ended. Where one chunk ends and the
    /// next begins has no meaning.
    pub async fn next_chunk(&mut self) -> Result<Option<Bytes>> {
        loop {
            if self.end.is_some() {
                return Ok(None);
            }
            let Some(ws) = self.ws.as_mut() else {
                return Err(Error::Data(DataError::ResumeFailed("the stream is closed".into())));
            };
            match ws.next().await {
                Some(Ok(Message::Binary(b))) => {
                    if b.is_empty() {
                        continue;
                    }
                    self.received += b.len() as u64;
                    return Ok(Some(b));
                }
                Some(Ok(Message::Close(frame))) => {
                    let info = frame.map(|f| CloseInfo { code: f.code.into(), reason: f.reason.to_string() });
                    match classify_close(info) {
                        CloseAction::End(end) => {
                            self.end = Some(end);
                            self.ws = None;
                            return Ok(None);
                        }
                        CloseAction::Resume => self.resume().await?,
                        CloseAction::Fail(e) => {
                            self.ws = None;
                            return Err(Error::Data(e));
                        }
                    }
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => {
                    tracing::debug!(error = %e, "data connection dropped; resuming");
                    self.resume().await?;
                }
                None => {
                    tracing::debug!("data connection ended without a close frame; resuming");
                    self.resume().await?;
                }
            }
        }
    }

    /// Reconnects with a RESUME, retrying within the server's resume window.
    async fn resume(&mut self) -> Result<()> {
        self.ws = None;
        let deadline = Instant::now() + self.welcome.resume_window.max(Duration::from_secs(1));
        let mut delay = Duration::from_millis(50);
        let mut last_err;
        loop {
            match self.try_resume().await {
                Ok(ws) => {
                    self.ws = Some(ws);
                    self.resumes += 1;
                    return Ok(());
                }
                // A refused RESUME ends the stream; only failures to connect are worth retrying.
                Err(e @ Error::Data(_)) => return Err(e),
                Err(e) => last_err = e,
            }
            if Instant::now() + delay > deadline {
                return Err(Error::Data(DataError::ResumeFailed(last_err.to_string())));
            }
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(Duration::from_secs(2));
        }
    }

    async fn try_resume(&mut self) -> Result<Ws> {
        let mut ws = transport::open(&self.endpoint, DATA_PATH, self.subprotocol).await?;
        ws.send(Message::binary(codec::encode_resume(&self.welcome.reconnect_token, self.received).to_vec())).await?;
        let welcome = read_handshake(&mut ws).await?;
        if welcome.nonce != self.welcome.nonce {
            return Err(Error::Data(DataError::Malformed("a resumed stream has a different nonce".into())));
        }
        self.welcome = welcome;
        Ok(ws)
    }

    /// Sends bytes to the block, for streams that carry input, such as an upload. The terminal
    /// stream ignores anything the client sends.
    pub async fn send(&mut self, bytes: impl Into<Bytes>) -> Result<()> {
        let ws = self.ws.as_mut().ok_or(Error::Data(DataError::ResumeFailed("the stream is closed".into())))?;
        ws.send(Message::Binary(bytes.into())).await?;
        Ok(())
    }

    /// Ends the stream. The server stops it at once rather than holding it for a resume.
    pub async fn close(mut self) -> Result<()> {
        if let Some(mut ws) = self.ws.take() {
            ws.send(Message::Close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() }))).await?;
            // Drain until the server's close arrives.
            let _ = tokio::time::timeout(Duration::from_secs(5), async { while ws.next().await.is_some() {} }).await;
        }
        Ok(())
    }
}

enum CloseAction {
    End(End),
    Resume,
    Fail(DataError),
}

fn classify_close(info: Option<CloseInfo>) -> CloseAction {
    let Some(info) = info else { return CloseAction::Resume };
    match (info.code, info.reason.as_str()) {
        (1000, _) => CloseAction::End(End::Finished),
        (4000, _) => CloseAction::End(End::BlockClosed),
        (1001, "keepalive timeout") => CloseAction::Resume,
        (1001, _) => CloseAction::Fail(DataError::Canceled(info)),
        (_, "data provider unavailable") => CloseAction::Fail(DataError::Unavailable(info)),
        (_, "data provider failed") => CloseAction::Fail(DataError::Failed(info)),
        (1013, _) => CloseAction::Fail(DataError::ReconnectRequired(info)),
        (1006, _) => CloseAction::Resume,
        _ => CloseAction::Fail(DataError::Closed(info)),
    }
}

async fn read_handshake(ws: &mut Ws) -> Result<DataWelcome> {
    while let Some(msg) = ws.next().await {
        match msg? {
            Message::Binary(b) => {
                return match codec::decode_server_handshake(&b)? {
                    ServerHandshake::Welcome(w) => Ok(w),
                    ServerHandshake::Reject(r) => Err(Error::Data(DataError::Rejected(r))),
                };
            }
            Message::Close(frame) => {
                let info = frame
                    .map(|f| CloseInfo { code: f.code.into(), reason: f.reason.to_string() })
                    .unwrap_or(CloseInfo { code: 1006, reason: String::new() });
                return Err(Error::Data(DataError::Closed(info)));
            }
            _ => {}
        }
    }
    Err(Error::ConnectionLost(None))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(code: u16, reason: &str) -> Option<CloseInfo> {
        Some(CloseInfo { code, reason: reason.into() })
    }

    #[test]
    fn close_codes_follow_the_protocol() {
        assert!(matches!(classify_close(close(1000, "")), CloseAction::End(End::Finished)));
        assert!(matches!(classify_close(close(4000, "block closed")), CloseAction::End(End::BlockClosed)));
        assert!(matches!(classify_close(close(1001, "keepalive timeout")), CloseAction::Resume));
        assert!(matches!(
            classify_close(close(1001, "data provider canceled")),
            CloseAction::Fail(DataError::Canceled(_))
        ));
        assert!(matches!(
            classify_close(close(1008, "data provider unavailable")),
            CloseAction::Fail(DataError::Unavailable(_))
        ));
        assert!(matches!(classify_close(close(1011, "data provider failed")), CloseAction::Fail(DataError::Failed(_))));
        assert!(matches!(
            classify_close(close(1013, "data reconnect required")),
            CloseAction::Fail(DataError::ReconnectRequired(_))
        ));
        assert!(matches!(classify_close(None), CloseAction::Resume));
    }
}
