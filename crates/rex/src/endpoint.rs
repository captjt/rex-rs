//! Where a Rex server listens, and how to find it.

use std::fmt;
use std::path::{Path, PathBuf};

/// The address of a Rex server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Endpoint {
    /// A local server's Unix socket.
    Unix(PathBuf),
    /// A server reached over TCP, such as one on another machine.
    Tcp {
        /// The host name or address.
        host: String,
        /// The port.
        port: u16,
        /// Whether to use TLS (`wss://` or `https://`). Needs the `tls` feature.
        tls: bool,
    },
}

/// A server address that couldn't be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid Rex server address `{address}`: {reason}")]
pub struct InvalidEndpoint {
    /// The address as given.
    pub address: String,
    /// What's wrong with it.
    pub reason: String,
}

impl Endpoint {
    /// Finds the server the way the `rex` CLI does: the `REX_SERVER` environment variable if it is
    /// set, otherwise the platform's default socket.
    ///
    /// Inside a Rex terminal, `REX_SERVER` names the server that runs it.
    pub fn discover() -> Result<Self, InvalidEndpoint> {
        match std::env::var("REX_SERVER") {
            Ok(s) if !s.trim().is_empty() => Self::parse(&s),
            _ => Self::default_socket().map(Endpoint::Unix),
        }
    }

    /// Reads an address in any form `REX_SERVER` accepts: a socket path, a `unix://` or `unix:`
    /// URL, a `ws://`, `wss://`, `http://` or `https://` URL, or `host:port`.
    pub fn parse(address: &str) -> Result<Self, InvalidEndpoint> {
        let raw = address.trim();
        let bad = |reason: &str| InvalidEndpoint { address: address.to_owned(), reason: reason.to_owned() };
        if raw.is_empty() {
            return Err(bad("it is empty"));
        }
        if let Some(rest) = raw.strip_prefix("unix://") {
            let decoded = percent_encoding::percent_decode_str(rest)
                .decode_utf8()
                .map_err(|_| bad("the path isn't valid UTF-8 after percent-decoding"))?;
            if decoded.is_empty() {
                return Err(bad("the unix:// URL has no path"));
            }
            return Ok(Endpoint::Unix(PathBuf::from(decoded.as_ref())));
        }
        if let Some(rest) = raw.strip_prefix("unix:") {
            let decoded = percent_encoding::percent_decode_str(rest)
                .decode_utf8()
                .map_err(|_| bad("the path isn't valid UTF-8 after percent-decoding"))?;
            if !decoded.starts_with('/') {
                return Err(bad("a unix: address must start with a path, such as unix:/path/to/server.sock"));
            }
            return Ok(Endpoint::Unix(PathBuf::from(decoded.as_ref())));
        }
        for (scheme, tls, default_port) in
            [("ws://", false, 80), ("http://", false, 80), ("wss://", true, 443), ("https://", true, 443)]
        {
            if let Some(rest) = raw.strip_prefix(scheme) {
                let authority = rest.split('/').next().unwrap_or_default();
                let (host, port) = split_host_port(authority).map_err(|r| bad(&r))?;
                return Ok(Endpoint::Tcp { host, port: port.unwrap_or(default_port), tls });
            }
        }
        if raw.contains("://") {
            return Err(bad("unknown URL scheme; use unix://, ws://, wss://, http:// or https://"));
        }
        if raw.starts_with('/') || raw.starts_with('.') {
            return Ok(Endpoint::Unix(PathBuf::from(raw)));
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            let home = std::env::var_os("HOME").ok_or_else(|| bad("HOME isn't set"))?;
            return Ok(Endpoint::Unix(Path::new(&home).join(rest)));
        }
        let (host, port) = split_host_port(raw).map_err(|r| bad(&r))?;
        let port = port.ok_or_else(|| bad("a host needs a port, such as localhost:7000"))?;
        Ok(Endpoint::Tcp { host, port, tls: false })
    }

