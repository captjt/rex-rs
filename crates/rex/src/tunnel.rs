//! TCP forwarding between this machine and the server's machine, through tunnel blocks.
//!
//! - [`forward_local`] listens here and connects each connection to a host and port as seen from
//!   the server: a local forward.
//! - [`forward_remote`] listens on the server's machine and connects each connection to an
//!   address here: a remote forward.
//!
//! Each TCP connection is one byte stream. A FIN on one side becomes a half-close of the stream,
//! and the other way round. A tunnel belongs to the client that created it, and only that client
//! may open its streams, so a forward stops when its client's connection ends.

use crate::api::events::{ServerEvent, SessionEvent};
use crate::api::{self, BlockEventKind, tunnel as tn};
use crate::client::{BlockRef, Client};
use crate::data::bytes::{BytesReader, BytesStream, BytesWriter, MAX_MESSAGE, new_ref};
use crate::error::{Error, Result};
use crate::layout::FlavorOptions;
use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// Where a local forward's tunnel connects on the server's side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A host and port.
    Tcp {
        /// The host, as a name or an address.
        host: String,
        /// The port.
        port: u16,
    },
    /// A Unix socket on the server's machine.
    Unix(String),
}

/// A running forward. It stops when dropped, or with [`Forward::close`], which also removes
/// the tunnel block.
#[derive(Debug)]
pub struct Forward {
    client: Client,
    block: BlockRef,
    local: Option<SocketAddr>,
    remote: Option<String>,
    task: JoinHandle<()>,
}

impl Forward {
    /// The tunnel block.
    pub fn block(&self) -> &BlockRef {
        &self.block
    }

    /// For a local forward, the address it listens on here.
    pub fn local_addr(&self) -> Option<SocketAddr> {
        self.local
    }

    /// For a remote forward, the address the tunnel listens on at the server, as the server
    /// reports it (including the port it picked for port 0).
    pub fn remote_address(&self) -> Option<&str> {
        self.remote.as_deref()
    }

