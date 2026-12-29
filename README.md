# rex-rs

[![crates.io](https://img.shields.io/crates/v/rex-rs.svg)](https://crates.io/crates/rex-rs)
[![docs.rs](https://img.shields.io/docsrs/rex-rs)](https://docs.rs/rex-rs)
[![CI](https://github.com/captjt/rex-rs/actions/workflows/ci.yml/badge.svg)](https://github.com/captjt/rex-rs/actions/workflows/ci.yml)
[![MIT license](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/captjt/rex-rs/blob/main/LICENSE)

A Rust client for the Rex server API: sessions, windows and blocks, typed method calls and
events, terminal output streams, file transfers, and TCP tunnels.

```toml
[dependencies]
rex-rs = "0.1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

It runs on Linux and macOS (Apple silicon and Intel). Windows isn't supported.

The library is named `rex`:

```rust,no_run
use rex::{api, layout::Layout, BlockRef, Client, Terminal};
use std::time::Duration;

#[tokio::main]
async fn main() -> rex::Result<()> {
    // Finds the server the way the `rex` CLI does: REX_SERVER, then the default socket.
    let client = Client::builder().name("my-tool").connect().await?;

    let created = client
        .call(api::session::Create {
            label: Some("work".into()),
            initial_windows: vec![api::session::create::InitialWindow { window_label: None, layout: Layout::shell() }],
            ..Default::default()
        })
        .await?;
    client.attach(&created.session_id).await?;

    let term = Terminal::new(client.clone(), BlockRef::new(&created.session_id, &created.initial_windows[0].block_ids[0]));
    term.send_line("cargo --version").await?;
    let screen = term.wait_for_text("cargo ", Duration::from_secs(10)).await?;
    println!("{screen}");
    Ok(())
}
```

`cargo run --example quickstart` runs a complete version against your local server and cleans up
after itself.

## Examples

Each example creates its own session, runs against `REX_SERVER` or the default socket, and cleans
up after itself:

| Example | What it shows |
| --- | --- |
| [`quickstart`](https://github.com/captjt/rex-rs/blob/main/crates/rex/examples/quickstart.rs) | Connect, create a session, watch a terminal stream, run a command. |
| [`terminal_input`](https://github.com/captjt/rex-rs/blob/main/crates/rex/examples/terminal_input.rs) | Atomic `Terminal::input` (`InputPart`), `submit`, `interrupt`, and driving non-terminal blocks with a terminal UI. |
| [`file_browser`](https://github.com/captjt/rex-rs/blob/main/crates/rex/examples/file_browser.rs) | Drive `FileBrowser`: select, filter, show hidden files, rename, navigate folders, press keys, and list shortcuts. |
| [`file_viewer`](https://github.com/captjt/rex-rs/blob/main/crates/rex/examples/file_viewer.rs) | Open files with `Client::open_items` and drive `Viewer`: switch views (including hex), toggle options, scroll, filter, and step into folders. |
| [`drag_and_drop`](https://github.com/captjt/rex-rs/blob/main/crates/rex/examples/drag_and_drop.rs) | Drag from a file browser into a terminal (path and `copy_content` tar relay), inline `dnd::drop_text`, and >1 MiB `Terminal::paste`. |
| [`plugin_blocks`](https://github.com/captjt/rex-rs/blob/main/crates/rex/examples/plugin_blocks.rs) | Discover creators, flavors, actions, default keys, plugins and hosts; create dynamic flavors (`new_block_flavor`, `Layout::options`); wait for availability; restart a local plugin. |
| [`watch_blocks`](https://github.com/captjt/rex-rs/blob/main/crates/rex/examples/watch_blocks.rs) | Subscribe to 1.1 block and plugin events, decode typed block events, create an audio block, and step back with `server.focus_history.reverse`. |

## What's in it

| Module | What it does |
| --- | --- |
| [`rex::api`](https://github.com/captjt/rex-rs/tree/main/crates/rex/src/api) | A typed params struct and result type for every method, block method, event, and flavor option the server describes. Generated from the server's own schema. |
| `rex::Client` | The control connection: typed calls, raw calls, events with sequence numbers, reconnecting. |
| `rex::blocks` | Create a block from a built-in or plugin flavor, on this server or one of its hosts; list block creators and restart local plugins; describe a block; wait out a block plugin that's down. |
| `rex::layout` | Window layouts: trees of blocks and splits for `session.create`, `session.new_window`, `session.new_split` and `session.new_layer`. |
| `rex::Terminal` | Drive one terminal, or another block with a terminal interface, such as a file browser or a plugin's block: type, paste, and press keys in one write, read the screen, wait for text, a line, quiet, or the program's exit. |
| `rex::data` | Data connections: the terminal stream (with Rex's own messages split out), which terminals, file viewers and file browsers serve, and byte streams. Streams resume after a dropped connection without losing or repeating bytes. |
| `rex::files` | Download and upload single files through a terminal, or files and directories as tar archives through a filesystem block. Drive a file browser: move through folders, select, filter, rename and open items, and drag files out of it. |
| `rex::open` | Open files and directories in the block that suits their type, and drive a file viewer: switch views, scroll, filter, navigate lists and folders, and toggle display options. |
| `rex::dnd` | Drag and drop between blocks, or drop plain text: from a file browser into a terminal or a viewer, with paths on one machine and content streamed across machines. |
| `rex::tunnel` | Forward TCP connections through the server in either direction. |
| `rex::testing` | An in-process mock server for tests (feature `testing`). |

### Calling methods

Every method is a struct that implements `rex::Method`, named after the method:
`session.view` is `api::session::View`, and its result is `api::session::view::Output`.

```rust,no_run
async fn print_windows(client: &rex::Client, session_id: &str) -> rex::Result<()> {
    let view = client.call(rex::api::session::View { session_id: session_id.into() }).await?;
    for window in &view.windows {
        println!("{:?}", window.label);
    }
    Ok(())
}
```

Block methods work the same way through `call_block`, with the block named by a `BlockRef`:

```rust,no_run
use rex::api::terminal;

async fn list_files(client: &rex::Client, block: &rex::BlockRef) -> rex::Result<String> {
    client.call_block(block, terminal::Write { data: "ls\n".into() }).await?;
    Ok(client.call_block(block, terminal::Format::default()).await?.content)
}
```

Each type's documentation is the server's own description of the method or field, with its
notes and examples. Shapes used by more than one method, such as a session's view, live in
`api::types`. `Client::call_raw` takes any method name and JSON, for anything newer than the
generated types.

A connection must attach to a session (`client.attach(session_id)`) before it calls methods that
name that session, opens its blocks' output streams, or owns its blocks.

### Events

```rust,no_run
use rex::api::events::{ServerEvent, SessionEvent};

async fn watch(client: &rex::Client, session_id: &str) -> rex::Result<()> {
    let mut events = client.events(); // subscribe before the call whose effects you want to see
    client.attach(session_id).await?;
    loop {
        let e = events.recv().await?;
        if let ServerEvent::Session(env) = &e.event {
            if let SessionEvent::BlockEvent(block_event) = &env.event {
                println!("{} {:?}", e.seq, block_event.decode()); // typed by the block's creator
            }
        }
    }
}
```

Events carry the connection's `seq`, and `call_with_seq` returns the `seq` a result already
includes, so results and events combine without gaps or double counting. A subscriber that falls
too far behind gets `Error::EventsLost` rather than silently missing events. Events and enum
values this crate doesn't know are kept (as `Other` and `Unknown`) rather than dropped.

### Errors and connection loss

Server errors keep their `code` and `status` (`err.code()`, `err.is_not_found()`,
`err.is_retryable()`). If the connection drops, every waiting call fails with
`Error::ConnectionLost`: the server may or may not have run those requests, so check the state
before sending them again. `client.reconnect()` continues the same client, keeping its ID and
attachments, if the server still holds it.

## API revisions

Rex numbers every change to its API with a revision. This crate's types are generated from one
revision (`rex::api::API_REVISION`), and the client asks the server for exactly that one. A newer
server translates its messages to that revision, so it keeps working unchanged. An older server
that doesn't speak it is refused with `Error::NoCommonRevision`.
`client.server_api_revision()` tells you whether the server is newer.

[COMPATIBILITY.md](https://github.com/captjt/rex-rs/blob/main/COMPATIBILITY.md) lists the Rex
releases each rex-rs release has been tested against.

## Features

- `tls`: `wss://` and `https://` servers, such as a server reached over its Tailscale address.
- `testing`: `rex::testing::MockServer`, a scriptable in-process server speaking the real control
  and data protocols, for testing code that uses this crate without a running Rex server.

## Testing

```sh
cargo test                                               # unit, contract, and mock-server tests
REX_LIVE=1 cargo test --test live -- --test-threads=1    # against your local Rex server
```

Contract tests decode every request and response example the server publishes through the
generated types, and check encoded arguments against the method's JSON Schema. The live tests
create their own sessions and destroy them afterwards.

## Updating for a new Rex release

The schema snapshot in `crates/rex/schema` and the generated code in `crates/rex/src/api` come
from a running server. With the new release running locally:

```sh
cargo xtask compat    # does the current release still work with it? records the result
cargo xtask fetch     # snapshot the API, regenerate, and print what changed
cargo test
REX_LIVE=1 cargo test --test live -- --test-threads=1
```

[MAINTAINING.md](https://github.com/captjt/rex-rs/blob/main/MAINTAINING.md) has the details.

## License

MIT
