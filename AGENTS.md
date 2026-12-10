# Working in rex-rs

rex-rs is a Rust client for the Rex server API. Read MAINTAINING.md before changing the
generator or updating for a Rex release.

## Rules

- `crates/rex/src/api/` is generated. Never edit it; change `xtask/` or the schema snapshot and
  run `cargo xtask generate`. CI fails if the two disagree (`cargo xtask check`).
- Write about Rex and this crate only. Code, comments, docs, commit messages, and issues describe
  Rex's capabilities and this crate's purpose. Don't mention or compare to other projects,
  libraries, SDKs, or repositories.
- The server's `llms.txt` (in `crates/rex/schema/`) is the protocol reference. Behavior it doesn't
  document, such as the byte stream's framing, is described in the code where it's handled and
  covered by the live tests.
- Never log reconnect tokens or tickets. `Secret` keeps them out of `Debug` output.

## Checks

```sh
cargo fmt --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo xtask check
REX_LIVE=1 cargo test --test live -- --test-threads=1   # needs a local Rex server
```
