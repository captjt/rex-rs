//! Tests against a real Rex server. They run only with `REX_LIVE=1`:
//!
//! ```sh
//! REX_LIVE=1 cargo test --test live -- --test-threads=1
//! ```
//!
//! Each test creates its own session, labeled `rex-rs-live-…`, and destroys it at the end. The
//! server is found the way the `rex` CLI finds it (`REX_SERVER`, then the default socket).

use rex::api::{self, events::ServerEvent, events::SessionEvent, terminal as t};
use rex::data::{TerminalChunk, TerminalStream};
use rex::files::{Fs, TarSummary};
use rex::layout::Layout;
use rex::tunnel::{self, Listen, Target};
use rex::{BlockRef, Client, Terminal};
use std::future::Future;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const T: Duration = Duration::from_secs(20);

fn live() -> bool {
    std::env::var("REX_LIVE").is_ok_and(|v| v == "1")
}

macro_rules! live_test {
    () => {
        if !live() {
            eprintln!("skipped: set REX_LIVE=1 to run against a real Rex server");
            return;
        }
    };
}

async fn connect() -> Client {
    Client::builder().name("rex-rs live tests").kind("agent").connect().await.expect("connect to the Rex server")
}

/// Runs `body` with a fresh attached session holding one shell, and destroys the session after,
/// even if the body panics.
async fn with_session<F, Fut>(layout: Layout, body: F)
where
    F: FnOnce(Client, String, Vec<String>) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let client = connect().await;
    let created = client
        .call(api::session::Create {
            label: Some(format!("rex-rs-live-{}", &uuid::Uuid::new_v4().simple().to_string()[..8])),
            initial_windows: vec![api::session::create::InitialWindow { window_label: None, layout }],
            ..Default::default()
        })
        .await
        .unwrap();
    let session_id = created.session_id.clone();
    client.attach(&session_id).await.unwrap();
    let blocks = created.initial_windows[0].block_ids.clone();
    let result = tokio::spawn(body(client.clone(), session_id.clone(), blocks)).await;
    client.call(api::session::Destroy { session_id, ..Default::default() }).await.unwrap();
    if let Err(e) = result {
        std::panic::resume_unwind(e.into_panic());
    }
}

#[tokio::test]
async fn read_only_methods_decode_into_generated_types() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, blocks| async move {
        let block = BlockRef::new(&session_id, &blocks[0]);
        // Every call decodes into its generated type, so a mismatch fails here with the payload.
        client.call(api::server::Status {}).await.unwrap();
        client.call(api::server::Version {}).await.unwrap();
        client.call(api::server::Whoami {}).await.unwrap();
        client.call(api::session::List {}).await.unwrap();
        client.call(api::client::List::default()).await.unwrap();
        client.call(api::client::Keymap::default()).await.unwrap();
        client.call(api::block_creator::List {}).await.unwrap();
        client.call(api::hosts::List {}).await.unwrap();
        client.call(api::help::All {}).await.unwrap();
        client.call(api::session::View { session_id: session_id.clone() }).await.unwrap();
        client.call(api::session::ListBlocks { session_id: session_id.clone() }).await.unwrap();
        client.call(api::session::ListClients { session_id: session_id.clone() }).await.unwrap();
        client
            .call(api::session::DescribeBlock { session_id: session_id.clone(), block_id: Some(blocks[0].clone()) })
            .await
            .unwrap();
        client
            .call(api::target::Complete { kinds: vec!["session".into()], prefix: "rex".into(), ..Default::default() })
            .await
            .unwrap();

        let term = Terminal::new(client.clone(), block.clone());
        term.wait_for(T, |s| !s.trim().is_empty()).await.unwrap();
        client.call_block(&block, t::Size {}).await.unwrap();
        client.call_block(&block, t::Title {}).await.unwrap();
        client.call_block(&block, t::Modes {}).await.unwrap();
        client.call_block(&block, t::Ports {}).await.unwrap();
        client.call_block(&block, t::Process {}).await.unwrap();
        client.call_block(&block, t::Pwd {}).await.unwrap();
        client.call_block(&block, t::ProgramStatus {}).await.unwrap();
        client.call_block(&block, t::InputMode {}).await.unwrap();
        client.call_block(&block, t::ListDir { path: Some("~".into()), ..Default::default() }).await.unwrap();
        client.call_block(&block, t::ProgramResumeRecords {}).await.unwrap();
        client.call_block(&block, t::Format { format: Some("html".into()), ..Default::default() }).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn calls_naming_an_unattached_session_conflict() {
    live_test!();
    with_session(Layout::shell(), |_, session_id, _| async move {
        let other = connect().await;
        let err = other.call(api::session::View { session_id }).await.unwrap_err();
        assert_eq!(err.code(), Some(&rex::ErrorCode::Conflict), "{err}");
    })
    .await;
}

#[tokio::test]
async fn terminals_run_commands_and_report_exits() {
    live_test!();
    let layout = Layout::hsplit(
        Layout::shell(),
        Layout::terminal(t::ShellOptions {
            exit: Some(t::shell_options::Exit { on_completion: Some(false), quick_exit_threshold_ms: None }),
            ..t::ShellOptions::command(["sh", "-c", "sleep 1; exit 7"])
        }),
    );
    with_session(layout, |client, session_id, blocks| async move {
        let shell = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        shell.send_line("echo live-$((40 + 2))").await.unwrap();
        shell.wait_for_line("live-42", T).await.unwrap();
        shell.wait_for_quiet(Duration::from_millis(300), T).await.unwrap();

        let job = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[1]));
        assert_eq!(job.wait_for_exit(T).await.unwrap(), 7);
    })
    .await;
}

