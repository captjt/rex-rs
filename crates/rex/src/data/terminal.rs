//! The terminal stream (`rex.data.terminal.v1`).
//!
//! It starts with a snapshot of the terminal, then carries everything the program writes, with
//! Rex's own messages placed where they are safe to apply. Each Rex message is an APC escape
//! sequence, `ESC _ rex1;<nonce>;<json> ESC \`, marked with the connection's nonce so a program
//! can't forge one by printing it. [`TerminalStream`] separates them from the program's output.

use super::{DataStream, End, TERMINAL_SUBPROTOCOL};
use crate::client::{BlockRef, Client};
use crate::error::Result;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;

/// A piece of the terminal stream.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum TerminalChunk {
    /// Bytes for a terminal emulator: the starting snapshot, then the program's output.
    Output(Bytes),
    /// The terminal's size. One follows the snapshot, and another comes with each change.
    Resize(Resize),
    /// The terminal's default colors. Each replaces the one before it.
    Theme(Theme),
    /// The program exited. No more output follows, but the stream stays open.
    ChildExited {
        /// The exit code.
        exit_code: i64,
    },
    /// A Rex message of a type this crate doesn't know.
    Other(Value),
}

/// A terminal's size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Resize {
    /// Columns.
    pub cols: u32,
    /// Rows.
    pub rows: u32,
    /// A cell's width in pixels, or 0 when unknown.
    #[serde(default)]
    pub cell_width_px: u32,
    /// A cell's height in pixels, or 0 when unknown.
    #[serde(default)]
    pub cell_height_px: u32,
    /// The block's owner when the size was set.
    #[serde(default)]
    pub owner: Option<String>,
}

/// A terminal's default colors. A color left out is the built-in one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Theme {
    /// `RRGGBB` or `#RRGGBB`.
    #[serde(default)]
    pub foreground: Option<String>,
    /// `RRGGBB` or `#RRGGBB`.
    #[serde(default)]
    pub background: Option<String>,
    /// `RRGGBB` or `#RRGGBB`.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Changes to the 256-color palette, each `index=RRGGBB`.
    #[serde(default, deserialize_with = "crate::wire::null_as_default")]
    pub palette: Vec<String>,
    /// `light` or `dark`, or left out when the terminal decides from the background.
    #[serde(default)]
    pub scheme: Option<String>,
}

/// Splits Rex's messages out of terminal output, across chunk boundaries.
///
/// Only an APC that starts with this connection's exact `rex1;<nonce>;` prefix is taken; every
/// other byte, including a program's own APC sequences, passes through unchanged.
#[derive(Debug, Clone)]
pub struct ApcParser {
    prefix: Vec<u8>,
    carry: Vec<u8>,
    max_message: usize,
}

impl ApcParser {
    /// A parser for a connection with this nonce.
    pub fn new(nonce: u64) -> Self {
        Self { prefix: format!("\x1b_rex1;{nonce};").into_bytes(), carry: Vec::new(), max_message: 1 << 20 }
    }

    /// Feeds the next stream bytes, appending what they complete to `out`.
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<TerminalChunk>) {
        let data: Vec<u8> = if self.carry.is_empty() {
            input.to_vec()
        } else {
            [std::mem::take(&mut self.carry).as_slice(), input].concat()
        };
        let mut start = 0; // first byte not yet emitted
        let mut i = 0; // where to search for the next ESC
        while let Some(off) = memchr(0x1b, &data[i..]) {
            let p = i + off;
            let avail = data.len() - p;
            let n = avail.min(self.prefix.len());
            if data[p..p + n] != self.prefix[..n] {
                i = p + 1;
                continue;
            }
            if n < self.prefix.len() {
                // A possible message cut off at the end of the input; wait for more.
                push_output(out, &data[start..p]);
                self.carry = data[p..].to_vec();
                return;
            }
            let body = p + self.prefix.len();
            match find_st(&data[body..]) {
                Some(len) => {
                    push_output(out, &data[start..p]);
                    out.push(parse_message(&data[body..body + len]));
                    start = body + len + 2;
                    i = start;
                }
                None if avail > self.max_message => {
                    // Too long to be one of Rex's messages: treat it as output.
                    i = p + 1;
                }
                None => {
                    push_output(out, &data[start..p]);
                    self.carry = data[p..].to_vec();
                    return;
                }
            }
        }
        push_output(out, &data[start..]);
    }

    /// Bytes held back because they may begin a Rex message.
    pub fn pending(&self) -> &[u8] {
        &self.carry
    }
}

