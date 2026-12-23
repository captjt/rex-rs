//! Data connections and terminal helpers, against the in-process mock server.

mod common;

use rex::data::{
    BYTES_SUBPROTOCOL, BytesStream, DataError, DataStream, End, RejectReason, TERMINAL_SUBPROTOCOL, TerminalChunk,
    TerminalStream,
};
use rex::testing::MockServer;
use rex::{BlockRef, Error, InputPart, Terminal};
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const T: Duration = Duration::from_secs(5);

async fn read_n(stream: &mut DataStream, n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < n {
        let chunk = tokio::time::timeout(T, stream.next_chunk()).await.unwrap().unwrap().expect("stream ended early");
        out.extend_from_slice(&chunk);
    }
    out
}

#[tokio::test]
async fn a_stream_resumes_without_losing_or_repeating_bytes() {
    let server = MockServer::start().await;
    let (ticket, mock) = server.data_stream(TERMINAL_SUBPROTOCOL);
    mock.push(b"0123456789");
    let mut stream = DataStream::open_with_ticket(server.endpoint(), &ticket, TERMINAL_SUBPROTOCOL).await.unwrap();
    assert_eq!(read_n(&mut stream, 10).await, b"0123456789");

    // The connection drops; meanwhile the block keeps writing.
    mock.drop_connection();
    mock.push(b"abc");
    mock.push(b"def");
    assert_eq!(read_n(&mut stream, 6).await, b"abcdef");
    assert_eq!(stream.resumes(), 1);
    assert_eq!(stream.received(), 16);

    mock.end(4000, "block closed");
    assert!(tokio::time::timeout(T, stream.next_chunk()).await.unwrap().unwrap().is_none());
    assert_eq!(stream.end(), Some(&End::BlockClosed));
}

#[tokio::test]
async fn a_used_ticket_is_rejected() {
    let server = MockServer::start().await;
    let (ticket, _mock) = server.data_stream(TERMINAL_SUBPROTOCOL);
    let _first = DataStream::open_with_ticket(server.endpoint(), &ticket, TERMINAL_SUBPROTOCOL).await.unwrap();
    let err = DataStream::open_with_ticket(server.endpoint(), &ticket, TERMINAL_SUBPROTOCOL).await.unwrap_err();
    assert!(matches!(err, Error::Data(DataError::Rejected(RejectReason::InvalidTicket))), "{err:?}");
}

#[tokio::test]
async fn the_wrong_subprotocol_is_rejected() {
    let server = MockServer::start().await;
    let (ticket, _mock) = server.data_stream(rex::data::BYTES_SUBPROTOCOL);
    let err = DataStream::open_with_ticket(server.endpoint(), &ticket, TERMINAL_SUBPROTOCOL).await.unwrap_err();
    assert!(matches!(err, Error::Data(DataError::Rejected(RejectReason::WrongSubprotocol))), "{err:?}");
}

#[tokio::test]
async fn terminal_streams_separate_rex_messages_from_output() {
    let server = MockServer::start().await;
    let mut streams = server.serve_terminal_streams();
    let client = server.client().await.unwrap();
    let block = BlockRef::new("session:1", "block:1");

    let mut term = TerminalStream::open(&client, &block).await.unwrap();
    let mock = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    mock.push("snapshot");
    mock.push_rex_message(json!({"type": "resize", "cols": 100, "rows": 30, "owner": null}));
    // A program printing something that looks like Rex's message, without the nonce.
    mock.push("\x1b_rex1;1;{\"type\":\"child_exited\",\"exit_code\":9}\x1b\\");
    mock.push_rex_message(json!({"type": "child_exited", "exit_code": 0}));

    let mut got = Vec::new();
    while got.len() < 4 {
        got.push(tokio::time::timeout(T, term.next()).await.unwrap().unwrap().unwrap());
    }
    assert_eq!(got[0], TerminalChunk::Output("snapshot".into()));
    assert!(matches!(&got[1], TerminalChunk::Resize(r) if r.cols == 100));
    assert!(matches!(&got[2], TerminalChunk::Output(b) if b.starts_with(b"\x1b_rex1;1;")));
    assert_eq!(got[3], TerminalChunk::ChildExited { exit_code: 0 });
    common::assert_requests_valid(&server);
}

