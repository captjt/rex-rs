# Maintaining rex-rs

Most of this crate is generated from a running Rex server, so keeping up with Rex releases is
mostly mechanical. This page explains what is generated, what is written by hand, and how to
update for a new release.

## Layout

```
crates/rex/
  schema/              snapshot of one Rex server's API (committed)
    api-help.json        GET /api/help: every method and block method, with JSON Schemas
    block-creators.json  block_creator.list: block events and flavor options
    llms.txt             GET /llms.txt: the server's API reference
    llms-derived.json    events and ordered methods, parsed from llms.txt
    source.json          the Rex version and API revision of the snapshot
  src/api/             GENERATED from schema/ — never edit by hand
  src/*.rs, src/data/  hand-written: connection, protocols, helpers
  tests/
    contract.rs        server examples vs generated types
    control.rs data.rs mock-server tests of the protocols
    live.rs            against a real server (REX_LIVE=1)
xtask/                 the fetcher and generator (`cargo xtask …`)
```

`xtask` deliberately doesn't depend on the library, so it still builds when the generated code
doesn't.

## Updating for a new Rex release

1. Run the new Rex release locally (or point `REX_SERVER` at it).
2. `cargo xtask fetch`. It snapshots the API, regenerates `src/api`, and prints what changed:
   methods, block methods, events, block events, flavors, and ordered methods that were added,
   removed, or changed shape.
3. `cargo test`. The contract tests run every example the server publishes through the new types.
4. `REX_LIVE=1 cargo test --test live -- --test-threads=1`. This decodes real results from the
   server, runs terminals, moves files both ways, and forwards TCP both ways.
5. Check the hand-written layers against the changes (see below).
6. Add the summary from step 2 to `CHANGELOG.md` and bump the version. A change to a generated
   type is a breaking change, so in 0.x it's a minor version bump.

`cargo xtask diff OLD_SCHEMA_DIR` prints the same summary between any two snapshots, such as
one from an earlier release.

## When the generator fails

The generator fails rather than guess when a schema has something it doesn't understand, so a
new kind of change shows up at step 2 rather than at runtime. In `xtask/src/codegen.rs`:

- `OVERRIDES` gives hand-written types to fields the server leaves untyped (window layouts, and
  the shell flavor's `env`). If the server moves one of these fields, the generator names the
  stale entry.
- `SHARED_NAMES` renames types that are shared between methods. Without an entry, a shared type
  is named after the field it most often appears under. A stale entry is an error.
- The event parser in `xtask/src/llms.rs` reads the event reference out of `llms.txt`. If the
  reference's format changes, it stops at the line it can't read.

Shape rules the generator follows:

- A method `a.b.c` gets a params struct `api::a::b::C` and a module `api::a::b::c` for its
  `Output` and nested types. Block methods go under the creator's short name
  (`api::terminal::Write`).
- An object or enum shape that appears under two or more methods or events is generated once in
  `api::types`.
- Fields that may be left out or null become `Option`. Lists and maps that may be null become
  empty collections.
- String enums get an `Unknown(String)` variant, and event enums an `Other` variant, so values a
  newer server adds never fail to decode.

## Hand-written parts to check against a release

| If the release changes… | Check |
| --- | --- |
| the hello or welcome (`## The Control Connection` in `llms.txt`) | `src/client.rs` |
| error codes (`### Errors`) | `ErrorCode` in `src/error.rs` |
| data handshakes or close codes (`## Data Connections`) | `src/data/codec.rs`, `src/data/stream.rs` |
| the terminal stream's Rex messages (`### The Terminal Stream`) | `src/data/terminal.rs` |
| window layouts | `src/layout.rs` |
| `rex.data.bytes.v1` (file transfers, tunnels) | `src/data/bytes.rs`, `src/files.rs`, `src/tunnel.rs` |

The byte stream's framing isn't written out in `llms.txt`; `src/data/bytes.rs` describes it as
the server behaves, and the live tests check it.

The mock server in `src/testing.rs` copies the server's protocol behavior, so update it alongside
these.

## Releasing

Releases publish from GitHub Actions (`.github/workflows/release.yml`) when a version tag is
pushed. The workflow runs the full CI checks, checks that the tag matches the version in
`crates/rex/Cargo.toml` and that `CHANGELOG.md` has a dated section for it, publishes to
crates.io, and creates a GitHub release with that section as its notes.

1. Set `version` in `crates/rex/Cargo.toml`, and give the version's `CHANGELOG.md` section a date
   in place of `(unreleased)`, such as `## 0.2.0 (2027-01-15)`.
2. Commit, push, and wait for CI to pass on `main`.
3. Tag and push the tag:
   ```sh
   git tag v0.2.0 && git push origin v0.2.0
   ```

Publishing runs in the `release` environment, which accepts only `v*` tags.

### Authentication

The workflow authenticates with crates.io trusted publishing, so no token is stored. crates.io
only allows trusted publishing for a crate that already exists, so the first release used a
token instead:

1. On crates.io, create an API token with the `publish-new` and `publish-update` scopes.
2. Add it as the `CARGO_REGISTRY_TOKEN` secret of the `release` environment (repository
   Settings → Environments → release).
3. Push the first tag. With the secret present, the workflow publishes with it.
4. On crates.io, open the crate's Settings → Trusted Publishing and add a GitHub publisher:
   owner `captjt`, repository `rex-rs`, workflow `release.yml`, environment `release`.
5. Delete the secret from the environment and revoke the token on crates.io. Later releases use
   trusted publishing.