#[tokio::test]
async fn terminal_input_interrupts_and_submits() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, blocks| async move {
        let shell = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        shell.wait_for(T, |s| !s.trim().is_empty()).await.unwrap();
        // If Ctrl-C didn't reach the sleep, the echo would wait past the timeout.
        shell.send_line("sleep 60").await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        shell.interrupt().await.unwrap();
        shell.submit("echo submitted-$((6 * 7))").await.unwrap();
        shell.wait_for_line("submitted-42", T).await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn files_open_in_viewers_drawn_as_terminals() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, _| async move {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("note.txt");
        std::fs::write(&note, "viewer-live-42\n").unwrap();
        let mut events = client.events();

        let opened = client
            .call(api::session::OpenItems {
                session_id: session_id.clone(),
                items: vec![api::session::open_items::Item {
                    kind: "file".into(),
                    path: Some(note.display().to_string()),
                    ..Default::default()
                }],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(opened.flavor, "com.superlogical.viewer.file");
        assert_eq!(opened.mime, "text/plain");
        let viewer = BlockRef::new(&session_id, opened.block_id.as_deref().expect("the viewer's block"));

        // block_created names the creator and flavor, and says to draw the block as a terminal.
        let (sid, id) = (session_id.clone(), viewer.block_id.clone());
        let created = events
            .wait_for_timeout(T, |e| match &e.event {
                ServerEvent::Session(env) if env.session_id == sid => match &env.event {
                    SessionEvent::BlockCreated(b) if b.block_id == id => Some(b.clone()),
                    _ => None,
                },
                _ => None,
            })
            .await
            .unwrap();
        assert_eq!(created.creator_name.as_deref(), Some("com.superlogical.viewer"));
        assert_eq!(created.flavor.as_deref(), Some("com.superlogical.viewer.file"));
        assert_eq!(created.ui, ["terminal"]);

        // The viewer serves the terminal stream, though it has none of a terminal's methods.
        let mut stream = TerminalStream::open(&client, &viewer).await.unwrap();
        let mut drawn = Vec::new();
        tokio::time::timeout(T, async {
            while !String::from_utf8_lossy(&drawn).contains("viewer-live-42") {
                match stream.next().await.unwrap() {
                    Some(TerminalChunk::Output(bytes)) => drawn.extend_from_slice(&bytes),
                    Some(_) => {}
                    None => panic!("the viewer's stream ended"),
                }
            }
        })
        .await
        .expect("the viewer draws the file");
        let other = dir.path().join("other.txt");
        std::fs::write(&other, "another file\n").unwrap();
        let shown = client
            .call_block(
                &viewer,
                api::viewer::Open {
                    items: vec![api::viewer::open::Item {
                        kind: "file".into(),
                        path: Some(other.display().to_string()),
                        ..Default::default()
                    }],
                    index: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(shown.declined, None);

        // A file browser and a microphone, whose results decode whether or not the Mac has
        // the microphone driver.
        let new_block = |flavor: &str, options: serde_json::Value| api::session::NewBlock {
            session_id: session_id.clone(),
            flavor: flavor.into(),
            options,
            ..Default::default()
        };
        let options = serde_json::json!({"working_dir": dir.path()});
        let browser = client.call(new_block("com.superlogical.fs.browser", options)).await.unwrap();
        let browser = BlockRef::new(&session_id, browser.block_id.as_deref().unwrap());
        client.call_block(&browser, api::fs::Selected {}).await.unwrap();
        let mic = client.call(new_block("com.superlogical.audio.microphone", serde_json::Value::Null)).await.unwrap();
        let mic = BlockRef::new(&session_id, mic.block_id.as_deref().unwrap());
        assert_eq!(client.call_block(&mic, api::audio::Status {}).await.unwrap().flavor, "microphone");

        // The session's view and block list decode with the new blocks in them.
        client.call(api::session::View { session_id: session_id.clone() }).await.unwrap();
        let listed = client.call(api::session::ListBlocks { session_id: session_id.clone() }).await.unwrap();
        assert_eq!(listed.blocks.len(), 4, "{listed:?}");
    })
    .await;
}

#[tokio::test]
async fn events_follow_changes() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, _| async move {
        let mut events = client.events();
        let created = client
            .call(api::session::NewWindow {
                session_id: session_id.clone(),
                window_label: Some("w2".into()),
                layout: Layout::shell(),
                focus: None,
                idempotency_key: None,
            })
            .await
            .unwrap();
        let window_id = created.window_id.unwrap();
        let sid = session_id.clone();
        let seen = events
            .wait_for_timeout(T, |e| match &e.event {
                ServerEvent::Session(env) if env.session_id == sid => match &env.event {
                    SessionEvent::WindowCreated(w) if w.window_id == window_id => Some(e.seq),
                    _ => None,
                },
                _ => None,
            })
            .await
            .unwrap();
        assert!(seen >= 1);
    })
    .await;
}

#[tokio::test]
async fn files_move_both_ways() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, blocks| async move {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hello.txt");
        let contents: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &contents).unwrap();

        let term = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        let got = term.download(path.to_str().unwrap()).await.unwrap();
        assert_eq!(got.data, contents);
        assert_eq!(got.info.name, "hello.txt");

        // A tar of the directory through a filesystem block, then back into a new directory.
        let fs = Fs::open(&client, &session_id, Some(dir.path().to_str().unwrap())).await.unwrap();
        let (info, tar) = fs.download_tar(&["hello.txt"], false).await.unwrap();
        assert_eq!(info.roots, 1);
        assert!(tar.windows(contents.len().min(1000)).any(|w| w == &contents[..1000]));
        let dest = dir.path().join("copy");
        std::fs::create_dir(&dest).unwrap();
        fs.upload_tar(
            Some(dest.to_str().unwrap()),
            &tar,
            TarSummary { roots: 1, entries: 1, size: contents.len() as u64 },
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(dest.join("hello.txt")).unwrap(), contents);
        fs.close().await.unwrap();
    })
    .await;
}