/// A fake terminal: `write` and `input` append to its screen, `format` reads it. Enter echoes as a
/// newline.
fn fake_terminal(server: &MockServer) -> Arc<Mutex<String>> {
    let screen = Arc::new(Mutex::new(String::from("$ ")));
    let s = screen.clone();
    server.on("com.superlogical.terminal.write", move |p| {
        let data = p["args"]["data"].as_str().unwrap().to_owned();
        let mut screen = s.lock().unwrap();
        screen.push_str(&data);
        Ok(json!({"bytes_written": data.len()}))
    });
    let s = screen.clone();
    server.on("com.superlogical.terminal.input", move |p| {
        let mut screen = s.lock().unwrap();
        let before = screen.len();
        for part in p["args"]["parts"].as_array().unwrap() {
            match (part["text"].as_str(), part["paste"].as_str(), part["key"].as_str()) {
                (Some(text), None, None) | (None, Some(text), None) => screen.push_str(text),
                (None, None, Some("enter")) => screen.push('\n'),
                _ => panic!("unexpected input part {part}"),
            }
        }
        Ok(json!({"bytes_written": screen.len() - before}))
    });
    let s = screen.clone();
    server.on("com.superlogical.terminal.format", move |_| Ok(json!({"content": s.lock().unwrap().clone()})));
    screen
}

#[tokio::test]
async fn wait_for_line_ignores_the_typed_command() {
    let server = MockServer::start().await;
    let mut streams = server.serve_terminal_streams();
    let screen = fake_terminal(&server);
    let client = server.client().await.unwrap();
    let term = Terminal::new(client, BlockRef::new("session:1", "block:1"));

    term.send_line("echo done").await.unwrap();
    let waiter = tokio::spawn({
        let term = term.clone();
        async move { term.wait_for_line("done", T).await }
    });
    // The waiter opens the terminal's stream to learn when the screen changes.
    let mock = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished(), "matched the command line itself");
    screen.lock().unwrap().push_str("done\n$ ");
    mock.push("done\r\n");
    let text = tokio::time::timeout(T, waiter).await.unwrap().unwrap().unwrap();
    assert!(text.ends_with("done\n$ "));
    common::assert_requests_valid(&server);
}

#[tokio::test]
async fn input_helpers_send_their_parts_in_one_call() {
    let server = MockServer::start().await;
    let parts = Arc::new(Mutex::new(Vec::new()));
    let seen = parts.clone();
    server.on("com.superlogical.terminal.input", move |p| {
        seen.lock().unwrap().push(p["args"]["parts"].clone());
        Ok(json!({"bytes_written": 1}))
    });
    let client = server.client().await.unwrap();
    let term = Terminal::new(client, BlockRef::new("session:1", "block:1"));

    term.send_line("ls").await.unwrap();
    term.submit("fix the\ntests").await.unwrap();
    term.paste("a\nb").await.unwrap();
    term.interrupt().await.unwrap();
    let written = term.input([InputPart::key("ctrl+u"), InputPart::text("make")]).await.unwrap();
    assert_eq!(written, 1);

    assert_eq!(
        *parts.lock().unwrap(),
        vec![
            json!([{"text": "ls"}, {"key": "enter"}]),
            json!([{"paste": "fix the\ntests"}, {"key": "enter"}]),
            json!([{"paste": "a\nb"}]),
            json!([{"key": "ctrl+c"}]),
            json!([{"key": "ctrl+u"}, {"text": "make"}]),
        ]
    );
    common::assert_requests_valid(&server);
}

#[tokio::test]
async fn waits_fall_back_to_polling_without_a_stream() {
    let server = MockServer::start().await;
    // No data.connect handler: the stream can't open, so the wait polls.
    let screen = fake_terminal(&server);
    let client = server.client().await.unwrap();
    let term = Terminal::new(client, BlockRef::new("s", "b"));
    let s = screen.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        s.lock().unwrap().push_str("ready");
    });
    term.wait_for_text("ready", T).await.unwrap();
    let err = term.wait_for_text("never", Duration::from_millis(300)).await.unwrap_err();
    assert!(matches!(err, Error::Timeout(_)));
}

#[tokio::test]
async fn long_output_is_read_in_parts() {
    let server = MockServer::start().await;
    let full: String = (0..5000).map(|i| format!("line {i}\n")).collect();
    let first = full[..1000].to_owned();
    server.reply(
        "com.superlogical.terminal.format",
        json!({"content": first, "id": 7, "total": full.len(), "eof": false}),
    );
    let rest = full.clone();
    server.on("com.superlogical.terminal.blob_read", move |p| {
        assert_eq!(p["args"]["id"], 7);
        let offset = p["args"]["offset"].as_u64().unwrap() as usize;
        let end = (offset + 20_000).min(rest.len());
        Ok(json!({"id": 7, "data": rest[offset..end], "total": rest.len(), "eof": end == rest.len()}))
    });
    let client = server.client().await.unwrap();
    let term = Terminal::new(client, BlockRef::new("s", "b"));
    assert_eq!(term.text().await.unwrap(), full);
    common::assert_requests_valid(&server);
}