fn memchr(b: u8, hay: &[u8]) -> Option<usize> {
    hay.iter().position(|&x| x == b)
}

/// The offset of `ESC \` in `hay`.
fn find_st(hay: &[u8]) -> Option<usize> {
    hay.windows(2).position(|w| w == b"\x1b\\")
}

fn push_output(out: &mut Vec<TerminalChunk>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    if let Some(TerminalChunk::Output(prev)) = out.last_mut() {
        let mut joined = Vec::with_capacity(prev.len() + bytes.len());
        joined.extend_from_slice(prev);
        joined.extend_from_slice(bytes);
        *prev = Bytes::from(joined);
    } else {
        out.push(TerminalChunk::Output(Bytes::copy_from_slice(bytes)));
    }
}

fn parse_message(json: &[u8]) -> TerminalChunk {
    let v: Value = match serde_json::from_slice(json) {
        Ok(v) => v,
        Err(_) => return TerminalChunk::Other(Value::String(String::from_utf8_lossy(json).into_owned())),
    };
    let typed = match v["type"].as_str() {
        Some("resize") => serde_json::from_value(v.clone()).ok().map(TerminalChunk::Resize),
        Some("theme") => serde_json::from_value(v.clone()).ok().map(TerminalChunk::Theme),
        Some("child_exited") => v["exit_code"].as_i64().map(|exit_code| TerminalChunk::ChildExited { exit_code }),
        _ => None,
    };
    typed.unwrap_or(TerminalChunk::Other(v))
}

/// A terminal's stream, split into output and Rex's messages.
#[derive(Debug)]
pub struct TerminalStream {
    data: DataStream,
    parser: ApcParser,
    ready: VecDeque<TerminalChunk>,
}

impl TerminalStream {
    /// Opens a terminal block's stream. The client must be attached to its session with
    /// `session.attach`.
    pub async fn open(client: &Client, block: &BlockRef) -> Result<Self> {
        let data = DataStream::open(client, block, "terminal", TERMINAL_SUBPROTOCOL).await?;
        Ok(Self::new(data))
    }

    /// Wraps a data stream opened with the terminal subprotocol.
    pub fn new(data: DataStream) -> Self {
        let parser = ApcParser::new(data.nonce());
        Self { data, parser, ready: VecDeque::new() }
    }

