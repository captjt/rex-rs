//! Opening files and directories in blocks that show them, such as file viewers.
//!
//! [`Client::open_items`] asks the server to open items in a new block beside another. The server finds
//! the type of the item to show first and tries the flavors that claim it, closest match first,
//! until a block accepts the items. [`Viewer`] drives a file viewer block
//! (`com.superlogical.viewer.file`): show other items in it, or read what it draws.

use crate::api::{self, types::Direction, viewer as v};
use crate::client::{BlockRef, Client};
use crate::data::TerminalStream;
use crate::error::{Error, Result};
use crate::method::BlockMethod;
use crate::terminal::Terminal;

/// A file or directory to open, named by its absolute path on the server's machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    kind: &'static str,
    path: String,
    name: Option<String>,
    mime: Option<String>,
    size: Option<u64>,
}

impl Item {
    /// A file.
    pub fn file(path: impl Into<String>) -> Self {
        Self { kind: "file", path: path.into(), name: None, mime: None, size: None }
    }

    /// A directory.
    pub fn directory(path: impl Into<String>) -> Self {
        Self { kind: "directory", path: path.into(), name: None, mime: None, size: None }
    }

    /// The name to find the type by, such as `report.csv`, when the path's last part has none.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// The media type you believe the item has. Only a hint: the server finds the type itself.
    pub fn mime(mut self, mime: impl Into<String>) -> Self {
        self.mime = Some(mime.into());
        self
    }

    /// The size in bytes.
    pub fn size(mut self, size: u64) -> Self {
        self.size = Some(size);
        self
    }

    fn size_i64(&self) -> Option<i64> {
        self.size.and_then(|s| i64::try_from(s).ok())
    }

    fn to_open_items(&self) -> api::session::open_items::Item {
        api::session::open_items::Item {
            kind: self.kind.into(),
            name: self.name.clone(),
            mime: self.mime.clone(),
            size: self.size_i64(),
            path: Some(self.path.clone()),
            host_id: None,
        }
    }

    fn to_viewer(&self) -> v::open::Item {
        v::open::Item {
            kind: self.kind.into(),
            name: self.name.clone(),
            mime: self.mime.clone(),
            size: self.size_i64(),
            path: Some(self.path.clone()),
        }
    }
}

/// Items to open, from [`Client::open_items`].
#[derive(Debug, Clone)]
#[must_use = "nothing opens until `send`"]
pub struct Open {
    client: Client,
    params: api::session::OpenItems,
}

impl Open {
    /// Which item to show first, counting from 0. Its type decides which block opens the items.
    pub fn index(mut self, index: usize) -> Self {
        self.params.index = Some(index as i64);
        self
    }

    /// The block whose pane is split to make room. It must be in a window. Defaults to the
    /// focused block in the active window.
    pub fn beside(mut self, block_id: impl Into<String>) -> Self {
        self.params.opener = Some(block_id.into());
        self
    }

    /// Opens the items with this flavor only, even if it doesn't claim their type.
    pub fn with(mut self, flavor: impl Into<String>) -> Self {
        self.params.with = Some(flavor.into());
        self
    }

    /// Puts the new block to the right (`Horizontal`) or below (`Vertical`). Defaults to
    /// dividing the longer side of the pane.
    pub fn direction(mut self, direction: Direction) -> Self {
        self.params.direction = Some(direction);
        self
    }

    /// Makes the call safe to retry.
    pub fn idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.params.idempotency_key = Some(key.into());
        self
    }

    /// Opens the items. This can take several seconds. The calling client owns the new block.
    pub async fn send(self) -> Result<Opened> {
        let session_id = self.params.session_id.clone();
        let out = self.client.call(self.params).await?;
        let block_id = out.block_id.ok_or_else(|| Error::Incomplete {
            method: "session.open_items".into(),
            detail: "no block_id in the result".into(),
        })?;
        Ok(Opened { block: BlockRef::new(session_id, block_id), flavor: out.flavor, mime: out.mime })
    }
}

/// The block that opened items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    /// The new block.
    pub block: BlockRef,
    /// Its flavor, such as `com.superlogical.viewer.file`.
    pub flavor: String,
    /// The media type the server found for the item shown first, such as `text/csv`, or
    /// `inode/directory` for a directory.
    pub mime: String,
}

impl Opened {
    /// Whether a file viewer opened the items, so [`Viewer`] can drive it.
    pub fn is_viewer(&self) -> bool {
        self.flavor == <v::FileOptions as crate::layout::FlavorOptions>::FLAVOR
    }
}

impl Client {
    /// Starts opening files or directories in a new block beside another, chosen by the type of
    /// the first item. The client must be attached to the session, which needs a window.
    ///
    /// ```no_run
    /// # async fn demo(client: rex::Client, session_id: &str) -> rex::Result<()> {
    /// use rex::open::Item;
    /// let opened = client.open_items(session_id, [Item::file("/var/log/system.log")]).send().await?;
    /// println!("{} opened it as {}", opened.flavor, opened.mime);
    /// # Ok(()) }
    /// ```
    pub fn open_items(&self, session_id: &str, items: impl IntoIterator<Item = Item>) -> Open {
        Open {
            client: self.clone(),
            params: api::session::OpenItems {
                session_id: session_id.to_owned(),
                items: items.into_iter().map(|i| i.to_open_items()).collect(),
                ..Default::default()
            },
        }
    }
}

/// A file viewer block (`com.superlogical.viewer.file`).
///
/// A viewer has a terminal interface: read what it shows and press its keys with
/// [`Viewer::terminal`], or draw it from [`Viewer::stream`].
#[derive(Debug, Clone)]
pub struct Viewer {
    client: Client,
    block: BlockRef,
}

impl Viewer {
    /// A handle on a viewer block.
    pub fn new(client: Client, block: BlockRef) -> Self {
        Self { client, block }
    }

    /// Opens items in a new viewer beside the focused block, whatever their type.
    pub async fn open(client: &Client, session_id: &str, items: impl IntoIterator<Item = Item>) -> Result<Self> {
        let flavor = <v::FileOptions as crate::layout::FlavorOptions>::FLAVOR;
        let opened = client.open_items(session_id, items).with(flavor).send().await?;
        Ok(Self::new(client.clone(), opened.block))
    }

    /// The block.
    pub fn block(&self) -> &BlockRef {
        &self.block
    }

    /// Shows other items in the viewer, starting with the one at `index`. Returns false if the
    /// viewer declined them, so another block should be tried.
    pub async fn show(&self, items: impl IntoIterator<Item = Item>, index: usize) -> Result<bool> {
        let items = items.into_iter().map(|i| i.to_viewer()).collect();
        let out = self.client.call_block(&self.block, v::Open { items, index: Some(index as i64) }).await?;
        Ok(out.declined != Some(true))
    }

    /// The viewer's terminal interface, to read its screen and press its keys.
    pub fn terminal(&self) -> Terminal {
        Terminal::with_creator(self.client.clone(), self.block.clone(), <v::Open as BlockMethod>::CREATOR)
    }

    /// Opens the stream the viewer draws to. The client must be attached to the session.
    pub async fn stream(&self) -> Result<TerminalStream> {
        TerminalStream::open(&self.client, &self.block).await
    }
}