#[tokio::test]
async fn wait_for_exit_uses_the_stream() {
    let server = MockServer::start().await;
    let mut streams = server.serve_terminal_streams();
    server.reply("com.superlogical.terminal.process", json!({"last_exit": null}));
    let client = server.client().await.unwrap();
    let term = Terminal::new(client, BlockRef::new("s", "b"));
    let waiter = tokio::spawn({
        let term = term.clone();
        async move { term.wait_for_exit(T).await }
    });
    let mock = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    mock.wait_connected().await;
    mock.push_rex_message(json!({"type": "child_exited", "exit_code": 42}));
    assert_eq!(tokio::time::timeout(T, waiter).await.unwrap().unwrap().unwrap(), 42);
}

#[tokio::test]
async fn wait_for_quiet_waits_out_a_burst() {
    let server = MockServer::start().await;
    let mut streams = server.serve_terminal_streams();
    let client = server.client().await.unwrap();
    let term = Terminal::new(client, BlockRef::new("s", "b"));
    let started = std::time::Instant::now();
    let waiter = tokio::spawn({
        let term = term.clone();
        async move { term.wait_for_quiet(Duration::from_millis(200), T).await }
    });
    let mock = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    mock.wait_connected().await;
    for _ in 0..5 {
        mock.push("tick\n");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::timeout(T, waiter).await.unwrap().unwrap().unwrap();
    assert!(started.elapsed() >= Duration::from_millis(600), "returned during the burst");
}

#[tokio::test]
async fn a_download_reads_until_the_half_close_and_completion() {
    let server = MockServer::start().await;
    let (ticket, mock) = server.data_stream(BYTES_SUBPROTOCOL);
    let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    mock.push(&big);
    mock.finish();
    mock.end(1000, "");
    let mut stream = BytesStream::open_with_ticket(&server.endpoint(), &ticket).await.unwrap();
    assert_eq!(tokio::time::timeout(T, stream.read_to_end(None)).await.unwrap().unwrap(), big);
}

#[tokio::test]
async fn an_upload_half_closes_and_waits_for_completion() {
    let server = MockServer::start().await;
    let (ticket, mock) = server.data_stream(BYTES_SUBPROTOCOL);
    let data: Vec<u8> = (0..150_000u32).map(|i| (i % 13) as u8).collect();
    let upload = tokio::spawn({
        let endpoint = server.endpoint();
        let data = data.clone();
        async move {
            let mut s = BytesStream::open_with_ticket(&endpoint, &ticket).await?;
            s.write_all_and_finish(&data).await
        }
    });
    tokio::time::timeout(T, mock.wait_client_finished()).await.unwrap();
    assert_eq!(mock.received_from_client(), data);
    assert!(!upload.is_finished(), "returned before the server completed the stream");
    mock.finish();
    mock.end(1000, "");
    tokio::time::timeout(T, upload).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn a_failed_transfer_is_an_error() {
    let server = MockServer::start().await;
    let (ticket, mock) = server.data_stream(BYTES_SUBPROTOCOL);
    mock.push(b"partial");
    mock.end(1011, "data provider failed");
    let mut stream = BytesStream::open_with_ticket(&server.endpoint(), &ticket).await.unwrap();
    let err = tokio::time::timeout(T, stream.read_to_end(None)).await.unwrap().unwrap_err();
    assert!(matches!(err, Error::Data(DataError::Failed(_))), "{err:?}");
}

#[tokio::test]
async fn terminal_download_uses_a_ticket_from_the_block() {
    let server = MockServer::start().await;
    let (ticket, mock) = server.data_stream(BYTES_SUBPROTOCOL);
    server.on("com.superlogical.terminal.download_begin", move |p| {
        assert!(p["args"]["ref"].as_str().unwrap().starts_with("download:"));
        Ok(json!({"ticket": ticket, "expires_in_ms": 60000, "path": "/tmp/a.txt", "name": "a.txt", "size": 5, "modified_at": "2026-01-01T00:00:00Z"}))
    });
    mock.push(b"hello");
    mock.finish();
    mock.end(1000, "");
    let client = server.client().await.unwrap();
    let got = Terminal::new(client, BlockRef::new("s", "b")).download("a.txt").await.unwrap();
    assert_eq!(got.data, b"hello");
    assert_eq!(got.info.name, "a.txt");
    common::assert_requests_valid(&server);
}