/// A TCP server that answers each connection with "echo:" and what it read, after the client
/// half-closes.
async fn echo_server() -> std::net::SocketAddr {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                s.read_to_end(&mut buf).await.unwrap();
                s.write_all(b"echo:").await.unwrap();
                s.write_all(&buf).await.unwrap();
                s.shutdown().await.unwrap();
            });
        }
    });
    addr
}

async fn round_trip(addr: std::net::SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
    s.write_all(payload).await.unwrap();
    s.shutdown().await.unwrap();
    let mut out = Vec::new();
    tokio::time::timeout(T, s.read_to_end(&mut out)).await.unwrap().unwrap();
    out
}

#[tokio::test]
async fn tunnels_forward_both_ways() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, _| async move {
        let echo = echo_server().await;
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 7) as u8).collect();
        let want = [b"echo:".as_slice(), &payload].concat();

        let local = tunnel::forward_local(
            &client,
            &session_id,
            "127.0.0.1:0".parse().unwrap(),
            Target::Tcp { host: "127.0.0.1".into(), port: echo.port() },
        )
        .await
        .unwrap();
        assert_eq!(round_trip(local.local_addr().unwrap(), &payload).await, want);
        local.close().await.unwrap();

        let remote =
            tunnel::forward_remote(&client, &session_id, Listen::Tcp { address: "127.0.0.1".into(), port: 0 }, echo)
                .await
                .unwrap();
        let addr: std::net::SocketAddr = remote.remote_address().unwrap().parse().unwrap();
        assert_eq!(round_trip(addr, &payload).await, want);
        remote.close().await.unwrap();
    })
    .await;
}
