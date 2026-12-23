//! Drag and drop between blocks, as a person does with a mouse in Rex.app.
//!
//! A drag starts on a block whose flavor sets `drag`, such as a file browser: [`drag`] asks it
//! what is under a cell. A drop goes to a block whose flavor lists what it accepts in `drop`,
//! such as a terminal, a file browser or a viewer: [`Drag::drop_on`] hands it the items and sends
//! it the content it asks for. [`drop`] and [`send`] do the same for items from anywhere else.
//!
//! An item's path goes to the target only when both blocks run on the same machine (the same
//! `host_id`); otherwise the target asks for the content in `send`, naming a data ref for each
//! item it wants. The content moves over `rex.data.bytes.v1` as a tar archive holding the item,
//! which `llms.txt` doesn't spell out: a source item's `ref` serves that tar, and each ref the
//! target names takes one. A terminal unpacks it in its working directory and types the path, as
//! when a file is dropped on it from another machine. The live tests cover the whole relay.

use crate::api::fs as f;
use crate::client::{BlockRef, Client};
use crate::data::bytes::BytesStream;
use crate::error::{Error, Result};

pub use crate::api::types::{Cell, DropItem, SendItem};

/// What a block offers to drag from one cell, from [`drag`].
#[derive(Debug, Clone, PartialEq)]
pub struct Drag {
    source: BlockRef,
    host_id: Option<String>,
    items: Vec<DropItem>,
    copy: bool,
}

/// The result of a drop.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Dropped {
    /// How many items' content the target asked for and was sent.
    pub sent: usize,
}

/// Asks a block what can be dragged from the cell at `at`, counted from 0 at its top left. No
/// items means there is nothing to drag there.
///
/// The block draws only once something has opened its stream, so a block nobody shows has
/// nothing to drag.
pub async fn drag(client: &Client, source: &BlockRef, at: Cell) -> Result<Drag> {
    let info = client.block_info(source).await?;
    let method = format!("{}.drag", creator(&info.creator_name, "session.describe_block")?);
    let out: f::drag::Output = client.call_block_named(source, &method, &f::Drag { at: Some(at) }).await?;
    Ok(Drag { source: source.clone(), host_id: info.host_id, items: out.items, copy: false })
}

impl Drag {
    /// The items, as the source block describes them.
    pub fn items(&self) -> &[DropItem] {
        &self.items
    }

    /// Whether there is nothing to drag.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The block the items come from.
    pub fn source(&self) -> &BlockRef {
        &self.source
    }

    /// Sends the items' content even to a target on the source's machine, so the target gets
    /// its own copy instead of the path: a terminal unpacks the files in its working directory
    /// and types their relative paths.
    pub fn copy_content(mut self) -> Self {
        self.copy = true;
        self
    }

    /// Drops the items on a block, at a cell or, with `None`, with no position, as for a paste.
    /// Paths go along only when the target runs on the source's machine, unless
    /// [`Drag::copy_content`] was called; otherwise each item the target asks for is copied from
    /// the source to it.
    ///
    /// Fails with [`ErrorCode::Refused`](crate::ErrorCode) if the target declines the items.
    pub async fn drop_on(&self, client: &Client, target: &BlockRef, at: Option<Cell>) -> Result<Dropped> {
        let info = client.block_info(target).await?;
        let send_paths = !self.copy && info.host_id.is_some() && info.host_id == self.host_id;
        let items = self
            .items
            .iter()
            .map(|i| DropItem { path: if send_paths { i.path.clone() } else { None }, ..i.clone() })
            .collect();
        let method = format!("{}.drop", creator(&info.creator_name, "session.describe_block")?);
        let wanted = call_drop(client, target, &method, at, items).await?;
        for want in &wanted {
            let from = usize::try_from(want.item)
                .ok()
                .and_then(|i| self.items.get(i))
                .and_then(|i| i.r#ref.as_deref())
                .ok_or_else(|| Error::Incomplete {
                    method: method.clone(),
                    detail: format!("the target asked for item {}, which the source has no content for", want.item),
                })?;
            copy(client, &self.source, from, target, &want.r#ref).await?;
        }
        Ok(Dropped { sent: wanted.len() })
    }
}

/// Drops items on a block, and returns the items whose content it wants, each with the data ref
/// to [`send`] it to. Give an item's `path` only if the target runs on the machine that holds
/// it; `ref` is never sent.
pub async fn drop(client: &Client, target: &BlockRef, at: Option<Cell>, items: Vec<DropItem>) -> Result<Vec<SendItem>> {
    let info = client.block_info(target).await?;
    let method = format!("{}.drop", creator(&info.creator_name, "session.describe_block")?);
    call_drop(client, target, &method, at, items).await
}

/// Sends a dropped item's content, as a tar archive holding the item, to a data ref the target
/// asked for in [`drop`]'s result.
pub async fn send(client: &Client, target: &BlockRef, to_ref: &str, tar: &[u8]) -> Result<()> {
    BytesStream::open(client, target, to_ref).await?.write_all_and_finish(tar).await
}

async fn call_drop(
    client: &Client,
    target: &BlockRef,
    method: &str,
    at: Option<Cell>,
    items: Vec<DropItem>,
) -> Result<Vec<SendItem>> {
    let items = items.into_iter().map(|i| DropItem { r#ref: None, ..i }).collect();
    let out: f::drop::Output = client.call_block_named(target, method, &f::Drop { at, items }).await?;
    Ok(out.send)
}

/// Streams one item's tar from a source block's drag ref to a target block's drop ref.
async fn copy(client: &Client, source: &BlockRef, from_ref: &str, target: &BlockRef, to_ref: &str) -> Result<()> {
    let (mut from, _) = BytesStream::open(client, source, from_ref).await?.split();
    let (mut to_reader, mut to) = BytesStream::open(client, target, to_ref).await?.split();
    while let Some(chunk) = from.recv().await? {
        to.send(&chunk).await?;
    }
    from.wait_closed().await?;
    to.finish().await?;
    // The target may half-close before the server completes its stream.
    while to_reader.recv().await?.is_some() {}
    to_reader.wait_closed().await
}

fn creator<'a>(name: &'a Option<String>, method: &str) -> Result<&'a str> {
    name.as_deref()
        .ok_or_else(|| Error::Incomplete { method: method.into(), detail: "the block has no creator_name".into() })
}
