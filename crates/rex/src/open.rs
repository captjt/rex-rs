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
///
/// Its UI actions (such as [`Viewer::show_view`], [`Viewer::scroll`], [`Viewer::select`], and
/// [`Viewer::shortcuts`]) run only once something has opened [`Viewer::stream`] or Rex.app shows
/// the block; until then they fail with [`ErrorCode::Conflict`](crate::ErrorCode). Actions that
/// load a file or switch views return before loading finishes; wait for the screen with
/// [`Viewer::terminal`].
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

    /// Shows the file in a named view, such as `image`, `table`, `json`, `archive`, `folder`,
    /// `text`, `hex`, or `info`. Returns before the view finishes loading.
    pub async fn show_view(&self, view: impl Into<String>) -> Result<()> {
        self.act(v::ShowView { view: view.into() }).await
    }

    /// Shows the file in the next view that can show it, wrapping around.
    pub async fn next_view(&self) -> Result<()> {
        self.act(v::NextView {}).await
    }

    /// Shows the file in the previous view that can show it, wrapping around.
    pub async fn previous_view(&self) -> Result<()> {
        self.act(v::PreviousView {}).await
    }

    /// Switches between the hex view and the view shown before it.
    pub async fn toggle_hex(&self) -> Result<()> {
        self.act(v::ToggleHex {}).await
    }

    /// Uses the first row of a table as the header, or as data.
    pub async fn toggle_header(&self) -> Result<()> {
        self.act(v::ToggleHeader {}).await
    }

    /// Shows or hides the file details pane beside the main view.
    pub async fn toggle_inspector(&self) -> Result<()> {
        self.act(v::ToggleInspector {}).await
    }

    /// Shows or hides line numbers in the current view.
    pub async fn toggle_line_numbers(&self) -> Result<()> {
        self.act(v::ToggleLineNumbers {}).await
    }

    /// Shows or hides the file list beside the main view.
    pub async fn toggle_navigator(&self) -> Result<()> {
        self.act(v::ToggleNavigator {}).await
    }

    /// Turns line wrapping on or off in the current view.
    pub async fn toggle_wrap(&self) -> Result<()> {
        self.act(v::ToggleWrap {}).await
    }

    /// Scrolls the current view.
    pub async fn scroll(&self, to: Scroll) -> Result<()> {
        match to {
            Scroll::Up => self.act(v::ScrollUp {}).await,
            Scroll::Down => self.act(v::ScrollDown {}).await,
            Scroll::Left => self.act(v::ScrollLeft {}).await,
            Scroll::Right => self.act(v::ScrollRight {}).await,
            Scroll::HalfPageUp => self.act(v::HalfPageUp {}).await,
            Scroll::HalfPageDown => self.act(v::HalfPageDown {}).await,
            Scroll::PageUp => self.act(v::PageUp {}).await,
            Scroll::PageDown => self.act(v::PageDown {}).await,
            Scroll::Top => self.act(v::ScrollToTop {}).await,
            Scroll::Bottom => self.act(v::ScrollToBottom {}).await,
        }
    }

    /// Moves to another file in the viewer's list (items opened together, or the contents of an
    /// archive or folder).
    pub async fn select(&self, to: Select) -> Result<()> {
        match to {
            Select::First => self.act(v::SelectFirst {}).await,
            Select::Last => self.act(v::SelectLast {}).await,
            Select::Next => self.act(v::SelectNext {}).await,
            Select::Previous => self.act(v::SelectPrevious {}).await,
        }
    }

    /// Opens the archive or folder currently shown and shows one of the files inside it.
    pub async fn open_entry(&self) -> Result<()> {
        self.act(v::OpenEntry {}).await
    }

    /// Returns from a file to the archive or folder it came from.
    pub async fn go_parent(&self) -> Result<()> {
        self.act(v::GoParent {}).await
    }

    /// Shows only names in the viewer's list containing `text`, ignoring case, until
    /// [`Viewer::clear_filter`] or a new list is loaded.
    pub async fn filter(&self, text: impl Into<String>) -> Result<()> {
        self.act(v::Filter { text: text.into() }).await
    }

    /// Removes the list filter and shows every item again.
    pub async fn clear_filter(&self) -> Result<()> {
        self.act(v::ClearFilter {}).await
    }

    /// Reads the current file again, re-detecting its type while keeping scroll position.
    pub async fn reload(&self) -> Result<()> {
        self.act(v::Reload {}).await
    }

    /// What a person can do in the viewer now, and the keys for it.
    pub async fn shortcuts(&self) -> Result<Vec<v::shortcuts::Action>> {
        Ok(self.client.call_block(&self.block, v::Shortcuts {}).await?.actions)
    }

    async fn act<M: BlockMethod>(&self, args: M) -> Result<()> {
        self.client.call_block(&self.block, args).await.map(|_| ())
    }

    /// The viewer's terminal interface, to read its screen and press its keys.
    pub fn terminal(&self) -> Terminal {
        Terminal::with_creator(self.client.clone(), self.block.clone(), <v::Open as BlockMethod>::CREATOR)
    }

    /// Opens the stream the viewer draws to. The client must be attached to the session.
    pub async fn stream(&self) -> Result<TerminalStream> {
        TerminalStream::open(&self.client, &self.block).await
    }

    /// Closes the block.
    pub async fn close(self) -> Result<()> {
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

/// Where [`Viewer::scroll`] moves the view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scroll {
    /// Up one row.
    Up,
    /// Down one row.
    Down,
    /// Half the pane's width to the left.
    Left,
    /// Half the pane's width to the right.
    Right,
    /// Up half a page.
    HalfPageUp,
    /// Down half a page.
    HalfPageDown,
    /// Up one page.
    PageUp,
    /// Down one page.
    PageDown,
    /// To the start of the file.
    Top,
    /// To the end of the file.
    Bottom,
}

/// Where [`Viewer::select`] moves in the viewer's file list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Select {
    /// To the first file.
    First,
    /// To the last file.
    Last,
    /// To the next file.
    Next,
    /// To the previous file.
    Previous,
}
