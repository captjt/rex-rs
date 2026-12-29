//! Tests against a real Rex server. They run only with `REX_LIVE=1`:
//!
//! ```sh
//! REX_LIVE=1 cargo test --test live -- --test-threads=1
//! ```
//!
//! Each test creates its own session, labeled `rex-rs-live-…`, and destroys it at the end. The
//! server is found the way the `rex` CLI finds it (`REX_SERVER`, then the default socket).
//!
//! The server may run on another machine, such as in a container: the tests move files and bytes
//! only through the server. They type into the user's shell, which needs to be a POSIX shell
//! (sh, bash or zsh), and work in temporary directories they make on the server's machine and
//! remove.

use rex::api::{self, events::ServerEvent, events::SessionEvent, terminal as t};
use rex::data::{TerminalChunk, TerminalStream};
use rex::dnd::{self, Cell};
use rex::files::{FileBrowser, Fs, Select, TarSummary};
use rex::layout::Layout;
use rex::open::{Item, Scroll as ViewerScroll, Select as ViewerSelect, Viewer};
use rex::tunnel::{self, Listen, Target};
use rex::{BlockRef, Client, InputPart, Terminal};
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
        client.call(api::server::focus_history::Reverse::default()).await.unwrap();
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
    // The rule MockServer::require_attach follows.
    with_session(Layout::shell(), |_, session_id, blocks| async move {
        let other = connect().await;
        let conflicts = |err: rex::Error| assert_eq!(err.code(), Some(&rex::ErrorCode::Conflict), "{err}");
        conflicts(other.call(api::session::View { session_id: session_id.clone() }).await.unwrap_err());
        let window = api::session::NewWindow {
            session_id: session_id.clone(),
            window_label: None,
            layout: Layout::shell(),
            focus: Some(false),
            idempotency_key: None,
        };
        conflicts(other.call(window).await.unwrap_err());

        // attach_all lets a connection use the session, but not open data connections to its
        // blocks or own them.
        other.call(api::session::AttachAll { event_scope: "session".into() }).await.unwrap();
        other.call(api::session::View { session_id: session_id.clone() }).await.unwrap();
        let block = BlockRef::new(&session_id, &blocks[0]);
        conflicts(TerminalStream::open(&other, &block).await.unwrap_err());
        let own = api::session::OwnBlock {
            session_id: session_id.clone(),
            block_ids: vec![Some(blocks[0].clone())],
            mode: None,
        };
        let err = other.call(own).await.unwrap_err();
        assert_eq!(err.code(), Some(&rex::ErrorCode::BadRequest), "{err}");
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

/// Reads a stream until its output contains `needle`.
async fn read_until(stream: &mut TerminalStream, needle: &str) {
    let mut drawn = Vec::new();
    tokio::time::timeout(T, async {
        while !String::from_utf8_lossy(&drawn).contains(needle) {
            match stream.next().await.unwrap() {
                Some(TerminalChunk::Output(bytes)) => drawn.extend_from_slice(&bytes),
                Some(_) => {}
                None => panic!("the stream ended before showing {needle:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the stream didn't show {needle:?}"));
}

/// Makes a temporary directory on the server's machine, which may not be this one, as when the
/// server runs in a container: types into `term`'s shell to cd into a new directory, run `setup`
/// there, and print the directory's path. Returns the path.
async fn make_server_dir(term: &Terminal, setup: &str) -> String {
    term.wait_for(T, |s| !s.trim().is_empty()).await.unwrap();
    term.send_line(format!(
        r#"d="$(mktemp -d "${{TMPDIR:-/tmp}}/rex-rs-live.XXXXXX")" && cd "$d" && {setup} && echo "dir=$d""#
    ))
    .await
    .unwrap();
    let screen = term.wait_for(T, |s| s.lines().any(|l| l.trim().starts_with("dir=/"))).await.unwrap();
    let dir = screen.lines().find_map(|l| l.trim().strip_prefix("dir=")).unwrap().to_owned();
    assert!(dir.rsplit('/').next().unwrap().starts_with("rex-rs-live."), "{dir}");
    dir
}

/// Removes exactly what a test made in a directory from [`make_server_dir`]: its files, then its
/// subdirectories and itself. `rm` and `rmdir` go past any alias that would ask first, and the
/// shell settles first, because some shells drop a line typed while they redraw their prompt.
async fn remove_server_dir(term: &Terminal, dir: &str, files: &[&str], subdirs: &[&str]) {
    term.wait_for_quiet(Duration::from_millis(500), T).await.unwrap();
    let files: Vec<String> = files.iter().map(|f| format!("'{dir}/{f}'")).collect();
    let mut dirs: Vec<String> = subdirs.iter().map(|d| format!("'{dir}/{d}'")).collect();
    dirs.push(format!("'{dir}'"));
    let (files, dirs) = (files.join(" "), dirs.join(" "));
    term.send_line(format!("cd / && command rm -f -- {files} && command rmdir -- {dirs} && echo cleaned-up"))
        .await
        .unwrap();
    term.wait_for_line("cleaned-up", T).await.unwrap();
}

#[tokio::test]
async fn files_open_in_viewers_drawn_as_terminals() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, blocks| async move {
        let term = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        let dir =
            make_server_dir(&term, r"printf 'viewer-live-42\n' > note.txt && printf 'another\n' > other.txt").await;
        let mut events = client.events();

        let opened = client.open_items(&session_id, [Item::file(format!("{dir}/note.txt"))]).send().await.unwrap();
        assert!(opened.is_viewer(), "{opened:?}");
        assert_eq!(opened.mime, "text/plain");

        // block_created names the creator and flavor, and says to draw the block as a terminal.
        let (sid, id) = (session_id.clone(), opened.block.block_id.clone());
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
        let info = client.block_info(&opened.block).await.unwrap();
        assert!(info.draws_as_terminal() && info.accepts_drop("file"), "{info:?}");
        client.wait_until_available(&opened.block, T).await.unwrap();

        // The viewer serves the terminal stream, and a terminal's methods under its own name,
        // which a handle that doesn't know the creator finds.
        let viewer = Viewer::new(client.clone(), opened.block);
        read_until(&mut viewer.stream().await.unwrap(), "viewer-live-42").await;
        let screen = Terminal::new(client.clone(), viewer.block().clone());
        screen.wait_for_text("viewer-live-42", T).await.unwrap();
        assert!(screen.call(t::Size {}).await.unwrap().columns > 0);
        assert!(viewer.show([Item::file(format!("{dir}/other.txt"))], 0).await.unwrap());
        viewer.terminal().wait_for_text("another", T).await.unwrap();

        // A file browser and a microphone, whose results decode whether or not the machine has
        // the microphone driver.
        let browser = FileBrowser::open(&client, &session_id, Some(&dir)).await.unwrap();
        browser.selected().await.unwrap();
        let mic = client.new_block(&session_id, api::audio::MicrophoneOptions {}).label("mic").create().await.unwrap();
        assert_eq!(client.call_block(&mic, api::audio::Status {}).await.unwrap().flavor, "microphone");

        // The session's view and block list decode with the new blocks in them.
        client.call(api::session::View { session_id: session_id.clone() }).await.unwrap();
        let listed = client.call(api::session::ListBlocks { session_id: session_id.clone() }).await.unwrap();
        assert_eq!(listed.blocks.len(), 4, "{listed:?}");
        remove_server_dir(&term, &dir, &["note.txt", "other.txt"], &[]).await;
    })
    .await;
}

#[tokio::test]
async fn file_browsers_move_filter_and_rename() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, blocks| async move {
        let shell = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        let setup = "mkdir sub && touch sub/inner.txt alpha.txt beta.txt .dotted";
        let dir = make_server_dir(&shell, setup).await;
        let browser = FileBrowser::open(&client, &session_id, Some(&dir)).await.unwrap();
        // Nothing has opened the browser's stream, so it isn't running yet.
        let err = browser.select(Select::Last).await.unwrap_err();
        assert_eq!(err.code(), Some(&rex::ErrorCode::Conflict), "{err}");

        let _running = browser.stream().await.unwrap();
        let screen = browser.terminal();
        screen.wait_for_text("beta.txt", T).await.unwrap();
        let selected = || async { browser.selected().await.unwrap().map(|i| i.name) };
        browser.select(Select::Last).await.unwrap();
        assert_eq!(selected().await.as_deref(), Some("beta.txt"));
        browser.select(Select::Previous).await.unwrap();
        assert_eq!(selected().await.as_deref(), Some("alpha.txt"));

        browser.filter("BETA").await.unwrap();
        screen.wait_for(T, |s| s.contains("beta.txt") && !s.contains("alpha.txt")).await.unwrap();
        browser.clear_filter().await.unwrap();
        browser.toggle_hidden().await.unwrap();
        screen.wait_for(T, |s| s.contains("alpha.txt") && s.contains(".dotted")).await.unwrap();

        browser.rename(Some("beta.txt"), "gamma.txt").await.unwrap();
        screen.wait_for_text("Renamed beta.txt to gamma.txt", T).await.unwrap();
        // A taken name is reported on the browser's screen, and replaces nothing.
        browser.rename(Some("gamma.txt"), "alpha.txt").await.unwrap();
        screen.wait_for_text("Could not rename", T).await.unwrap();

        browser.go_to("sub").await.unwrap();
        screen.wait_for_text("inner.txt", T).await.unwrap();
        browser.go_parent().await.unwrap();
        screen.wait_for_text("gamma.txt", T).await.unwrap();
        assert_eq!(selected().await.as_deref(), Some("sub"));
        // The same through the keys a person would press.
        screen.press("enter").await.unwrap();
        screen.wait_for_text("inner.txt", T).await.unwrap();

        let shortcuts = browser.shortcuts().await.unwrap();
        assert!(shortcuts.iter().any(|s| s.method == "go_parent" && !s.keys.is_empty()), "{shortcuts:?}");
        browser.close().await.unwrap();
        remove_server_dir(&shell, &dir, &["sub/inner.txt", "alpha.txt", "gamma.txt", ".dotted"], &["sub"]).await;
    })
    .await;
}

#[tokio::test]
async fn viewers_switch_views_scroll_and_navigate() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, blocks| async move {
        let shell = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        let setup = r#"mkdir sub && printf 'col1,col2\nfoo,1\nbar,2\n' > data.csv && awk 'BEGIN{for(i=1;i<=80;i++) printf "row-%03d\n", i}' > long.txt && printf 'inside-sub\n' > sub/leaf.txt"#;
        let dir = make_server_dir(&shell, setup).await;

        let viewer = Viewer::open(
            &client,
            &session_id,
            [Item::file(format!("{dir}/data.csv")), Item::file(format!("{dir}/long.txt"))],
        )
        .await
        .unwrap();
        // Before a stream is open, viewer UI actions conflict.
        let err = viewer.shortcuts().await.unwrap_err();
        assert_eq!(err.code(), Some(&rex::ErrorCode::Conflict), "{err}");

        let _running = viewer.stream().await.unwrap();
        let screen = viewer.terminal();
        screen.wait_for_text("foo", T).await.unwrap();

        viewer.toggle_header().await.unwrap();
        viewer.show_view("hex").await.unwrap();
        screen.wait_for_text("63 6f 6c 31", T).await.unwrap();
        viewer.toggle_hex().await.unwrap();
        screen.wait_for_text("foo", T).await.unwrap();
        viewer.next_view().await.unwrap();
        viewer.previous_view().await.unwrap();
        viewer.toggle_inspector().await.unwrap();

        // Switch to the long text file in the list, toggle display options, and scroll.
        viewer.select(ViewerSelect::Next).await.unwrap();
        screen.wait_for_text("row-001", T).await.unwrap();
        viewer.toggle_line_numbers().await.unwrap();
        viewer.toggle_wrap().await.unwrap();
        viewer.scroll(ViewerScroll::Bottom).await.unwrap();
        screen.wait_for_text("row-080", T).await.unwrap();
        viewer.scroll(ViewerScroll::Top).await.unwrap();
        screen.wait_for_text("row-001", T).await.unwrap();

        // Filter the multi-item list, reload, and read shortcuts.
        viewer.filter("data").await.unwrap();
        viewer.clear_filter().await.unwrap();
        viewer.toggle_navigator().await.unwrap();
        viewer.reload().await.unwrap();
        let shortcuts = viewer.shortcuts().await.unwrap();
        assert!(shortcuts.iter().any(|s| s.method == "toggle_hex" && !s.keys.is_empty()), "{shortcuts:?}");

        // Open a folder in the viewer, step into an entry, and go back to the folder.
        assert!(viewer.show([Item::directory(format!("{dir}/sub")).mime("inode/directory")], 0).await.unwrap());
        let after_dir = screen
            .wait_for(T, |s| s.contains("leaf.txt") || s.contains("sub"))
            .await
            .unwrap_or_else(|e| panic!("folder screen timeout: {e}"));
        assert!(after_dir.contains("leaf.txt") || after_dir.contains("sub"), "screen:\n{after_dir}");
        viewer.open_entry().await.unwrap();
        screen.wait_for_text("inside-sub", T).await.unwrap();
        viewer.go_parent().await.unwrap();
        screen.wait_for_text("sub", T).await.unwrap();

        viewer.close().await.unwrap();
        remove_server_dir(&shell, &dir, &["sub/leaf.txt", "data.csv", "long.txt"], &["sub"]).await;
    })
    .await;
}

