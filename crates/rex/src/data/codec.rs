//! The fixed binary handshake messages of a data connection.
//!
//! | Message | Size | Layout |
//! | --- | --- | --- |
//! | HELLO | 17 | `0x01`, 16-byte ticket |
//! | RESUME | 25 | `0x02`, 16-byte reconnect token, u64 LE bytes received |
//! | WELCOME | 32 | `0x81`, 16-byte reconnect token, 3 zero bytes, u32 LE resume window in ms, u64 LE nonce |
//! | REJECT | 2 | `0x82`, reason |

use super::DataError;
use base64::Engine as _;
use std::time::Duration;

const HELLO: u8 = 0x01;
const RESUME: u8 = 0x02;
const WELCOME: u8 = 0x81;
const REJECT: u8 = 0x82;

/// The length of a HELLO.
pub const HELLO_LEN: usize = 17;
/// The length of a RESUME.
pub const RESUME_LEN: usize = 25;
/// The length of a WELCOME.
pub const WELCOME_LEN: usize = 32;

/// A one-time ticket from `data.connect`, decoded.
pub type Ticket = [u8; 16];
/// A data connection's reconnect token.
pub type Token = [u8; 16];

/// Decodes a ticket as `data.connect` returns it: 22 base64url characters without padding.
pub fn decode_ticket(ticket: &str) -> Result<Ticket, DataError> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(ticket.trim_end_matches('='))
        .map_err(|e| DataError::Malformed(format!("the ticket isn't base64url: {e}")))?;
    bytes.try_into().map_err(|b: Vec<u8>| DataError::Malformed(format!("the ticket is {} bytes, not 16", b.len())))
}

/// Encodes a ticket as `data.connect` returns it.
pub fn encode_ticket(ticket: &Ticket) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(ticket)
}

/// A HELLO, which opens a new stream with a ticket.
pub fn encode_hello(ticket: &Ticket) -> [u8; HELLO_LEN] {
    let mut out = [0u8; HELLO_LEN];
    out[0] = HELLO;
    out[1..].copy_from_slice(ticket);
    out
}

/// A RESUME, which continues a stream after the given number of bytes.
pub fn encode_resume(token: &Token, received: u64) -> [u8; RESUME_LEN] {
    let mut out = [0u8; RESUME_LEN];
    out[0] = RESUME;
    out[1..17].copy_from_slice(token);
    out[17..].copy_from_slice(&received.to_le_bytes());
    out
}

/// The server's WELCOME.
#[derive(Clone, PartialEq, Eq)]
pub struct DataWelcome {
    /// The token for resuming this stream. Each WELCOME has a new one.
    pub reconnect_token: Token,
    /// How long the server keeps the stream waiting for a resume after the connection drops.
    pub resume_window: Duration,
    /// The channel nonce, never zero. The terminal stream marks Rex's own messages with it.
    pub nonce: u64,
}

impl std::fmt::Debug for DataWelcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataWelcome")
            .field("reconnect_token", &"..")
            .field("resume_window", &self.resume_window)
            .field("nonce", &self.nonce)
            .finish()
    }
}

/// Why the server refused a HELLO or RESUME.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RejectReason {
    /// The ticket or token is unknown, expired, used, someone else's, or its session is gone.
    InvalidTicket,
    /// This client already has a connection to this data source. Resume instead.
    AlreadyConnected,
    /// The stream isn't available, such as when its block has closed.
    Unavailable,
    /// Opening the connection would pass a limit. Try again later.
    LimitReached,
    /// The handshake was malformed or late, or a RESUME counted more bytes than were sent.
    Malformed,
    /// The server failed.
    ServerFailed,
    /// The ticket or token was issued for a different subprotocol.
    WrongSubprotocol,
    /// A reason this crate doesn't know.
    Other(u8),
}

impl RejectReason {
    /// The reason byte on the wire.
    pub fn from_byte(b: u8) -> Self {
        match b {
            0x01 => Self::InvalidTicket,
            0x02 => Self::AlreadyConnected,
            0x03 => Self::Unavailable,
            0x04 => Self::LimitReached,
            0x05 => Self::Malformed,
            0x06 => Self::ServerFailed,
            0x07 => Self::WrongSubprotocol,
            other => Self::Other(other),
        }
    }

    /// The reason as a byte.
    pub fn to_byte(self) -> u8 {
        match self {
            Self::InvalidTicket => 0x01,
            Self::AlreadyConnected => 0x02,
            Self::Unavailable => 0x03,
            Self::LimitReached => 0x04,
            Self::Malformed => 0x05,
            Self::ServerFailed => 0x06,
            Self::WrongSubprotocol => 0x07,
            Self::Other(b) => b,
        }
    }
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::InvalidTicket => "the ticket or token is unknown, expired, already used, or not yours",
            Self::AlreadyConnected => "this client already has a connection to that data source",
            Self::Unavailable => "the stream isn't available",
            Self::LimitReached => "a server limit was reached",
            Self::Malformed => "the handshake was malformed or late",
            Self::ServerFailed => "the server failed",
            Self::WrongSubprotocol => "the ticket is for a different subprotocol",
            Self::Other(b) => return write!(f, "unknown reason 0x{b:02x}"),
        };
        f.write_str(s)
    }
}

/// The server's answer to a HELLO or RESUME.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerHandshake {
    /// The stream is open.
    Welcome(DataWelcome),
    /// The server refused, and is closing the connection.
    Reject(RejectReason),
}

