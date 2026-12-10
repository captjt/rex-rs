# Contributing

Bug reports, compatibility reports, and pull requests are welcome.

- **A bug:** open an issue with the rex-rs version and the output of
  `rex api call server.version`.
- **A Rex release that behaves differently:** run `cargo xtask compat` with it and open a
  compatibility report with the output. [COMPATIBILITY.md](COMPATIBILITY.md) lists what has been
  tested.
- **A change:** read [MAINTAINING.md](MAINTAINING.md) first. `crates/rex/src/api/` is generated;
  change the generator in `xtask/` instead. Before opening a pull request, run:

  ```sh
  cargo fmt --check
  cargo clippy --workspace --all-targets --all-features -- -D warnings
  cargo test --workspace --all-features
  cargo xtask check
  REX_LIVE=1 cargo test --test live -- --test-threads=1   # with a local Rex server
  ```

Documentation, comments, and commit messages describe Rex and this crate only.
