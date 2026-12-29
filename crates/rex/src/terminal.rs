//! A handle on one block with a terminal interface, for scripts and agents that drive terminals.

use crate::api::terminal as t;
use crate::client::{BlockRef, Client};
use crate::data::{TerminalChunk, TerminalStream};
use crate::error::{Error, ErrorCode, Result};
use crate::method::BlockMethod;
use std::sync::{Arc, OnceLock};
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

/// The creator of terminal blocks, which every method in [`crate::api::terminal`] is named after.
const TERMINAL: &str = <t::Format as BlockMethod>::CREATOR;

/// One block with a terminal interface, with helpers to type into it, read it, and wait for it.
///
/// Besides terminals, this drives any block that [draws as a
/// terminal](crate::api::session::describe_block::Block::draws_as_terminal), such as a file
/// browser, a file viewer, or a block from a plugin. Those serve the same methods under their own
/// creator's name, such as `com.superlogical.fs.format`, and refuse the terminal's. The first call
/// they refuse looks up the block's creator, and every later call uses it.
/// [`Terminal::with_creator`] skips the lookup. A block that isn't a terminal may not serve every
/// method.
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
    /// The block's creator, once it's known not to be a terminal's. Clones share it.
    creator: Arc<OnceLock<String>>,
}

impl Terminal {
    /// A handle on a terminal, or on another block with a terminal interface.
    pub fn new(client: Client, block: BlockRef) -> Self {
        Self { client, block, creator: Arc::default() }
    }

    /// A handle on a block with a terminal interface whose creator is known, such as
    /// `com.superlogical.fs`.
    pub fn with_creator(client: Client, block: BlockRef, creator: impl Into<String>) -> Self {
        Self { client, block, creator: Arc::new(OnceLock::from(creator.into())) }
    }

    /// The block this handle drives.
    pub fn block(&self) -> &BlockRef {
        &self.block
    }

    /// The client this handle uses.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Calls a method from [`crate::api::terminal`] on the block, under the name the block's
    /// creator gives it. Use it for the methods this type has no helper for, such as
    /// [`Size`](crate::api::terminal::Size). Another creator's method is called by its own name.
    pub async fn call<M: BlockMethod>(&self, args: M) -> Result<M::Output> {
        if M::CREATOR != TERMINAL {
            return self.client.call_block(&self.block, args).await;
        }
        if let Some(creator) = self.creator.get() {
            return self.call_as(creator, &args).await;
        }
        // The server refuses the terminal's name on another creator's block with a conflict, before
        // the call does anything, so it's safe to repeat under the right name.
        let refused = match self.client.call_block_named(&self.block, M::NAME, &args).await {
            Err(e) if e.code() == Some(&ErrorCode::Conflict) => e,
            result => return result,
        };
        // Calls conflict for other reasons too, such as a session that isn't attached. Those keep
        // their own error.
        let Ok(info) = self.client.block_info(&self.block).await else { return Err(refused) };
        let terminal_ui = info.draws_as_terminal();
        match info.creator_name {
            Some(creator) if creator != TERMINAL && terminal_ui => {
                self.call_as(self.creator.get_or_init(|| creator), &args).await
            }
            _ => Err(refused),
        }
    }

    async fn call_as<M: BlockMethod>(&self, creator: &str, args: &M) -> Result<M::Output> {
        self.client.call_block_named(&self.block, &format!("{creator}.{}", M::SHORT_NAME), args).await
    }

    /// Types text as if the user typed it, and returns the number of bytes queued. It can hold
    /// escape sequences for keys, such as `"\u{1b}[A"` for the up arrow.
    pub async fn write(&self, text: impl Into<String>) -> Result<u64> {
        let out = self.call(t::Write { data: text.into() }).await?;
        Ok(u64::try_from(out.bytes_written).unwrap_or(0))
    }

    /// Sends text, pastes, and key presses in one write, so no other input can land between them,
    /// and returns the number of bytes queued. If the server doesn't know a kind of part, nothing
    /// is sent.
    ///
    /// ```no_run
    /// # async fn demo(term: rex::Terminal) -> rex::Result<()> {
    /// use rex::InputPart;
    /// term.input([InputPart::key("ctrl+u"), InputPart::text("make"), InputPart::key("enter")]).await?;
    /// # Ok(()) }
    /// ```
    pub async fn input(&self, parts: impl IntoIterator<Item = InputPart>) -> Result<u64> {
        let parts = parts.into_iter().map(InputPart::into_wire).collect();
        let out = self.call(t::Input { parts }).await?;
        Ok(u64::try_from(out.bytes_written).unwrap_or(0))
    }

