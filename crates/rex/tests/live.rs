//! Tests against a real Rex server. They run only with `REX_LIVE=1`:
//!
//! ```sh
//! REX_LIVE=1 cargo test --test live -- --test-threads=1
//! ```
//!
//! Each test creates its own session, labeled `rex-rs-live-…`, and destroys it at the end. The
//! server is found the way the `rex` CLI finds it (`REX_SERVER`, then the default socket).

use rex::api::{self, events::ServerEvent, events::SessionEvent, terminal as t};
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