    /// The next piece of the stream, or `None` once it has ended.
    pub async fn next(&mut self) -> Result<Option<TerminalChunk>> {
        loop {
            if let Some(c) = self.ready.pop_front() {
                return Ok(Some(c));
            }
            match self.data.next_chunk().await? {
                Some(bytes) => {
                    let mut out = Vec::new();
                    self.parser.feed(&bytes, &mut out);
                    self.ready.extend(out);
                }
                None => {
                    let rest = std::mem::take(&mut self.parser.carry);
                    if rest.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(TerminalChunk::Output(Bytes::from(rest))));
                }
            }
        }
    }

    /// Why the stream ended, once [`TerminalStream::next`] has returned `None`.
    pub fn end(&self) -> Option<&End> {
        self.data.end()
    }

    /// The underlying data stream.
    pub fn data(&self) -> &DataStream {
        &self.data
    }

    /// Ends the stream.
    pub async fn close(self) -> Result<()> {
        self.data.close().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn msg(nonce: u64, json: &str) -> Vec<u8> {
        format!("\x1b_rex1;{nonce};{json}\x1b\\").into_bytes()
    }

    fn run(nonce: u64, chunks: &[&[u8]]) -> Vec<TerminalChunk> {
        let mut p = ApcParser::new(nonce);
        let mut out = Vec::new();
        for c in chunks {
            p.feed(c, &mut out);
        }
        // Join adjacent outputs so results don't depend on where chunks were cut.
        let mut joined: Vec<TerminalChunk> = Vec::new();
        for c in out {
            match c {
                TerminalChunk::Output(b) => push_output(&mut joined, &b),
                other => joined.push(other),
            }
        }
        joined
    }

    #[test]
    fn splits_messages_from_output() {
        let mut input = b"hello ".to_vec();
        input.extend(msg(42, r#"{"type":"resize","cols":80,"rows":24,"owner":null}"#));
        input.extend(b"world");
        input.extend(msg(42, r#"{"type":"child_exited","exit_code":3}"#));
        let out = run(42, &[&input]);
        assert_eq!(out[0], TerminalChunk::Output(Bytes::from_static(b"hello ")));
        assert!(matches!(&out[1], TerminalChunk::Resize(r) if r.cols == 80 && r.rows == 24));
        assert_eq!(out[2], TerminalChunk::Output(Bytes::from_static(b"world")));
        assert_eq!(out[3], TerminalChunk::ChildExited { exit_code: 3 });
    }

    #[test]
    fn forged_messages_pass_through() {
        let forged = msg(7, r#"{"type":"child_exited","exit_code":0}"#);
        let out = run(42, &[&forged]);
        assert_eq!(out, vec![TerminalChunk::Output(Bytes::from(forged))]);
        // A different nonce that shares a prefix with the real one.
        let forged = msg(4, r#"{"type":"child_exited","exit_code":0}"#);
        assert_eq!(run(42, &[&forged]), vec![TerminalChunk::Output(Bytes::from(forged))]);
    }

    #[test]
    fn unknown_types_are_kept() {
        let out = run(1, &[&msg(1, r#"{"type":"future","x":1}"#)]);
        assert!(matches!(&out[0], TerminalChunk::Other(v) if v["x"] == 1));
    }

    proptest! {
        /// However the stream is cut into chunks, the result is the same.
        #[test]
        fn chunking_doesnt_matter(
            pieces in proptest::collection::vec(prop_oneof![
                proptest::collection::vec(any::<u8>(), 0..40).prop_map(|v| (v, false)),
                Just((msg(99, r#"{"type":"child_exited","exit_code":1}"#), true)),
                Just((msg(98, r#"{"type":"child_exited","exit_code":2}"#), false)),
                Just((b"\x1b_other\x1b\\".to_vec(), false)),
            ], 0..12),
            cuts in proptest::collection::vec(0usize..400, 0..10),
        ) {
            let input: Vec<u8> = pieces.iter().flat_map(|(b, _)| b.clone()).collect();
            let whole = run(99, &[&input]);
            let mut cuts: Vec<usize> = cuts.into_iter().map(|c| c.min(input.len())).collect();
            cuts.sort();
            let mut chunks = Vec::new();
            let mut last = 0;
            for c in cuts { chunks.push(&input[last..c]); last = c; }
            chunks.push(&input[last..]);
            prop_assert_eq!(run(99, &chunks), whole.clone());

            // Every genuine message is found, and nothing else is.
            let found = whole.iter().filter(|c| matches!(c, TerminalChunk::ChildExited { exit_code: 1 })).count();
            let real = pieces.iter().filter(|(_, real)| *real).count();
            // Random bytes could, very rarely, complete a genuine message; they can't remove one.
            prop_assert!(found >= real, "lost a genuine message");
            let forged = whole.iter().any(|c| matches!(c, TerminalChunk::ChildExited { exit_code: 2 }));
            prop_assert!(!forged, "decoded a message with the wrong nonce");
        }
    }
}
