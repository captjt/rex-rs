//! A handle on one terminal block, for scripts and agents that drive terminals.

use crate::api::terminal as t;
use crate::client::{BlockRef, Client};
use crate::data::{TerminalChunk, TerminalStream};
use crate::error::{Error, Result};
use std::time::Duration;
use tokio::time::Instant;

/// How often to read the screen again when no output stream is available.
const POLL: Duration = Duration::from_millis(250);
/// After output arrives, how long to wait for more before reading the screen.
const SETTLE: Duration = Duration::from_millis(20);
/// The longest a burst of output can delay reading the screen.
const MAX_SETTLE: Duration = Duration::from_millis(250);
/// The largest reply to ask for at once; the server lowers anything above this.
const MAX_REPLY: i64 = 983_040;

/// One terminal block, with helpers to type into it, read it, and wait for it.
///
/// Waiting reads the screen with `terminal.format` and re-reads it whenever the terminal's output
/// stream shows something changed. If the client isn't attached to the session, so no stream can
/// be opened, it polls instead.
///
/// ```no_run
/// # async fn demo(client: rex::Client, block: rex::BlockRef) -> rex::Result<()> {
/// use std::time::Duration;
/// let term = rex::Terminal::new(client, block);
/// term.send_line("cargo test").await?;
/// let screen = term.wait_for_text("test result:", Duration::from_secs(120)).await?;
/// # Ok(()) }
/// ```
#[derive(Debug, Clone)]
pub struct Terminal {
    client: Client,
    block: BlockRef,
}

impl Terminal {
    /// A handle on a terminal block.
    pub fn new(client: Client, block: BlockRef) -> Self {
        Self { client, block }
    }

    /// The block this handle drives.
    pub fn block(&self) -> &BlockRef {
        &self.block
    }

    /// The client this handle uses.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Types text as if the user typed it, and returns the number of bytes queued. It can hold
    /// escape sequences for keys, such as `"\u{1b}[A"` for the up arrow.
    pub async fn write(&self, text: impl Into<String>) -> Result<u64> {
        let out = self.client.call_block(&self.block, t::Write { data: text.into() }).await?;
        Ok(u64::try_from(out.bytes_written).unwrap_or(0))
    }

    /// Types a line and presses Enter.
    pub async fn send_line(&self, line: impl AsRef<str>) -> Result<()> {
        self.write(format!("{}\n", line.as_ref())).await.map(|_| ())
    }

    /// Presses Ctrl-C.
    pub async fn interrupt(&self) -> Result<()> {
        self.write("\u{3}").await.map(|_| ())
    }

    /// The screen and scrollback as plain text, with trailing spaces trimmed and wrapped lines
    /// joined. Reads it in parts if it's larger than one reply.
    pub async fn text(&self) -> Result<String> {
        self.format(t::Format { trim: Some(true), unwrap: Some(true), ..Default::default() }).await
    }

    /// The screen and scrollback in any format `terminal.format` supports, read in full.
    pub async fn format(&self, mut params: t::Format) -> Result<String> {
        if params.max_bytes.is_none() {
            params.max_bytes = Some(MAX_REPLY);
        }
        let first = self.client.call_block(&self.block, params).await?;
        let Some(id) = first.id else { return Ok(first.content) };
        let mut content = first.content;
        loop {
            let part = self
                .client
                .call_block(
                    &self.block,
                    t::BlobRead { id: Some(id), offset: Some(content.len() as i64), max_bytes: Some(MAX_REPLY) },
                )
                .await?;
            content.push_str(&part.data);
            if part.eof || part.data.is_empty() {
                return Ok(content);
            }
        }
    }

    /// The last `n` lines of [`Terminal::text`], without trailing blank lines.
    pub async fn tail(&self, n: usize) -> Result<Vec<String>> {
        let text = self.text().await?;
        let lines: Vec<&str> = text.trim_end().lines().collect();
        Ok(lines[lines.len().saturating_sub(n)..].iter().map(|s| s.to_string()).collect())
    }

    /// The terminal's processes and how its program exited.
    pub async fn process(&self) -> Result<t::process::Output> {
        self.client.call_block(&self.block, t::Process {}).await
    }

    /// The working directory a program in the terminal last reported.
    pub async fn pwd(&self) -> Result<t::pwd::Output> {
        self.client.call_block(&self.block, t::Pwd {}).await
    }

    /// Clears the screen and scrollback.
    pub async fn clear(&self) -> Result<()> {
        self.client.call_block(&self.block, t::Clear {}).await.map(|_| ())
    }

