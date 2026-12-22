# Changelog

## 0.2.0 (unreleased)

Generated from Rex 1.1.0-preview.2 (API revision 64). A server must speak revision 64, so this
version doesn't connect to Rex 1.0.1; use 0.1 with it.

- New blocks: file browsers (`com.superlogical.fs.browser`), file viewers
  (`com.superlogical.viewer.file`), and audio microphones and speakers
  (`com.superlogical.audio.microphone` and `.speaker`), with typed methods and events.
- New methods, including `session.open_items` (open files in the block that suits their type),
  `server.plugin_restart`, `terminal.input`, drag and drop on file, terminal and viewer blocks,
  `fs.selected`, `viewer.open`, and `audio.status`.
- New events for block plugins and block availability. `block_created` and `block_closed` name
  the block's creator, flavor, label, and host, and say what UI the block presents.
- `session.new_block` can run a block on another host.
- `ErrorCode::BlockUnavailable`, for calls on a block whose plugin is down.
- `Terminal::input` sends text, pastes, and key presses in one write; `paste`, `press`, and
  `submit` build on it. `send_line` and `interrupt` press Enter and Ctrl-C through it, encoded
  for the program's keyboard modes.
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
