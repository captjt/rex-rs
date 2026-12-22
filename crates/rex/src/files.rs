//! Copying files between this machine and the server's machine.
//!
//! - [`Terminal::download`] and [`Terminal::upload`] move one file through a terminal block, with
//!   relative paths resolved in the terminal's working directory.
//! - [`Fs`] moves files and directories as tar archives through a filesystem block
//!   (`com.superlogical.fs.fs`).

use crate::api::{self, fs as f, terminal as t};
use crate::client::{BlockRef, Client};
use crate::data::bytes::{BytesStream, new_ref};
use crate::error::Result;
use crate::layout::FlavorOptions;
use crate::terminal::Terminal;

/// A downloaded file.
#[derive(Debug, Clone, PartialEq)]
pub struct Download {
    /// What the server said about the file: its absolute path, name, size and version.
    pub info: t::download_begin::Output,
    /// The file's contents.
    pub data: Vec<u8>,
}

impl Terminal {
    /// Downloads one regular file from the terminal's machine. A relative path is relative to
    /// the working directory of the terminal's foreground process, and `~` is the home directory.
    pub async fn download(&self, path: &str) -> Result<Download> {
        let info = self
            .client()
            .call_block(
                self.block(),
                t::DownloadBegin { r#ref: new_ref("download"), path: path.to_owned(), if_none_match: None },
            )
            .await?;
        let ticket = info.ticket.clone().unwrap_or_default();
        let mut stream = BytesStream::open_with_ticket(self.client().endpoint(), &ticket).await?;
        let data = stream.read_to_end(None).await?;
        Ok(Download { info, data })
    }

    /// Uploads one file to the terminal's machine. Once it arrives, the terminal types its path
    /// as if the user had pasted it, as when a file is dropped on a terminal.
    pub async fn upload(&self, name: &str, data: &[u8]) -> Result<()> {
        let ticket = self
            .client()
            .call_block(
                self.block(),
                t::UploadBegin {
                    r#ref: new_ref("upload"),
                    name: name.to_owned(),
                    size: data.len() as i64,
                    batch: None,
                    index: None,
                    count: None,
                },
            )
            .await?
            .ticket;
        let mut stream = BytesStream::open_with_ticket(self.client().endpoint(), &ticket).await?;
        stream.write_all_and_finish(data).await
    }
}

/// A filesystem block, which copies files and directories as tar archives.
///
/// [`Fs::open`] creates a detached block for the copy; [`Fs::close`] removes it.
#[derive(Debug, Clone)]
pub struct Fs {
    client: Client,
    block: BlockRef,
}

/// What a tar upload will hold, which the server checks before it accepts the upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TarSummary {
    /// Top-level entries. At least 1.
    pub roots: u64,
    /// Files, directories and symbolic links in all, top-level entries included.
    pub entries: u64,
    /// Bytes of file content.
    pub size: u64,
}

impl Fs {
    /// Creates a filesystem block in a session the client is attached to. Relative paths resolve
    /// against `working_dir`, or the home directory without one.
    pub async fn open(client: &Client, session_id: &str, working_dir: Option<&str>) -> Result<Self> {
        let options = f::FsOptions { working_dir: working_dir.map(str::to_owned) };
        let created = client
            .call(api::session::NewBlock {
                session_id: session_id.to_owned(),
                flavor: f::FsOptions::FLAVOR.to_owned(),
                options: serde_json::to_value(options).unwrap_or_default(),
                label: Some("rex-rs files".into()),
                host: None,
                idempotency_key: None,
            })
            .await?;
        Ok(Self {
            client: client.clone(),
            block: BlockRef::new(
                session_id,
                created.block_id.ok_or_else(|| crate::Error::Incomplete {
                    method: "session.new_block".into(),
                    detail: "no block_id in the result".into(),
                })?,
            ),
        })
    }

    /// Uses an existing filesystem block.
    pub fn new(client: Client, block: BlockRef) -> Self {
        Self { client, block }
    }

    /// The block.
    pub fn block(&self) -> &BlockRef {
        &self.block
    }

    /// Downloads files and directories as a tar. Each path may be a pattern with `*`, `?` and
    /// `[...]`, and each match becomes one top-level entry. Directories need `recursive`.
    pub async fn download_tar(&self, paths: &[&str], recursive: bool) -> Result<(f::download_begin::Output, Vec<u8>)> {
        let info = self
            .client
            .call_block(
                &self.block,
                f::DownloadBegin {
                    r#ref: new_ref("download"),
                    paths: paths.iter().map(|p| p.to_string()).collect(),
                    recursive: Some(recursive),
                },
            )
            .await?;
        let mut stream = BytesStream::open_with_ticket(self.client.endpoint(), &info.ticket).await?;
        let tar = stream.read_to_end(None).await?;
        Ok((info, tar))
    }

    /// Uploads a tar. If `dest` is an existing directory, each top-level entry goes inside it;
    /// otherwise the tar must have one top-level entry, which takes that name. `None` is the
    /// working directory.
    pub async fn upload_tar(
        &self,
        dest: Option<&str>,
        tar: &[u8],
        summary: TarSummary,
    ) -> Result<f::upload_begin::Output> {
        let info = self
            .client
            .call_block(
                &self.block,
                f::UploadBegin {
                    r#ref: new_ref("upload"),
                    path: dest.map(str::to_owned),
                    roots: summary.roots as i64,
                    entries: summary.entries as i64,
                    size: summary.size as i64,
                },
            )
            .await?;
        let mut stream = BytesStream::open_with_ticket(self.client.endpoint(), &info.ticket).await?;
        stream.write_all_and_finish(tar).await?;
        Ok(info)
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