#[tokio::test]
async fn terminals_accept_text_drops_and_large_pastes() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, blocks| async move {
        let shell = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        let dir = make_server_dir(&shell, "true").await;

        // Small inline text/plain drop (press Enter afterwards in case the shell uses bracketed paste).
        dnd::drop_text(&client, shell.block(), None, "echo inline-drop-ok").await.unwrap();
        shell.press("enter").await.unwrap();
        shell.wait_for_line("inline-drop-ok", T).await.unwrap();

        // Paste larger than the 1 MiB control frame limit, delivered over rex.data.bytes.v1.
        let line = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\n";
        let lines = 19_000usize; // ~1.20 MB
        let mut big = String::with_capacity(line.len() * lines + 32);
        for _ in 0..lines {
            big.push_str(line);
        }
        big.push_str("END-OF-BIG-PASTE\n");

        shell.wait_for_quiet(Duration::from_millis(300), T).await.unwrap();
        shell
            .send_line(format!(
                "stty -echo && echo ready-for-paste && head -n {} > pasted.txt && stty echo && echo pasted-done",
                lines + 1
            ))
            .await
            .unwrap();
        shell.wait_for_line("ready-for-paste", T).await.unwrap();
        shell.paste(big).await.unwrap();
        shell.wait_for_line("pasted-done", T).await.unwrap();

        shell.send_line("wc -l < pasted.txt | tr -d ' ' | sed 's/^/lines=/'").await.unwrap();
        shell.wait_for_line(&format!("lines={}", lines + 1), T).await.unwrap();
        remove_server_dir(&shell, &dir, &["pasted.txt"], &[]).await;
    })
    .await;
}

