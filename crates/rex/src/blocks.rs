//! Creating blocks, on this server or on one of its hosts, discovering block creators and plugins,
//! and finding out what a block is.
//!
//! - [`Client::new_block`] creates a block from a built-in flavor's typed options;
//!   [`Client::new_block_flavor`] creates a block from any flavor name and JSON options, such as a
//!   block plugin discovered with [`Client::block_creators`].
//! - [`Client::block_info`] describes a block: its creator and flavor, the machine it runs on,
//!   the interface to draw it with, what can be dragged out of it and dropped on it, and whether
//!   it is available.
//! - [`Client::wait_until_available`] waits out a block whose plugin is starting or down, and
//!   [`Client::restart_plugin`] restarts a block plugin on a local server. While a block is down,
//!   calls on it fail with [`ErrorCode::BlockUnavailable`](crate::ErrorCode).

use crate::api::events::{ServerEvent, SessionEvent};
use crate::api::{self, block_creator, session::describe_block, types::Availability};
use crate::client::{BlockRef, Client};
use crate::error::{Error, Result};
use crate::layout::FlavorOptions;
use serde_json::Value;
use std::time::Duration;

/// The interface kind of a block that serves the terminal stream and the methods and events a
/// terminal renderer uses, as `ui` lists it. Terminals, file viewers and file browsers present it.
pub const TERMINAL_UI: &str = "terminal";

/// A block to create, from [`Client::new_block`].
#[derive(Debug, Clone)]
#[must_use = "a block is created only by `create`"]
pub struct NewBlock {
    client: Client,
    params: api::session::NewBlock,
}

impl NewBlock {
    /// The block's label, up to 128 characters. Defaults to the flavor's short name.
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.params.label = Some(label.into());
        self
    }

    /// Runs the block on a host, named by the ID of a record from `hosts.list`, such as
    /// `host:<uuid>`. The block appears in this session, and the host's server runs it. Without
    /// one, the block runs on this server.
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.params.host = Some(host.into());
        self
    }

    /// Makes the call safe to retry: a repeat with the same key a short time later creates
    /// nothing and returns the first block.
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.params.idempotency_key = Some(key.into());
        self
    }

    /// Creates the block, detached from every window.
    pub async fn create(self) -> Result<BlockRef> {
        let session_id = self.params.session_id.clone();
        let created = self.client.call(self.params).await?;
        let block_id = created.block_id.ok_or_else(|| Error::Incomplete {
            method: "session.new_block".into(),
            detail: "no block_id in the result".into(),
        })?;
        Ok(BlockRef::new(session_id, block_id))
    }
}

impl Client {
    /// Starts creating a block from a flavor's options, such as
    /// [`ShellOptions`](crate::api::terminal::ShellOptions) or
    /// [`BrowserOptions`](crate::api::fs::BrowserOptions).
    ///
    /// ```no_run
    /// # async fn demo(client: rex::Client, session_id: &str) -> rex::Result<()> {
    /// use rex::api::terminal::ShellOptions;
    /// let block = client.new_block(session_id, ShellOptions::default()).label("build").host("host:…").create().await?;
    /// let term = rex::Terminal::new(client, block);
    /// # Ok(()) }
    /// ```
    pub fn new_block<O: FlavorOptions>(&self, session_id: &str, options: O) -> NewBlock {
        self.new_block_flavor(session_id, O::FLAVOR, serde_json::to_value(&options).unwrap_or_default())
    }

    /// Starts creating a block from a flavor name and JSON options, such as a flavor from a block
    /// plugin discovered with [`Client::block_creators`]. Pass [`Value::Null`] when the flavor
    /// takes no options.
    ///
    /// ```no_run
    /// # async fn demo(client: rex::Client, session_id: &str) -> rex::Result<()> {
    /// use serde_json::json;
    /// let block = client
    ///     .new_block_flavor(session_id, "com.example.notes.pad", json!({"file": "todo.md"}))
    ///     .label("notes")
    ///     .create()
    ///     .await?;
    /// # Ok(()) }
    /// ```
    pub fn new_block_flavor(&self, session_id: &str, flavor: impl Into<String>, options: Value) -> NewBlock {
        NewBlock {
            client: self.clone(),
            params: api::session::NewBlock {
                session_id: session_id.to_owned(),
                flavor: flavor.into(),
                options,
                ..Default::default()
            },
        }
    }

