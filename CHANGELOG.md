# Changelog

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