    /// Types a line and presses Enter, in one write.
    pub async fn send_line(&self, line: impl AsRef<str>) -> Result<()> {
        self.input([InputPart::text(line.as_ref()), InputPart::key("enter")]).await.map(|_| ())
    }

    /// Pastes text. If the program has turned on bracketed paste, it receives the text as one
    /// paste; otherwise each newline becomes a carriage return.
    ///
    /// Text that fits in one control message goes through `terminal.input`. Larger pastes (up to
    /// 2 MB on a terminal) fall back to dropping a `text/plain` item over `rex.data.bytes.v1`, so
    /// the program still receives the paste all at once.
    pub async fn paste(&self, text: impl Into<String>) -> Result<()> {
        let text = text.into();
        match self.input([InputPart::paste(text.clone())]).await {
            Ok(_) => Ok(()),
            Err(Error::RequestTooLarge { .. }) => {
                let bytes = text.as_bytes();
                let item = crate::api::types::DropItem {
                    kind: "data".into(),
                    mime: Some("text/plain".into()),
                    size: Some(bytes.len() as i64),
                    ..Default::default()
                };
                let out = self.call(t::Drop { at: None, items: vec![item] }).await?;
                if !out.send.is_empty() {
                    let tar = crate::dnd::single_file_tar("paste.txt", bytes);
                    for want in &out.send {
                        crate::dnd::send(&self.client, &self.block, &want.r#ref, &tar).await?;
                    }
                }
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// Pastes text and presses Enter in one write, which submits it whether or not the program
    /// has turned on bracketed paste. Use it to give multi-line text to a program that reads it as
    /// one entry, such as a prompt for a coding agent.
    pub async fn submit(&self, text: impl Into<String>) -> Result<()> {
        self.input([InputPart::paste(text), InputPart::key("enter")]).await.map(|_| ())
    }

    /// Presses a key, written as in a key binding, such as `enter`, `up`, or `ctrl+c`. The key
    /// is encoded for the program's keyboard modes.
    pub async fn press(&self, key: impl Into<String>) -> Result<()> {
        self.input([InputPart::key(key)]).await.map(|_| ())
    }

    /// Presses Ctrl-C.
    pub async fn interrupt(&self) -> Result<()> {
        self.press("ctrl+c").await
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
        let first = self.call(params).await?;
        let Some(id) = first.id else { return Ok(first.content) };
        let mut content = first.content;
        loop {
            let part = self
                .call(t::BlobRead { id: Some(id), offset: Some(content.len() as i64), max_bytes: Some(MAX_REPLY) })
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
        self.call(t::Process {}).await
    }

    /// The working directory a program in the terminal last reported.
    pub async fn pwd(&self) -> Result<t::pwd::Output> {
        self.call(t::Pwd {}).await
    }

    /// Clears the screen and scrollback.
    pub async fn clear(&self) -> Result<()> {
        self.call(t::Clear {}).await.map(|_| ())
    }

    /// Requests a size in columns and rows.
    pub async fn resize(&self, columns: u64, rows: u64) -> Result<()> {
        self.call(t::Resize { columns, rows, ..Default::default() }).await.map(|_| ())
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

/// One part of [`Terminal::input`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputPart {
    /// Text sent exactly as given, as [`Terminal::write`] sends it. It may hold escape sequences.
    Text(String),
    /// Text sent as a paste: wrapped in paste markers if the program has turned on bracketed
    /// paste, and otherwise with each newline turned into a carriage return. Control characters
    /// that could act as commands are replaced with spaces.
    Paste(String),
    /// A key pressed and released, written as in a key binding, such as `enter` or `ctrl+c`. It is
    /// encoded for the program's keyboard modes and doesn't trigger key bindings.
    Key(String),
}

impl InputPart {
    /// Text sent exactly as given.
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    /// Text sent as a paste.
    pub fn paste(text: impl Into<String>) -> Self {
        Self::Paste(text.into())
    }

    /// A key press, such as `enter` or `ctrl+c`.
    pub fn key(key: impl Into<String>) -> Self {
        Self::Key(key.into())
    }

    fn into_wire(self) -> t::input::Part {
        match self {
            Self::Text(text) => t::input::Part { text: Some(text), ..Default::default() },
            Self::Paste(paste) => t::input::Part { paste: Some(paste), ..Default::default() },
            Self::Key(key) => t::input::Part { key: Some(key), ..Default::default() },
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