    /// Stops forwarding and closes the tunnel block. Connections already open are cut.
    pub async fn close(self) -> Result<()> {
        self.task.abort();
        self.client
            .call(api::block::Close {
                session_id: self.block.session_id.clone(),
                block_id: Some(self.block.block_id.clone()),
                ..Default::default()
            })
            .await
            .map(|_| ())
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn new_tunnel<O: FlavorOptions>(client: &Client, session_id: &str, options: O, label: &str) -> Result<BlockRef> {
    let created = client
        .call(api::session::NewBlock {
            session_id: session_id.to_owned(),
            flavor: O::FLAVOR.to_owned(),
            options: serde_json::to_value(&options).unwrap_or_default(),
            label: Some(label.to_owned()),
            host: None,
            idempotency_key: None,
        })
        .await?;
    Ok(BlockRef::new(
        session_id,
        created.block_id.ok_or_else(|| crate::Error::Incomplete {
            method: "session.new_block".into(),
            detail: "no block_id in the result".into(),
        })?,
    ))
}

/// Listens on `listen` here and connects each connection to `target`, as seen from the server.
///
/// The client must be attached to the session with `session.attach`, which makes it the tunnel's
/// owner.
pub async fn forward_local(client: &Client, session_id: &str, listen: SocketAddr, target: Target) -> Result<Forward> {
    let listener = TcpListener::bind(listen).await?;
    let local = listener.local_addr()?;
    let options = match &target {
        Target::Tcp { host, port } => tn::DialOptions {
            host: Some(host.clone()),
            port: Some(u64::from(*port)),
            path: None,
            client_address: Some(local.to_string()),
        },
        Target::Unix(path) => tn::DialOptions {
            host: None,
            port: None,
            path: Some(path.clone()),
            client_address: Some(local.to_string()),
        },
    };
    let block = new_tunnel(client, session_id, options, "rex-rs forward").await?;
    let (c, b) = (client.clone(), block.clone());
    let task = tokio::spawn(async move {
        while let Ok((tcp, peer)) = listener.accept().await {
            let (c, b) = (c.clone(), b.clone());
            tokio::spawn(async move {
                let result = async {
                    let stream = BytesStream::open(&c, &b, &new_ref("conn")).await?;
                    pipe(tcp, stream).await
                }
                .await;
                if let Err(e) = result {
                    tracing::debug!(%peer, error = %e, "forwarded connection failed");
                }
            });
        }
    });
    Ok(Forward { client: client.clone(), block, local: Some(local), remote: None, task })
}

/// Where a remote forward's tunnel listens on the server's machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    /// An address and port. Port 0 picks a free one; [`Forward::remote_address`] reports it.
    Tcp {
        /// The IP address, such as `127.0.0.1`.
        address: String,
        /// The port.
        port: u16,
    },
    /// A Unix socket.
    Unix(String),
}

/// Listens on the server's machine and connects each connection to `target` here.
///
/// The client must be attached to the session with `session.attach`, which makes it the
/// tunnel's owner.
pub async fn forward_remote(client: &Client, session_id: &str, listen: Listen, target: SocketAddr) -> Result<Forward> {
    // Subscribe before the tunnel exists, so no connection request is missed.
    let mut events = client.events();
    let options = match &listen {
        Listen::Tcp { address, port } => tn::ListenOptions {
            address: Some(address.clone()),
            port: Some(u64::from(*port)),
            client_target: Some(target.to_string()),
            ..Default::default()
        },
        Listen::Unix(path) => tn::ListenOptions {
            path: Some(path.clone()),
            client_target: Some(target.to_string()),
            ..Default::default()
        },
    };
    let block = new_tunnel(client, session_id, options, "rex-rs forward").await?;
    let info = client.call_block(&block, tn::Info {}).await?;
    let me = client.client_id().map(str::to_owned);
    let (c, b) = (client.clone(), block.clone());
    let task = tokio::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(e) => e,
                Err(Error::EventsLost(n)) => {
                    tracing::warn!(missed = n, "a remote forward missed events; some connections may not be carried");
                    continue;
                }
                Err(_) => return,
            };
            let Some(req) = connection_request(&event.event, &b) else { continue };
            if me.as_deref() != Some(req.client.as_str()) {
                continue;
            }
            let (c, b) = (c.clone(), b.clone());
            tokio::spawn(async move {
                let result = async {
                    let stream = BytesStream::open(&c, &b, &req.r#ref).await?;
                    match TcpStream::connect(target).await {
                        Ok(tcp) => pipe(tcp, stream).await,
                        Err(e) => {
                            stream.abort().await;
                            Err(Error::Io(e))
                        }
                    }
                }
                .await;
                if let Err(e) = result {
                    tracing::debug!(peer = %req.peer, error = %e, "forwarded connection failed");
                }
            });
        }
    });
    Ok(Forward { client: client.clone(), block, local: None, remote: info.address, task })
}

fn connection_request(event: &ServerEvent, block: &BlockRef) -> Option<tn::events::ConnectionRequested> {
    let ServerEvent::Session(env) = event else { return None };
    if env.session_id != block.session_id {
        return None;
    }
    let SessionEvent::BlockEvent(be) = &env.event else { return None };
    if be.block_id != block.block_id {
        return None;
    }
    match be.decode() {
        BlockEventKind::Tunnel(tn::events::Event::ConnectionRequested(req)) => Some(req),
        _ => None,
    }
}

/// Carries one TCP connection over one byte stream, in both directions, keeping half-closes.
pub async fn pipe(tcp: TcpStream, stream: BytesStream) -> Result<()> {
    tcp.set_nodelay(true).ok();
    let (tcp_r, tcp_w) = tcp.into_split();
    let (reader, writer) = stream.split();
    let up = upstream(tcp_r, writer);
    let down = downstream(reader, tcp_w);
    // If either direction fails, dropping the other cuts the connection.
    tokio::try_join!(up, down).map(|_| ())
}

async fn upstream(mut tcp: tokio::net::tcp::OwnedReadHalf, mut writer: BytesWriter) -> Result<()> {
    let mut buf = vec![0u8; MAX_MESSAGE];
    loop {
        let n = tcp.read(&mut buf).await?;
        if n == 0 {
            return writer.finish().await;
        }
        writer.send(&buf[..n]).await?;
    }
}

async fn downstream(mut reader: BytesReader, mut tcp: tokio::net::tcp::OwnedWriteHalf) -> Result<()> {
    while let Some(chunk) = reader.recv().await? {
        tcp.write_all(&chunk).await?;
    }
    tcp.shutdown().await?;
    reader.wait_closed().await
}