#[tokio::test]
async fn files_drag_from_a_browser_into_a_terminal() {
    live_test!();
    with_session(Layout::shell(), |client, session_id, blocks| async move {
        // A file to drag in files/, and the shell in work/.
        let shell = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        let setup = r"mkdir files work && printf 'dragged-live-42\n' > files/dragged.txt && cd work";
        let base = make_server_dir(&shell, setup).await;
        let browser = FileBrowser::open(&client, &session_id, Some(&format!("{base}/files"))).await.unwrap();
        // The browser draws, and so has something to drag, once its stream is open.
        let mut stream = browser.stream().await.unwrap();
        read_until(&mut stream, "dragged.txt").await;
        let drag_file = || async {
            for y in 0..8 {
                let drag = browser.drag(Cell { x: 4, y }).await.unwrap();
                if drag.items().first().and_then(|i| i.name.as_deref()) == Some("dragged.txt") {
                    return drag;
                }
            }
            panic!("no row of the browser drags dragged.txt");
        };

        // On one machine the terminal gets the path, and types it.
        let dropped = drag_file().await.drop_on(&client, shell.block(), None).await.unwrap();
        assert_eq!(dropped.sent, 0);
        shell.wait_for_text("files/dragged.txt", T).await.unwrap();
        shell.interrupt().await.unwrap();

        // Copying sends the file itself, which the terminal unpacks in its working directory.
        let copied = drag_file().await.copy_content().drop_on(&client, shell.block(), None).await.unwrap();
        assert_eq!(copied.sent, 1);
        tokio::time::timeout(T, async {
            while shell.download("dragged.txt").await.map(|d| d.data).ok().as_deref() != Some(b"dragged-live-42\n") {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("the copy lands in the terminal's working directory");
        shell.interrupt().await.unwrap();
        browser.close().await.unwrap();
        remove_server_dir(&shell, &base, &["work/dragged.txt", "files/dragged.txt"], &["work", "files"]).await;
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
        let term = Terminal::new(client.clone(), BlockRef::new(&session_id, &blocks[0]));
        let dir = make_server_dir(&term, "true").await;

        // One file up through the terminal, which types the path it saved the file at, after a
        // `cp ` typed first, so the shell copies it into the directory. Then back down.
        let contents: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        term.input([InputPart::text("cp ")]).await.unwrap();
        term.upload("hello.txt", &contents).await.unwrap();
        term.wait_for_text("hello.txt", T).await.unwrap();
        term.send_line(" . && echo copied-up").await.unwrap();
        term.wait_for_line("copied-up", T).await.unwrap();
        let got = term.download("hello.txt").await.unwrap();
        assert_eq!(got.data, contents);
        assert_eq!(got.info.name, "hello.txt");

        // A tar of it through a filesystem block, then back up under another name.
        let fs = Fs::open(&client, &session_id, Some(&dir)).await.unwrap();
        let (info, tar) = fs.download_tar(&["hello.txt"], false).await.unwrap();
        assert_eq!(info.roots, 1);
        assert!(tar.windows(contents.len().min(1000)).any(|w| w == &contents[..1000]));
        fs.upload_tar(Some("copy"), &tar, TarSummary { roots: 1, entries: 1, size: contents.len() as u64 })
            .await
            .unwrap();
        assert_eq!(term.download("copy").await.unwrap().data, contents);
        fs.close().await.unwrap();
        remove_server_dir(&term, &dir, &["hello.txt", "copy"], &[]).await;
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
        // A remote forward listens on the server's loopback and connects back to an echo server
        // here; a local forward listens here and dials that listener from the server's side. A
        // round trip crosses both, and never needs the server to share this machine's network.
        let echo = echo_server().await;
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 7) as u8).collect();
        let want = [b"echo:".as_slice(), &payload].concat();

        let remote =
            tunnel::forward_remote(&client, &session_id, Listen::Tcp { address: "127.0.0.1".into(), port: 0 }, echo)
                .await
                .unwrap();
        let on_server: std::net::SocketAddr = remote.remote_address().unwrap().parse().unwrap();
        let local = tunnel::forward_local(
            &client,
            &session_id,
            "127.0.0.1:0".parse().unwrap(),
            Target::Tcp { host: "127.0.0.1".into(), port: on_server.port() },
        )
        .await
        .unwrap();
        assert_eq!(round_trip(local.local_addr().unwrap(), &payload).await, want);
        local.close().await.unwrap();
        remote.close().await.unwrap();
    })
    .await;
}
