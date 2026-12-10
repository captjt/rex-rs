//! Opening WebSockets to a server over a Unix socket, TCP, or TLS.

use crate::endpoint::Endpoint;
use crate::error::{Error, Result};
use std::pin::Pin;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

pub(crate) trait Io: AsyncRead + AsyncWrite + Unpin + Send + Sync {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send + Sync> Io for T {}

pub(crate) type BoxIo = Pin<Box<dyn Io>>;
pub(crate) type Ws = WebSocketStream<BoxIo>;

/// The largest message any Rex server sends: the control limit is at most what the welcome says
/// (1 MiB today), and data messages are at most 64 KiB. Leave headroom for future servers.
const MAX_MESSAGE: usize = 64 << 20;

async fn dial(endpoint: &Endpoint) -> Result<BoxIo> {
    let connect_err = |source| Error::Connect { endpoint: endpoint.to_string(), source };
    match endpoint {
        #[cfg(unix)]
        Endpoint::Unix(path) => Ok(Box::pin(tokio::net::UnixStream::connect(path).await.map_err(connect_err)?)),
        #[cfg(not(unix))]
        Endpoint::Unix(_) => Err(connect_err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unix sockets aren't supported on this platform",
        ))),
        Endpoint::Tcp { host, port, tls } => {
            let tcp = tokio::net::TcpStream::connect((host.as_str(), *port)).await.map_err(connect_err)?;
            tcp.set_nodelay(true).ok();
            if *tls { tls_wrap(host, tcp).await.map_err(connect_err) } else { Ok(Box::pin(tcp)) }
        }
    }
}

#[cfg(feature = "tls")]
async fn tls_wrap(host: &str, tcp: tokio::net::TcpStream) -> std::io::Result<BoxIo> {
    use std::sync::{Arc, OnceLock};
    use tokio_rustls::rustls;
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    let config = CONFIG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
        Arc::new(config)
    });
    let name = rustls::pki_types::ServerName::try_from(host.to_owned())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    let stream = tokio_rustls::TlsConnector::from(config.clone()).connect(name, tcp).await?;
    Ok(Box::pin(stream))
}

#[cfg(not(feature = "tls"))]
async fn tls_wrap(_host: &str, _tcp: tokio::net::TcpStream) -> std::io::Result<BoxIo> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "this build of rex-rs has no TLS support; enable the `tls` feature for wss:// and https:// servers",
    ))
}

/// Opens a WebSocket at `path` with one subprotocol, and checks the server accepted it.
pub(crate) async fn open(endpoint: &Endpoint, path: &str, subprotocol: &'static str) -> Result<Ws> {
    let io = dial(endpoint).await?;
    let mut request = endpoint.ws_url(path).into_client_request()?;
    request.headers_mut().insert("Sec-WebSocket-Protocol", HeaderValue::from_static(subprotocol));
    let config = WebSocketConfig::default().max_message_size(Some(MAX_MESSAGE)).max_frame_size(Some(MAX_MESSAGE));
    let (ws, response) = tokio_tungstenite::client_async_with_config(request, io, Some(config)).await?;
    let chosen = response.headers().get("Sec-WebSocket-Protocol").and_then(|v| v.to_str().ok());
    if chosen != Some(subprotocol) {
        return Err(Error::Handshake(format!(
            "the server didn't accept the {subprotocol} subprotocol (got {chosen:?})"
        )));
    }
    Ok(ws)
}