    /// Lists the block creators and flavors the server can create, including those offered by
    /// block plugins, with their actions, default keys, capabilities, and availability.
    pub async fn block_creators(&self) -> Result<block_creator::list::Output> {
        self.call(block_creator::List {}).await
    }

    /// Restarts a block plugin by name, as `server.status` lists it in `plugins`.
    ///
    /// Works only over the server's local Unix socket; remote callers fail with status 403.
    pub async fn restart_plugin(&self, name: impl Into<String>) -> Result<()> {
        self.call(api::server::PluginRestart { name: name.into() }).await.map(|_| ())
    }

    /// Describes a block with `session.describe_block`.
    pub async fn block_info(&self, block: &BlockRef) -> Result<describe_block::Block> {
        let described = self
            .call(api::session::DescribeBlock {
                session_id: block.session_id.clone(),
                block_id: Some(block.block_id.clone()),
            })
            .await?;
        Ok(described.block)
    }

    /// Waits until a block is available: until the plugin that provides it has started, or has
    /// come back after a crash. Returns at once for a block that is available.
    ///
    /// The client must be attached to the block's session, so that it receives
    /// `block_availability_changed`. If the block closes while waiting, this returns the error
    /// that describing it then gives.
    pub async fn wait_until_available(&self, block: &BlockRef, timeout: Duration) -> Result<()> {
        // Listen before looking, so a change between the two isn't missed.
        let mut events = self.events();
        if self.block_info(block).await?.availability.is_none() {
            return Ok(());
        }
        let available = events
            .wait_for_timeout(timeout, |e| match &e.event {
                ServerEvent::Session(env) if env.session_id == block.session_id => match &env.event {
                    SessionEvent::BlockAvailabilityChanged(c) if c.block_id == block.block_id => {
                        c.availability.is_none().then_some(true)
                    }
                    SessionEvent::BlockClosed(c) if c.block_id == block.block_id => Some(false),
                    _ => None,
                },
                _ => None,
            })
            .await?;
        if !available {
            self.block_info(block).await?;
        }
        Ok(())
    }
}

impl describe_block::Block {
    /// Whether the block presents the terminal interface, so a client draws it from the terminal
    /// stream. A server older than the `ui` field never lists it; decide by the creator there.
    pub fn draws_as_terminal(&self) -> bool {
        self.ui.iter().any(|ui| ui == TERMINAL_UI)
    }

    /// Whether the block accepts dropped items of a kind, such as `file`, or a media type, such
    /// as `text/plain`.
    pub fn accepts_drop(&self, kind: &str) -> bool {
        self.drop.iter().any(|d| d == kind)
    }

    /// Whether items can be dragged out of the block.
    pub fn can_drag(&self) -> bool {
        self.drag == Some(true)
    }
}

impl block_creator::list::Creator {
    /// Whether this creator comes from a block plugin rather than being built into Rex.
    pub fn is_plugin(&self) -> bool {
        self.plugin.is_some()
    }

    /// Whether this creator can make blocks right now.
    pub fn is_available(&self) -> bool {
        self.availability.is_none()
    }
}

impl block_creator::list::Flavor {
    /// Whether blocks of this flavor present the terminal interface.
    pub fn draws_as_terminal(&self) -> bool {
        self.ui.iter().any(|ui| ui == TERMINAL_UI)
    }

    /// Whether blocks of this flavor accept dropped items of `kind`, such as `file` or
    /// `text/plain`.
    pub fn accepts_drop(&self, kind: &str) -> bool {
        self.drop.iter().any(|d| d == kind)
    }

    /// Whether items can be dragged out of blocks of this flavor.
    pub fn can_drag(&self) -> bool {
        self.drag == Some(true)
    }
}

impl Availability {
    /// Whether the block or creator is starting, so calls wait for it, rather than unavailable,
    /// so calls fail with `block_unavailable`. A state this crate doesn't know counts as
    /// unavailable.
    pub fn is_starting(&self) -> bool {
        self.state == "starting"
    }
}
