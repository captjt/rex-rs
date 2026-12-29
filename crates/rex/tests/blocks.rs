//! Creating blocks, block availability, opening files, and drag and drop, against the
//! in-process mock server.

mod common;

use common::assert_requests_valid;
use rex::api::events::{BlockAvailabilityChanged, BlockClosed, SessionEvent};
use rex::api::{self, terminal::ShellOptions, types::Availability};
use rex::dnd::{self, Cell, DropItem};
use rex::files::{FileBrowser, Select};
use rex::open::{Item, Scroll as ViewerScroll, Select as ViewerSelect, Viewer};
use rex::testing::MockServer;
use rex::{BlockRef, ErrorCode, Terminal};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const T: Duration = Duration::from_secs(5);

/// Answers `session.describe_block` for each block in `blocks`: (block ID, creator, host_id).
fn describe(server: &MockServer, blocks: &'static [(&'static str, &'static str, &'static str)]) {
    server.on("session.describe_block", move |p| {
        let id = p["block_id"].as_str().unwrap();
        let (_, creator, host) = blocks.iter().find(|(b, _, _)| *b == id).expect("a described block");
        Ok(json!({"block": {
            "block_id": id, "label": "b", "creator_name": creator, "host_id": host, "placement": "placed",
            "ui": ["terminal"], "drag": true, "drop": ["file", "directory"],
        }}))
    });
}

