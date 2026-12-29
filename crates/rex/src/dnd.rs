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
//! target names takes one — including `data` items such as a `text/plain` paste via [`drop_text`].
//! A terminal unpacks a dropped file in its working directory and types the path, or pastes a
//! `text/plain` item (up to 2 MB) straight to its program. The live tests cover both paths.

use crate::api::fs as f;
use crate::client::{BlockRef, Client};
use crate::data::bytes::BytesStream;
use crate::error::{Error, Result};
use base64::Engine;

pub use crate::api::types::{Cell, DropItem, SendItem};

/// The largest `data` payload sent inline as base64 in a single drop call (64 KiB). Larger
/// payloads are omitted from `data` and streamed over `rex.data.bytes.v1` if the target asks for
/// them in `send`.
const MAX_INLINE_DATA: usize = 64 * 1024;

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

/// Drops plain text (`kind: "data"`, `mime: "text/plain"`) on a block, at a cell or with no
/// position (`None`, as for a paste).
///
/// Small text (up to 64 KiB) is sent inline as base64; larger text is sent as a single-entry tar
/// archive over `rex.data.bytes.v1` to the data ref the target returns. Terminals accept up to
/// 2 MB of `text/plain` this way and deliver it as one paste.
pub async fn drop_text(client: &Client, target: &BlockRef, at: Option<Cell>, text: &str) -> Result<()> {
    let bytes = text.as_bytes();
    let item = DropItem {
        kind: "data".into(),
        mime: Some("text/plain".into()),
        size: Some(bytes.len() as i64),
        data: (bytes.len() <= MAX_INLINE_DATA).then(|| base64::engine::general_purpose::STANDARD.encode(bytes)),
        ..Default::default()
    };
    let wanted = drop(client, target, at, vec![item]).await?;
    if !wanted.is_empty() {
        let tar = single_file_tar("paste.txt", bytes);
        for want in &wanted {
            send(client, target, &want.r#ref, &tar).await?;
        }
    }
    Ok(())
}

/// Sends a dropped item's content, as a tar archive holding the item, to a data ref the target
/// asked for in [`drop`]'s result.
pub async fn send(client: &Client, target: &BlockRef, to_ref: &str, tar: &[u8]) -> Result<()> {
    BytesStream::open(client, target, to_ref).await?.write_all_and_finish(tar).await
}

/// Packs one regular file into a POSIX USTAR tar archive.
pub(crate) fn single_file_tar(name: &str, content: &[u8]) -> Vec<u8> {
    let mut header = [0u8; 512];
    let name_bytes = name.as_bytes();
    let n = name_bytes.len().min(100);
    header[..n].copy_from_slice(&name_bytes[..n]);
    header[100..108].copy_from_slice(b"0000644\0");
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    let size = format!("{:011o}\0", content.len());
    header[124..136].copy_from_slice(size.as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[148..156].fill(b' ');
    header[156] = b'0';
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    let checksum: u32 = header.iter().map(|&b| b as u32).sum();
    let csum = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(csum.as_bytes());

    let pad = (512 - (content.len() % 512)) % 512;
    let mut tar = Vec::with_capacity(512 + content.len() + pad + 1024);
    tar.extend_from_slice(&header);
    tar.extend_from_slice(content);
    tar.resize(tar.len() + pad + 1024, 0);
    tar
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