/// Reads a WELCOME or REJECT.
pub fn decode_server_handshake(msg: &[u8]) -> Result<ServerHandshake, DataError> {
    match msg.first() {
        Some(&WELCOME) => {
            if msg.len() != WELCOME_LEN {
                return Err(DataError::Malformed(format!("a WELCOME is {WELCOME_LEN} bytes, got {}", msg.len())));
            }
            let reconnect_token: Token = msg[1..17].try_into().expect("length checked");
            let window_ms = u32::from_le_bytes(msg[20..24].try_into().expect("length checked"));
            let nonce = u64::from_le_bytes(msg[24..32].try_into().expect("length checked"));
            if nonce == 0 {
                return Err(DataError::Malformed("the WELCOME's nonce is zero".into()));
            }
            Ok(ServerHandshake::Welcome(DataWelcome {
                reconnect_token,
                resume_window: Duration::from_millis(window_ms.into()),
                nonce,
            }))
        }
        Some(&REJECT) if msg.len() >= 2 => Ok(ServerHandshake::Reject(RejectReason::from_byte(msg[1]))),
        Some(b) => Err(DataError::Malformed(format!("unexpected handshake message 0x{b:02x} ({} bytes)", msg.len()))),
        None => Err(DataError::Malformed("empty handshake message".into())),
    }
}

/// Encodes a WELCOME, for test servers.
pub fn encode_welcome(w: &DataWelcome) -> [u8; WELCOME_LEN] {
    let mut out = [0u8; WELCOME_LEN];
    out[0] = WELCOME;
    out[1..17].copy_from_slice(&w.reconnect_token);
    let ms = u32::try_from(w.resume_window.as_millis()).unwrap_or(u32::MAX);
    out[20..24].copy_from_slice(&ms.to_le_bytes());
    out[24..32].copy_from_slice(&w.nonce.to_le_bytes());
    out
}

/// Encodes a REJECT, for test servers.
pub fn encode_reject(reason: RejectReason) -> [u8; 2] {
    [REJECT, reason.to_byte()]
}

/// A client message a test server received: a HELLO or RESUME.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientHandshake {
    /// A HELLO with its ticket.
    Hello(Ticket),
    /// A RESUME with its token and byte count.
    Resume(Token, u64),
}

/// Reads a HELLO or RESUME, ignoring bytes past the fixed part as the server does.
pub fn decode_client_handshake(msg: &[u8]) -> Result<ClientHandshake, DataError> {
    match msg.first() {
        Some(&HELLO) if msg.len() >= HELLO_LEN => {
            Ok(ClientHandshake::Hello(msg[1..17].try_into().expect("length checked")))
        }
        Some(&RESUME) if msg.len() >= RESUME_LEN => Ok(ClientHandshake::Resume(
            msg[1..17].try_into().expect("length checked"),
            u64::from_le_bytes(msg[17..25].try_into().expect("length checked")),
        )),
        _ => Err(DataError::Malformed("not a HELLO or RESUME".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn ticket_matches_the_documented_example() {
        // The server's example ticket encodes the bytes 0..16.
        let t = decode_ticket("AAECAwQFBgcICQoLDA0ODw").unwrap();
        assert_eq!(t, core::array::from_fn::<u8, 16, _>(|i| i as u8));
        assert_eq!(encode_ticket(&t), "AAECAwQFBgcICQoLDA0ODw");
        assert!(decode_ticket("short").is_err());
    }

    #[test]
    fn layouts() {
        let hello = encode_hello(&[7; 16]);
        assert_eq!(hello[0], 0x01);
        assert_eq!(&hello[1..], &[7; 16]);
        let resume = encode_resume(&[1; 16], 0x0102);
        assert_eq!(resume[0], 0x02);
        assert_eq!(&resume[17..], &[0x02, 0x01, 0, 0, 0, 0, 0, 0]);
        assert_eq!(decode_server_handshake(&[0x82, 0x03]).unwrap(), ServerHandshake::Reject(RejectReason::Unavailable));
        assert!(decode_server_handshake(&[0x81; 31]).is_err());
    }

    proptest! {
        #[test]
        fn welcome_round_trips(token in any::<[u8; 16]>(), ms in any::<u32>(), nonce in 1u64..) {
            let w = DataWelcome { reconnect_token: token, resume_window: Duration::from_millis(ms.into()), nonce };
            let bytes = encode_welcome(&w);
            prop_assert_eq!(&bytes[17..20], &[0, 0, 0]);
            prop_assert_eq!(decode_server_handshake(&bytes).unwrap(), ServerHandshake::Welcome(w));
        }

        #[test]
        fn client_handshakes_round_trip(token in any::<[u8; 16]>(), n in any::<u64>(), extra in proptest::collection::vec(any::<u8>(), 0..8)) {
            let mut hello = encode_hello(&token).to_vec();
            hello.extend(&extra);
            prop_assert_eq!(decode_client_handshake(&hello).unwrap(), ClientHandshake::Hello(token));
            let mut resume = encode_resume(&token, n).to_vec();
            resume.extend(&extra);
            prop_assert_eq!(decode_client_handshake(&resume).unwrap(), ClientHandshake::Resume(token, n));
        }

        #[test]
        fn reject_reasons_round_trip(b in any::<u8>()) {
            prop_assert_eq!(RejectReason::from_byte(b).to_byte(), b);
        }
    }
}