async fn wait_for_request(server: &MockServer, method: &str, count: usize) {
    tokio::time::timeout(T, async {
        while server.requests().iter().filter(|r| r.method == method).count() < count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the request arrives");
}

#[tokio::test]
async fn new_block_sends_its_label_host_and_options() {
    let server = MockServer::start().await;
    server.on("session.new_block", |p| {
        assert_eq!(p["flavor"], "com.superlogical.terminal.shell");
        assert_eq!(p["label"], "build");
        assert_eq!(p["host"], "host:01");
        assert_eq!(p["options"]["cwd"], "/src");
        Ok(json!({"block_id": "block:2", "revision": 3}))
    });
    let client = server.client().await.unwrap();
    let options = ShellOptions { cwd: Some("/src".into()), ..Default::default() };
    let block = client.new_block("session:1", options).label("build").host("host:01").create().await.unwrap();
    assert_eq!(block, BlockRef::new("session:1", "block:2"));
    assert_requests_valid(&server);
}

#[tokio::test]
async fn plugin_blocks_can_be_discovered_created_and_restarted() {
    let server = MockServer::start().await;
    server.reply(
        "block_creator.list",
        json!({
            "generation": 2,
            "creators": [
                {
                    "name": "com.example.notes",
                    "title": "Notes",
                    "description": "A scratchpad block.",
                    "plugin": "notes",
                    "flavors": [{
                        "name": "pad",
                        "flavor": "com.example.notes.pad",
                        "title": "Pad",
                        "description": "One note.",
                        "ui": ["terminal"],
                        "drag": true,
                        "drop": ["text/plain"]
                    }],
                    "api": {
                        "methods": {
                            "save": {
                                "description": "Save the note.",
                                "action": {"title": "Save", "category": "Notes"}
                            }
                        },
                        "keys": [{"key": "ctrl+s", "action": "save", "title": "Save"}]
                    }
                }
            ]
        }),
    );
    server.on("session.new_block", |p| {
        assert_eq!(p["flavor"], "com.example.notes.pad");
        assert_eq!(p["label"], "todo");
        assert_eq!(p["options"], json!({"file": "todo.md"}));
        Ok(json!({"block_id": "block:9", "revision": 2}))
    });
    server.on("server.plugin_restart", |p| {
        if p["name"] == "notes" {
            Ok(json!({}))
        } else {
            Err(rex::ApiError { code: ErrorCode::PluginNotFound, message: "no such plugin".into(), status: 404 })
        }
    });

    let client = server.client().await.unwrap();
    let listed = client.block_creators().await.unwrap();
    assert_eq!(listed.generation, Some(2));
    let creator = &listed.creators[0];
    assert!(creator.is_plugin());
    assert!(creator.is_available());
    assert_eq!(creator.api.keys[0].key, "ctrl+s");
    assert_eq!(creator.api.methods["save"].action.as_ref().unwrap().title, "Save");
    let flavor = &creator.flavors[0];
    assert!(flavor.draws_as_terminal());
    assert!(flavor.can_drag());
    assert!(flavor.accepts_drop("text/plain"));

    let block = client
        .new_block_flavor("session:1", &flavor.flavor, json!({"file": "todo.md"}))
        .label("todo")
        .create()
        .await
        .unwrap();
    assert_eq!(block, BlockRef::new("session:1", "block:9"));

    client.restart_plugin("notes").await.unwrap();
    let err = client.restart_plugin("missing").await.unwrap_err();
    assert_eq!(err.code(), Some(&ErrorCode::PluginNotFound));
    assert!(err.is_not_found());
    assert_requests_valid(&server);
}

#[tokio::test]
async fn block_info_reads_how_to_draw_and_drop() {
    let server = MockServer::start().await;
    describe(&server, &[("block:1", "com.superlogical.fs", "h1")]);
    let client = server.client().await.unwrap();
    let info = client.block_info(&BlockRef::new("session:1", "block:1")).await.unwrap();
    assert!(info.draws_as_terminal());
    assert!(info.can_drag());
    assert!(info.accepts_drop("directory"));
    assert!(!info.accepts_drop("text/plain"));
    assert_eq!(info.host_id.as_deref(), Some("h1"));
    assert_requests_valid(&server);
}

/// Answers `session.describe_block` with each availability in turn, repeating the last: `None`
/// fails with not_found, as for a closed block, and `Some(Value::Null)` is an available block.
fn availabilities(server: &MockServer, answers: Vec<Option<Value>>) {
    let answers = Arc::new(Mutex::new(answers));
    server.on("session.describe_block", move |p| {
        let mut answers = answers.lock().unwrap();
        let answer = if answers.len() > 1 { answers.remove(0) } else { answers[0].clone() };
        let Some(availability) = answer else {
            return Err(rex::ApiError { code: ErrorCode::NotFound, message: "no such block".into(), status: 404 });
        };
        Ok(json!({"block": {
            "block_id": p["block_id"], "label": "b", "creator_name": "com.example.plugin", "placement": "placed",
            "availability": availability,
        }}))
    });
}

#[tokio::test]
async fn waiting_for_a_block_returns_once_its_plugin_is_back() {
    let server = MockServer::start().await;
    let starting = json!({"state": "starting", "reason": "plugin_starting"});
    availabilities(&server, vec![Some(starting)]);
    let client = server.client().await.unwrap();
    let block = BlockRef::new("session:1", "block:1");

    let waiter = tokio::spawn({
        let (client, block) = (client.clone(), block.clone());
        async move { client.wait_until_available(&block, T).await }
    });
    wait_for_request(&server, "session.describe_block", 1).await;
    // An event about another block, or one that's still unavailable, doesn't end the wait.
    let still = Availability { state: "unavailable".into(), reason: "plugin_crashed".into(), ..Default::default() };
    assert!(!still.is_starting());
    server.emit_session(
        "session:1",
        SessionEvent::BlockAvailabilityChanged(BlockAvailabilityChanged {
            block_id: "block:1".into(),
            availability: Some(still),
        }),
    );
    server.emit_session(
        "session:1",
        SessionEvent::BlockAvailabilityChanged(BlockAvailabilityChanged {
            block_id: "block:9".into(),
            availability: None,
        }),
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!waiter.is_finished());

    server.emit_session(
        "session:1",
        SessionEvent::BlockAvailabilityChanged(BlockAvailabilityChanged {
            block_id: "block:1".into(),
            availability: None,
        }),
    );
    tokio::time::timeout(T, waiter).await.unwrap().unwrap().unwrap();
    assert_requests_valid(&server);
}

#[tokio::test]
async fn waiting_for_an_available_block_returns_at_once() {
    let server = MockServer::start().await;
    availabilities(&server, vec![Some(Value::Null)]);
    let client = server.client().await.unwrap();
    client.wait_until_available(&BlockRef::new("session:1", "block:1"), T).await.unwrap();
}

#[tokio::test]
async fn waiting_for_a_block_that_closes_fails() {
    let server = MockServer::start().await;
    let starting = json!({"state": "starting", "reason": "plugin_starting"});
    // Starting at first; once it has closed, describing it fails.
    availabilities(&server, vec![Some(starting), None]);
    let client = server.client().await.unwrap();
    let block = BlockRef::new("session:1", "block:1");
    let waiter = tokio::spawn({
        let (client, block) = (client.clone(), block.clone());
        async move { client.wait_until_available(&block, T).await }
    });
    wait_for_request(&server, "session.describe_block", 1).await;
    server.emit_session(
        "session:1",
        SessionEvent::BlockClosed(BlockClosed { block_id: "block:1".into(), ..Default::default() }),
    );
    let err = tokio::time::timeout(T, waiter).await.unwrap().unwrap().unwrap_err();
    assert_eq!(err.code(), Some(&ErrorCode::NotFound), "{err}");
}

#[tokio::test]
async fn open_items_and_viewers() {
    let server = MockServer::start().await;
    server.on("session.open_items", |p| {
        assert_eq!(
            p["items"],
            json!([{"kind": "file", "path": "/r/report.csv", "size": 10}, {"kind": "directory", "path": "/r"}])
        );
        let flavor = match p["with"].as_str() {
            // A viewer asks for the viewer flavor, and leaves the rest to the server.
            Some(with) => {
                assert_eq!(with, "com.superlogical.viewer.file");
                assert!(p.get("index").is_none() && p.get("opener").is_none());
                with
            }
            None => {
                assert_eq!(p["index"], 1);
                assert_eq!(p["opener"], "block:1");
                assert_eq!(p["direction"], "vertical");
                "com.example.table.grid"
            }
        };
        Ok(json!({"block_id": "block:2", "flavor": flavor, "mime": "inode/directory", "revision": 4}))
    });
    server.on("com.superlogical.viewer.open", |p| {
        assert_eq!(
            p["args"],
            json!({"items": [{"kind": "file", "name": "notes", "mime": "text/markdown", "path": "/r/notes"}], "index": 0})
        );
        Ok(json!({"declined": true}))
    });
    let client = server.client().await.unwrap();
    let items = || [Item::file("/r/report.csv").size(10), Item::directory("/r")];

    let opened = client
        .open_items("session:1", items())
        .index(1)
        .beside("block:1")
        .direction(api::types::Direction::Vertical)
        .send()
        .await
        .unwrap();
    assert_eq!(opened.block, BlockRef::new("session:1", "block:2"));
    assert_eq!(opened.mime, "inode/directory");
    assert!(!opened.is_viewer());

    let viewer = Viewer::open(&client, "session:1", items()).await.unwrap();
    assert_eq!(viewer.block(), &BlockRef::new("session:1", "block:2"));
    let shown = viewer.show([Item::file("/r/notes").name("notes").mime("text/markdown")], 0).await.unwrap();
    assert!(!shown, "the viewer declined");
    assert_requests_valid(&server);
}

fn methods(server: &MockServer) -> Vec<String> {
    server.requests().into_iter().map(|r| r.method).collect()
}

#[tokio::test]
async fn a_terminal_handle_finds_the_name_another_creators_block_answers_to() {
    let server = MockServer::start().await;
    server.on("session.describe_block", |p| {
        Ok(json!({"block": {
            "block_id": p["block_id"], "label": "b", "creator_name": "com.example.table", "placement": "placed",
            "ui": ["terminal"],
        }}))
    });
    let refusal = "com.superlogical.terminal.format is for com.superlogical.terminal blocks";
    server.fail("com.superlogical.terminal.format", ErrorCode::Conflict, 409, refusal);
    server.reply("com.example.table.format", json!({"content": "a table"}));
    server.on("com.example.table.input", |p| {
        assert_eq!(p["args"], json!({"parts": [{"key": "down"}]}));
        Ok(json!({"bytes_written": 3}))
    });
    server.reply(
        "com.example.table.size",
        json!({"columns": 80, "rows": 24, "cell_width_px": 8, "cell_height_px": 16, "desired": []}),
    );
    let client = server.client().await.unwrap();
    let block = BlockRef::new("session:1", "block:1");

    let term = Terminal::new(client.clone(), block.clone());
    let clone = term.clone();
    assert_eq!(term.text().await.unwrap(), "a table");
    // The creator is looked up once, and clones share it.
    term.press("down").await.unwrap();
    assert_eq!(clone.call(api::terminal::Size {}).await.unwrap().columns, 80);
    assert_eq!(
        methods(&server),
        [
            "com.superlogical.terminal.format",
            "session.describe_block",
            "com.example.table.format",
            "com.example.table.input",
            "com.example.table.size",
        ]
    );

    // With the creator given, nothing is looked up.
    let known = Terminal::with_creator(client, block, "com.example.table");
    assert_eq!(known.text().await.unwrap(), "a table");
    assert_eq!(methods(&server)[5..], ["com.example.table.format"]);
    assert_requests_valid(&server);
}

#[tokio::test]
async fn a_conflict_that_isnt_about_the_creator_is_returned_as_it_is() {
    let server = MockServer::start().await;
    server.fail("com.superlogical.terminal.format", ErrorCode::Conflict, 409, "stream is not attached");
    let client = server.client().await.unwrap();
    let conflicts = |err: rex::Error| {
        assert_eq!(err.code(), Some(&ErrorCode::Conflict), "{err}");
        assert!(err.to_string().contains("stream is not attached"), "{err}");
    };
    let term = Terminal::new(client, BlockRef::new("session:1", "block:1"));
    // The block can't be described either.
    server.fail("session.describe_block", ErrorCode::Conflict, 409, "another message");
    conflicts(term.text().await.unwrap_err());
    // It's a terminal after all.
    describe(&server, &[("block:1", "com.superlogical.terminal", "h1")]);
    conflicts(term.text().await.unwrap_err());
    // It has no terminal interface.
    server.reply(
        "session.describe_block",
        json!({"block": {
            "block_id": "block:1", "label": "b", "creator_name": "com.superlogical.tunnel", "placement": "detached",
        }}),
    );
    conflicts(term.text().await.unwrap_err());
    assert!(methods(&server).iter().all(|m| !m.starts_with("com.superlogical.tunnel")));
}

#[tokio::test]
async fn browsers_and_viewers_answer_to_their_own_terminal_methods() {
    let server = MockServer::start().await;
    server.reply("com.superlogical.fs.format", json!({"content": "a folder"}));
    server.reply("com.superlogical.viewer.format", json!({"content": "a file"}));
    let client = server.client().await.unwrap();
    let block = BlockRef::new("session:1", "block:1");
    assert_eq!(FileBrowser::new(client.clone(), block.clone()).terminal().text().await.unwrap(), "a folder");
    assert_eq!(Viewer::new(client, block).terminal().text().await.unwrap(), "a file");
    assert_eq!(methods(&server), ["com.superlogical.fs.format", "com.superlogical.viewer.format"]);
}

#[tokio::test]
async fn file_browser_actions_send_their_arguments() {
    let server = MockServer::start().await;
    let expected = [
        ("go_to", json!({"path": "~/src"})),
        ("go_home", json!({})),
        ("go_parent", json!({})),
        ("enter_folder", json!({})),
        ("open_entry", json!({"path": "a.txt"})),
        ("reload", json!({})),
        ("cancel_read", json!({})),
        ("rename", json!({"path": "a.txt", "name": "b.txt"})),
        ("rename", json!({"name": "c.txt"})),
        ("filter", json!({"text": "log"})),
        ("clear_filter", json!({})),
        ("toggle_hidden", json!({})),
        ("select_first", json!({})),
        ("select_last", json!({})),
        ("select_next", json!({})),
        ("select_previous", json!({})),
        ("page_down", json!({})),
        ("page_up", json!({})),
        ("copy_path", json!({})),
        ("copy_folder_path", json!({})),
    ];
    for (method, _) in &expected {
        server.reply(&format!("com.superlogical.fs.{method}"), json!({}));
    }
    server.reply(
        "com.superlogical.fs.shortcuts",
        json!({"actions": [{"method": "open_entry", "title": "Open", "keys": ["enter"]}]}),
    );
    let client = server.client().await.unwrap();
    let browser = FileBrowser::new(client, BlockRef::new("session:1", "block:1"));

    browser.go_to("~/src").await.unwrap();
    browser.go_home().await.unwrap();
    browser.go_parent().await.unwrap();
    browser.enter_folder(None).await.unwrap();
    browser.open_entry(Some("a.txt")).await.unwrap();
    browser.reload().await.unwrap();
    browser.cancel_read().await.unwrap();
    browser.rename(Some("a.txt"), "b.txt").await.unwrap();
    browser.rename(None, "c.txt").await.unwrap();
    browser.filter("log").await.unwrap();
    browser.clear_filter().await.unwrap();
    browser.toggle_hidden().await.unwrap();
    for to in [Select::First, Select::Last, Select::Next, Select::Previous, Select::PageDown, Select::PageUp] {
        browser.select(to).await.unwrap();
    }
    browser.copy_path(None).await.unwrap();
    browser.copy_folder_path().await.unwrap();
    let sent: Vec<(String, Value)> =
        server.requests().into_iter().map(|r| (r.method, r.payload["args"].clone())).collect();
    let expected: Vec<(String, Value)> =
        expected.into_iter().map(|(m, args)| (format!("com.superlogical.fs.{m}"), args)).collect();
    assert_eq!(sent, expected);

    let shortcuts = browser.shortcuts().await.unwrap();
    assert_eq!((shortcuts[0].method.as_str(), shortcuts[0].keys[0].as_str()), ("open_entry", "enter"));
    assert_requests_valid(&server);
}

#[tokio::test]
async fn viewer_actions_send_their_arguments() {
    let server = MockServer::start().await;
    let expected = [
        ("show_view", json!({"view": "hex"})),
        ("next_view", json!({})),
        ("previous_view", json!({})),
        ("toggle_hex", json!({})),
        ("toggle_header", json!({})),
        ("toggle_inspector", json!({})),
        ("toggle_line_numbers", json!({})),
        ("toggle_navigator", json!({})),
        ("toggle_wrap", json!({})),
        ("scroll_up", json!({})),
        ("scroll_down", json!({})),
        ("scroll_left", json!({})),
        ("scroll_right", json!({})),
        ("half_page_up", json!({})),
        ("half_page_down", json!({})),
        ("page_up", json!({})),
        ("page_down", json!({})),
        ("scroll_to_top", json!({})),
        ("scroll_to_bottom", json!({})),
        ("select_first", json!({})),
        ("select_last", json!({})),
        ("select_next", json!({})),
        ("select_previous", json!({})),
        ("open_entry", json!({})),
        ("go_parent", json!({})),
        ("filter", json!({"text": "csv"})),
        ("clear_filter", json!({})),
        ("reload", json!({})),
    ];
    for (method, _) in &expected {
        server.reply(&format!("com.superlogical.viewer.{method}"), json!({}));
    }
    server.reply(
        "com.superlogical.viewer.shortcuts",
        json!({"actions": [{"method": "toggle_hex", "title": "Hex View", "keys": ["x"], "checked": true}]}),
    );
    server.reply("block.close", json!({"block_id": "block:1", "revision": 2}));

    let client = server.client().await.unwrap();
    let viewer = Viewer::new(client, BlockRef::new("session:1", "block:1"));

    viewer.show_view("hex").await.unwrap();
    viewer.next_view().await.unwrap();
    viewer.previous_view().await.unwrap();
    viewer.toggle_hex().await.unwrap();
    viewer.toggle_header().await.unwrap();
    viewer.toggle_inspector().await.unwrap();
    viewer.toggle_line_numbers().await.unwrap();
    viewer.toggle_navigator().await.unwrap();
    viewer.toggle_wrap().await.unwrap();
    for to in [
        ViewerScroll::Up,
        ViewerScroll::Down,
        ViewerScroll::Left,
        ViewerScroll::Right,
        ViewerScroll::HalfPageUp,
        ViewerScroll::HalfPageDown,
        ViewerScroll::PageUp,
        ViewerScroll::PageDown,
        ViewerScroll::Top,
        ViewerScroll::Bottom,
    ] {
        viewer.scroll(to).await.unwrap();
    }
    for to in [ViewerSelect::First, ViewerSelect::Last, ViewerSelect::Next, ViewerSelect::Previous] {
        viewer.select(to).await.unwrap();
    }
    viewer.open_entry().await.unwrap();
    viewer.go_parent().await.unwrap();
    viewer.filter("csv").await.unwrap();
    viewer.clear_filter().await.unwrap();
    viewer.reload().await.unwrap();

    let sent: Vec<(String, Value)> =
        server.requests().into_iter().map(|r| (r.method, r.payload["args"].clone())).collect();
    let expected: Vec<(String, Value)> =
        expected.into_iter().map(|(m, args)| (format!("com.superlogical.viewer.{m}"), args)).collect();
    assert_eq!(sent, expected);

    let shortcuts = viewer.shortcuts().await.unwrap();
    assert_eq!(shortcuts[0].method, "toggle_hex");
    assert_eq!(shortcuts[0].checked, Some(true));
    viewer.close().await.unwrap();
    assert_requests_valid(&server);
}

const TAR: &[u8] = b"a tar holding report.csv";

fn drag_and_drop(server: &MockServer, dropped: Arc<Mutex<Vec<Value>>>, send: Value) {
    server.on("com.superlogical.fs.drag", |p| {
        assert_eq!(p["args"]["at"], json!({"x": 4, "y": 2}));
        Ok(json!({"items": [{"kind": "file", "name": "report.csv", "size": 24, "path": "/r/report.csv", "ref": "drag:1"}]}))
    });
    server.on("com.superlogical.terminal.drop", move |p| {
        dropped.lock().unwrap().push(p["args"].clone());
        Ok(json!({"send": send}))
    });
}

#[tokio::test]
async fn a_drop_on_another_machine_relays_the_content() {
    let server = MockServer::start().await;
    describe(&server, &[("block:src", "com.superlogical.fs", "h1"), ("block:dst", "com.superlogical.terminal", "h2")]);
    let dropped = Arc::new(Mutex::new(Vec::new()));
    drag_and_drop(&server, dropped.clone(), json!([{"item": 0, "ref": "drop:1"}]));
    let mut streams = server.serve_terminal_streams();
    let client = server.client().await.unwrap();
    let browser = FileBrowser::new(client.clone(), BlockRef::new("session:1", "block:src"));

    let drag = browser.drag(Cell { x: 4, y: 2 }).await.unwrap();
    assert_eq!(drag.items()[0].name.as_deref(), Some("report.csv"));
    let target = BlockRef::new("session:1", "block:dst");
    let relay = tokio::spawn({
        let (client, target) = (client.clone(), target.clone());
        async move { drag.drop_on(&client, &target, Some(Cell { x: 0, y: 0 })).await }
    });
    // The source's drag ref serves the tar; the target's drop ref takes it.
    let source = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    source.push(TAR);
    source.finish();
    source.end(1000, "");
    let sink = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    tokio::time::timeout(T, sink.wait_client_finished()).await.unwrap();
    sink.end(1000, "");
    let result = tokio::time::timeout(T, relay).await.unwrap().unwrap().unwrap();

    assert_eq!(result.sent, 1);
    assert_eq!(sink.received_from_client(), TAR);
    // Another machine gets neither the path nor the source's ref.
    let args = dropped.lock().unwrap()[0].clone();
    assert_eq!(args, json!({"at": {"x": 0, "y": 0}, "items": [{"kind": "file", "name": "report.csv", "size": 24}]}));
    let connects: Vec<Value> =
        server.requests().into_iter().filter(|r| r.method == "data.connect").map(|r| r.payload).collect();
    assert_eq!(connects[0]["block_id"], "block:src");
    assert_eq!(connects[0]["data_ref_id"], "drag:1");
    assert_eq!(connects[1]["block_id"], "block:dst");
    assert_eq!(connects[1]["data_ref_id"], "drop:1");
    assert_requests_valid(&server);
}

#[tokio::test]
async fn a_drop_on_the_same_machine_sends_the_path() {
    let server = MockServer::start().await;
    describe(&server, &[("block:src", "com.superlogical.fs", "h1"), ("block:dst", "com.superlogical.terminal", "h1")]);
    let dropped = Arc::new(Mutex::new(Vec::new()));
    drag_and_drop(&server, dropped.clone(), Value::Null);
    let client = server.client().await.unwrap();
    let source = BlockRef::new("session:1", "block:src");

    let drag = dnd::drag(&client, &source, Cell { x: 4, y: 2 }).await.unwrap();
    let result = drag.drop_on(&client, &BlockRef::new("session:1", "block:dst"), None).await.unwrap();
    assert_eq!(result.sent, 0);
    let args = dropped.lock().unwrap()[0].clone();
    assert_eq!(args, json!({"items": [{"kind": "file", "name": "report.csv", "size": 24, "path": "/r/report.csv"}]}));
    assert!(server.requests().iter().all(|r| r.method != "data.connect"));
    assert_requests_valid(&server);
}

#[tokio::test]
async fn items_from_elsewhere_drop_and_send_their_own_tar() {
    let server = MockServer::start().await;
    describe(&server, &[("block:dst", "com.superlogical.terminal", "h2")]);
    let dropped = Arc::new(Mutex::new(Vec::new()));
    drag_and_drop(&server, dropped.clone(), json!([{"item": 0, "ref": "drop:7"}]));
    let mut streams = server.serve_terminal_streams();
    let client = server.client().await.unwrap();
    let target = BlockRef::new("session:1", "block:dst");

    let item = DropItem {
        kind: "file".into(),
        name: Some("a.txt".into()),
        r#ref: Some("never sent".into()),
        ..Default::default()
    };
    let wanted = dnd::drop(&client, &target, None, vec![item]).await.unwrap();
    assert_eq!(wanted[0].r#ref, "drop:7");
    assert_eq!(dropped.lock().unwrap()[0], json!({"items": [{"kind": "file", "name": "a.txt"}]}));
    let sending = tokio::spawn({
        let (client, target) = (client.clone(), target.clone());
        async move { dnd::send(&client, &target, "drop:7", TAR).await }
    });
    let sink = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    tokio::time::timeout(T, sink.wait_client_finished()).await.unwrap();
    sink.end(1000, "");
    tokio::time::timeout(T, sending).await.unwrap().unwrap().unwrap();
    assert_eq!(sink.received_from_client(), TAR);
    assert_requests_valid(&server);
}

#[tokio::test]
async fn the_mock_honors_a_requested_channel_nonce() {
    let server = MockServer::start().await;
    let mut streams = server.serve_terminal_streams();
    let client = server.client().await.unwrap();
    let connect = |nonce: Option<&str>| api::data::Connect {
        session_id: "session:1".into(),
        block_id: "block:1".into(),
        data_ref_id: "terminal".into(),
        subprotocol: None,
        channel_nonce: nonce.map(str::to_owned),
    };
    client.call(connect(Some("77"))).await.unwrap();
    assert_eq!(streams.recv().await.unwrap().nonce(), 77);
    client.call(connect(None)).await.unwrap();
    assert_ne!(streams.recv().await.unwrap().nonce(), 77);
    let err = client.call(connect(Some("0"))).await.unwrap_err();
    assert_eq!(err.code(), Some(&ErrorCode::BadRequest));
}

#[tokio::test]
async fn drop_text_inlines_small_text_and_streams_large_text() {
    let server = MockServer::start().await;
    describe(&server, &[("block:dst", "com.superlogical.terminal", "h1")]);
    let dropped = Arc::new(Mutex::new(Vec::new()));
    let dropped_cb = dropped.clone();
    server.on("com.superlogical.terminal.drop", move |p| {
        dropped_cb.lock().unwrap().push(p["args"].clone());
        let has_inline = p["args"]["items"][0].get("data").is_some();
        if has_inline { Ok(json!({})) } else { Ok(json!({"send": [{"item": 0, "ref": "drop:text"}]})) }
    });
    let mut streams = server.serve_terminal_streams();
    let client = server.client().await.unwrap();
    let target = BlockRef::new("session:1", "block:dst");

    // Small text goes inline as base64 without opening a data connection.
    dnd::drop_text(&client, &target, None, "hello").await.unwrap();
    assert_eq!(
        dropped.lock().unwrap()[0],
        json!({"items": [{"kind": "data", "mime": "text/plain", "size": 5, "data": "aGVsbG8="}]})
    );
    assert!(server.requests().iter().all(|r| r.method != "data.connect"));

    // Text larger than 64 KiB omits inline data and streams a tar archive over bytes.v1.
    let big = "x".repeat(70_000);
    let dropping = tokio::spawn({
        let (client, target, big) = (client.clone(), target.clone(), big.clone());
        async move { dnd::drop_text(&client, &target, None, &big).await }
    });
    let sink = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    tokio::time::timeout(T, sink.wait_client_finished()).await.unwrap();
    sink.end(1000, "");
    tokio::time::timeout(T, dropping).await.unwrap().unwrap().unwrap();
    let received = sink.received_from_client();
    assert!(received.len() >= 512 + big.len() + 1024);
    assert_eq!(&received[257..263], b"ustar\0");
    assert_eq!(&received[512..512 + big.len()], big.as_bytes());
    assert_eq!(dropped.lock().unwrap()[1], json!({"items": [{"kind": "data", "mime": "text/plain", "size": 70_000}]}));
    assert_requests_valid(&server);
}

#[tokio::test]
async fn large_terminal_paste_falls_back_to_text_drop() {
    let server = MockServer::start().await;
    server.set_max_message_bytes(65_536);
    server.on("com.superlogical.terminal.drop", |p| {
        assert_eq!(p["args"], json!({"items": [{"kind": "data", "mime": "text/plain", "size": 80_000}]}));
        Ok(json!({"send": [{"item": 0, "ref": "drop:paste"}]}))
    });
    let mut streams = server.serve_terminal_streams();
    let client = server.client().await.unwrap();
    let term = Terminal::new(client, BlockRef::new("session:1", "block:1"));

    let big = "p".repeat(80_000);
    let pasting = tokio::spawn({
        let (term, big) = (term.clone(), big.clone());
        async move { term.paste(big).await }
    });
    let sink = tokio::time::timeout(T, streams.recv()).await.unwrap().unwrap();
    tokio::time::timeout(T, sink.wait_client_finished()).await.unwrap();
    sink.end(1000, "");
    tokio::time::timeout(T, pasting).await.unwrap().unwrap().unwrap();
    let received = sink.received_from_client();
    assert_eq!(&received[257..263], b"ustar\0");
    assert_eq!(&received[512..512 + big.len()], big.as_bytes());
    assert_requests_valid(&server);
}