    /// Requests a size in columns and rows.
    pub async fn resize(&self, columns: u64, rows: u64) -> Result<()> {
        self.client.call_block(&self.block, t::Resize { columns, rows, ..Default::default() }).await.map(|_| ())
    }

    /// Opens the terminal's output stream. The client must be attached to the session.
    pub async fn stream(&self) -> Result<TerminalStream> {
        TerminalStream::open(&self.client, &self.block).await
    }

    /// Waits until the screen text satisfies `done`, and returns that text.
    pub async fn wait_for(&self, timeout: Duration, mut done: impl FnMut(&str) -> bool) -> Result<String> {
        let deadline = Instant::now() + timeout;
        let mut signal = Signal::open(self).await;
        loop {
            let text = self.text().await?;
            if done(&text) {
                return Ok(text);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout(timeout));
            }
            signal.changed(deadline - now).await;
        }
    }

    /// Waits until the screen contains `needle`, and returns the screen text.
    pub async fn wait_for_text(&self, needle: &str, timeout: Duration) -> Result<String> {
        self.wait_for(timeout, |text| text.contains(needle)).await
    }

    /// Waits until some line of the screen, with surrounding spaces trimmed, equals `line`.
    ///
    /// Unlike [`Terminal::wait_for_text`], this doesn't match the command line that typed the text.
    pub async fn wait_for_line(&self, line: &str, timeout: Duration) -> Result<String> {
        let line = line.trim();
        self.wait_for(timeout, |text| text.lines().any(|l| l.trim() == line)).await
    }

    /// Waits until the terminal has printed nothing for `quiet`.
    ///
    /// Needs the output stream, so the client must be attached to the session.
    pub async fn wait_for_quiet(&self, quiet: Duration, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        let mut stream = self.stream().await?;
        // The stream opens with a snapshot of the screen, which counts as output at the start.
        let mut last_output = Instant::now();
        loop {
            let now = Instant::now();
            if now >= last_output + quiet {
                return Ok(());
            }
            if now >= deadline {
                return Err(Error::Timeout(timeout));
            }
            let wait = (last_output + quiet).min(deadline) - now;
            match tokio::time::timeout(wait, stream.next()).await {
                Err(_) => {}
                Ok(Ok(Some(TerminalChunk::Output(_)))) => last_output = Instant::now(),
                Ok(Ok(Some(_))) => {}
                Ok(Ok(None)) => return Ok(()),
                Ok(Err(e)) => return Err(e),
            }
        }
    }

    /// Waits for the terminal's program to exit, and returns its exit code.
    pub async fn wait_for_exit(&self, timeout: Duration) -> Result<i64> {
        let deadline = Instant::now() + timeout;
        // Open the stream first so an exit between the check and the wait isn't missed.
        let mut stream = self.stream().await.ok();
        loop {
            if let Some(exit) = self.process().await?.last_exit {
                return Ok(exit.exit_code);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Timeout(timeout));
            }
            let remaining = deadline - now;
            match stream.as_mut() {
                Some(s) => match tokio::time::timeout(remaining, s.next()).await {
                    Ok(Ok(Some(TerminalChunk::ChildExited { exit_code }))) => return Ok(exit_code),
                    Ok(Ok(Some(_))) => continue,
                    Ok(Ok(None)) | Ok(Err(_)) => stream = None,
                    Err(_) => return Err(Error::Timeout(timeout)),
                },
                None => tokio::time::sleep(POLL.min(remaining)).await,
            }
        }
    }
}

/// Tells a waiter when the terminal may have changed.
struct Signal {
    stream: Option<TerminalStream>,
}

impl Signal {
    async fn open(term: &Terminal) -> Self {
        Self { stream: term.stream().await.ok() }
    }

    /// Returns once output arrives (and settles) or after a poll interval, whichever is first.
    async fn changed(&mut self, max: Duration) {
        let Some(stream) = self.stream.as_mut() else {
            tokio::time::sleep(POLL.min(max)).await;
            return;
        };
        // Poll anyway now and then, in case a change shows on screen without new output.
        match tokio::time::timeout(max.min(Duration::from_secs(2)), stream.next()).await {
            Ok(Ok(Some(_))) => {
                // Let a burst of output land before reading the screen, but not forever: a
                // program that never stops printing must not stall the waiter.
                let until = Instant::now() + MAX_SETTLE;
                while Instant::now() < until {
                    match tokio::time::timeout(SETTLE, stream.next()).await {
                        Ok(Ok(Some(_))) => continue,
                        Ok(Ok(None)) | Ok(Err(_)) => {
                            self.stream = None;
                            break;
                        }
                        Err(_) => break,
                    }
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) => self.stream = None,
            Err(_) => {}
        }
    }
}
