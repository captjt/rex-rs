# Changelog

## 0.2.0 (unreleased)

Generated from Rex 1.1.0-preview.4 (API revision 69). A server must speak revision 69, so this
version doesn't connect to Rex 1.0.1; use 0.1 with it.

- New blocks: file browsers (`com.superlogical.fs.browser`), file viewers
  (`com.superlogical.viewer.file`), and audio microphones and speakers
  (`com.superlogical.audio.microphone` and `.speaker`), with typed methods and events.
- New methods, including `session.open_items` (open files in the block that suits their type),
  `server.plugin_restart`, `server.focus_history.reverse`, `server.pairing.admit`,
  `terminal.input`, drag and drop on file, terminal and viewer blocks, `fs.selected`,
  `viewer.open`, `audio.status`, and the file browser's and file viewer's own block actions.
- Block creator metadata now includes each block type's default keys (`keys`) and per-method
  `action` descriptions; `client.keymap` and `client.inspect` report block-scoped key bindings
  (`block_type`) and action keys (`ActionKey`).
- New events for block plugins and block availability. `block_created` and `block_closed` name
  the block's creator, flavor, label, and host, and say what UI the block presents.
- `session.new_block` can run a block on another host.
- New `ErrorCode` variants: `BlockUnavailable` (also retryable via `Error::is_retryable`),
  `PluginNotFound`, `PluginDisabled`, `PluginsNotRunning`, and `BlockedByDevicePolicy`.
- `Endpoint::parse` accepts single-slash `unix:/path/to/socket` addresses alongside `unix://`,
  matching `REX_SERVER` and `--server`.
- `Terminal::input` sends text, pastes, and key presses in one write; `paste`, `press`, and
  `submit` build on it. `send_line` and `interrupt` press Enter and Ctrl-C through it, encoded
  for the program's keyboard modes. `Terminal::paste` falls back to a `text/plain` drop over
  `rex.data.bytes.v1` when a paste exceeds the control frame size limit (up to 2 MB on a
  terminal).
- `Client::new_block` creates a block from a built-in flavor's options, and
  `Client::new_block_flavor` creates a block from any flavor name and JSON options (such as a
  block plugin), with a label and optional host. `Layout::options` sets JSON options on a named
  flavor in a layout. `Client::block_creators` lists creators and flavors (with `Creator::is_plugin`,
  `Creator::is_available`, and `Flavor` UI/drag/drop helpers), `Client::block_info` describes a
  block, `Client::wait_until_available` waits out a block whose plugin is starting or down, and
  `Client::restart_plugin` restarts a local block plugin.
- `rex::open`: `Client::open_items` opens files and directories in the block that suits their
  type, and `Viewer` drives a file viewer: open/show items, switch views (`show_view`,
  `next_view`, `previous_view`, `toggle_hex`), toggle header/inspector/line numbers/navigator/wrap,
  scroll, move through and filter multi-item or archive/folder lists, inspect shortcuts, reload,
  and close.
- `Terminal` drives any block with a terminal interface, not only terminals: file browsers, file
  viewers, and blocks from plugins. It finds the block's creator the first time the block refuses
  a terminal's method, or takes it from `Terminal::with_creator`. `Terminal::call` calls the
  terminal methods that have no helper.
- `rex::files::FileBrowser` drives a file browser: move through folders, select, filter, rename
  and open items, list its shortcuts, and drag files out of it. `FileBrowser::terminal` and
  `Viewer::terminal` read their screens and press their keys.
- `rex::dnd` drags and drops between blocks, and `dnd::drop_text` drops plain text (inline up to
  64 KiB, or streamed over `rex.data.bytes.v1`). On one machine the target gets file paths; across
  machines, or with `Drag::copy_content`, the content is relayed from the source block to the
  target as a tar archive.
- `MockServer::emit_session` sends a session event, and mock data streams use the
  `channel_nonce` that `data.connect` asks for.
- `MockServer::require_attach` refuses calls on a session the client hasn't attached to, as the
  server does, so tests catch a call made before `session.attach`. It's off by default.
- The live tests no longer assume the server shares the test's files or network: they make
  their files through the server, in temporary directories on its machine, and tunnel to
  themselves. That lets them run against a server on another machine, such as in a container.
- Examples for Rex 1.1 features under `crates/rex/examples/`: `terminal_input`, `file_browser`,
  `file_viewer`, `drag_and_drop`, `plugin_blocks`, and `watch_blocks`.
- Breaking: generated types follow the API. `block.close` takes `undoable_for_secs` instead of
  `undoable`; `data::Connect` gains `channel_nonce` and `session::NewBlock` gains `host`.

## 0.1.1 (2026-12-10)

- Connecting through a Unix socket path longer than the platform allows (103 bytes on macOS)
  fails with an error that says so, instead of the operating system's "invalid argument".
- The README states the supported platforms: Linux and macOS, on Apple silicon and Intel.

## 0.1.0 (2026-12-10)

First release, generated from Rex 1.0.1 (API revision 31).

- Typed params and results for every core method and block method, typed server, session and
  block events, and typed flavor options, generated from the server's schema.
- The control connection: typed and raw calls, events with sequence numbers, reconnecting with
  the client's reconnect token, keepalive pings.
- Data connections: terminal output streams with Rex's messages split out, resuming after a
  dropped connection, and byte streams.
- `Terminal` for typing into terminals, reading their screens, and waiting for text, quiet, or
  exit.
- File transfers through terminals and filesystem blocks, and TCP forwarding through tunnel
  blocks.
- `testing::MockServer`, an in-process server for tests.