    /// The socket a local server listens on by default.
    ///
    /// - macOS: `~/Library/Application Support/rex/server.sock`
    /// - elsewhere: `$XDG_RUNTIME_DIR/rex/server.sock`, or
    ///   `${XDG_STATE_HOME:-~/.local/state}/rex/run/server.sock` without a runtime directory.
    pub fn default_socket() -> Result<PathBuf, InvalidEndpoint> {
        let bad = |reason: &str| InvalidEndpoint { address: "<default>".into(), reason: reason.into() };
        let home = std::env::var_os("HOME").map(PathBuf::from);
        if cfg!(target_os = "macos") {
            let home = home.ok_or_else(|| bad("HOME isn't set"))?;
            return Ok(home.join("Library/Application Support/rex/server.sock"));
        }
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) {
            return Ok(PathBuf::from(dir).join("rex/server.sock"));
        }
        let state = match std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
            Some(d) => PathBuf::from(d),
            None => home.ok_or_else(|| bad("HOME isn't set"))?.join(".local/state"),
        };
        Ok(state.join("rex/run/server.sock"))
    }

    /// The `ws://` or `wss://` URL of a path on this server, as sent in the WebSocket handshake.
    /// Over a Unix socket any host name works, so it uses `localhost`.
    pub(crate) fn ws_url(&self, path: &str) -> String {
        match self {
            Endpoint::Unix(_) => format!("ws://localhost{path}"),
            Endpoint::Tcp { host, port, tls } => {
                let scheme = if *tls { "wss" } else { "ws" };
                let host = if host.contains(':') { format!("[{host}]") } else { host.clone() };
                format!("{scheme}://{host}:{port}{path}")
            }
        }
    }
}

fn split_host_port(authority: &str) -> Result<(String, Option<u16>), String> {
    if authority.is_empty() {
        return Err("no host".into());
    }
    // [v6]:port
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or("unclosed [ in IPv6 address")?;
        let port = match after.strip_prefix(':') {
            Some(p) => Some(p.parse().map_err(|_| format!("bad port `{p}`"))?),
            None if after.is_empty() => None,
            None => return Err(format!("unexpected `{after}` after the address")),
        };
        return Ok((host.to_owned(), port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => {
            Ok((host.to_owned(), Some(port.parse().map_err(|_| format!("bad port `{port}`"))?)))
        }
        _ => Ok((authority.to_owned(), None)),
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Endpoint::Unix(p) => write!(f, "unix://{}", p.display()),
            Endpoint::Tcp { .. } => f.write_str(&self.ws_url("")),
        }
    }
}

impl std::str::FromStr for Endpoint {
    type Err = InvalidEndpoint;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tcp(host: &str, port: u16, tls: bool) -> Endpoint {
        Endpoint::Tcp { host: host.into(), port, tls }
    }

    #[test]
    fn parses_every_form() {
        assert_eq!(
            Endpoint::parse("unix:///Users/me/Library/Application%20Support/rex/server.sock").unwrap(),
            Endpoint::Unix("/Users/me/Library/Application Support/rex/server.sock".into())
        );
        assert_eq!(
            Endpoint::parse("unix:/Users/me/Library/Application%20Support/rex/server.sock").unwrap(),
            Endpoint::Unix("/Users/me/Library/Application Support/rex/server.sock".into())
        );
        assert_eq!(Endpoint::parse("unix:/tmp/rex.sock").unwrap(), Endpoint::Unix("/tmp/rex.sock".into()));
        assert_eq!(Endpoint::parse("/tmp/rex.sock").unwrap(), Endpoint::Unix("/tmp/rex.sock".into()));
        assert_eq!(Endpoint::parse("localhost:7000").unwrap(), tcp("localhost", 7000, false));
        assert_eq!(Endpoint::parse("ws://10.0.0.2:9/x").unwrap(), tcp("10.0.0.2", 9, false));
        assert_eq!(Endpoint::parse("https://box.example.ts.net").unwrap(), tcp("box.example.ts.net", 443, true));
        assert_eq!(Endpoint::parse("wss://[::1]:8443").unwrap(), tcp("::1", 8443, true));
        assert_eq!(Endpoint::parse("http://host").unwrap(), tcp("host", 80, false));
    }

    #[test]
    fn rejects_bad_addresses() {
        for bad in ["", "ftp://x", "localhost", "host:notaport", "unix://", "unix:", "unix:relative.sock", "wss://[::1"]
        {
            assert!(Endpoint::parse(bad).is_err(), "{bad} should fail");
        }
    }

    #[test]
    fn urls() {
        assert_eq!(Endpoint::Unix("/s".into()).ws_url("/api/control"), "ws://localhost/api/control");
        assert_eq!(tcp("::1", 1, true).ws_url("/api/data"), "wss://[::1]:1/api/data");
    }
}
