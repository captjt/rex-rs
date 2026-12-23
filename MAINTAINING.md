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

`.github/workflows/rex-updates.yml` checks Rex's stable and preview channels daily (see "Rex
previews" below). It does two things:

- **Tests the crate on `main` against every build the channel ships now**: the newest server for
  macOS and for Linux, and the server inside the newest Rex.app, which is often older than the
  newest server. Server archives must match the release list's checksum, and macOS builds must be
  signed by Rex's developer team, except standalone 1.0 servers, which Rex didn't sign. Each runs
  isolated. If the crate doesn't work with one, the run opens an issue labeled `rex-update` and
  `breaking`, or comments on the issue that server version already has.
- **Watches for new APIs.** When the newest server is a version this crate isn't generated from, it
  opens an issue labeled `rex-update`, plus `breaking` if the crate doesn't work with it or
  `api-changes` if the API changed. The issue lists the API changes, says whether the regenerated
  crate passes the tests, and links the run, whose artifact holds the regenerated snapshot and
  code.

It tests servers, not the apps themselves, because the crate connects only to servers. Run it by
hand with `gh workflow run rex-updates.yml -f force=true -f dry_run=true` to see the issue it would
open without opening it; add `-f channel=preview` for the preview channel.

Then, with the new release running locally:

1. Run the new Rex release locally (or point `REX_SERVER` at it).
2. `cargo xtask compat`, before regenerating. It checks whether the released crate still works
   with the new server, and records the answer in `COMPATIBILITY.md` (see below).
3. `cargo xtask fetch`. It snapshots the API, regenerates `src/api`, and prints what changed:
   methods, block methods, events, block events, flavors, and ordered methods that were added,
   removed, or changed shape.
4. `cargo test`. The contract tests run every example the server publishes through the new types.
5. `REX_LIVE=1 cargo test --test live -- --test-threads=1`. This decodes real results from the
   server, runs terminals, moves files both ways, and forwards TCP both ways.
6. Check the hand-written layers against the changes (see below).
7. Run `cargo xtask compat` again, so the matrix records the regenerated crate too.
8. Add the summary from step 3 to `CHANGELOG.md` and bump the version. A change to a generated
   type is a breaking change, so in 0.x it's a minor version bump.

### Rex previews

Rex publishes server previews before they're stable, and before Rex.app bundles them. The update
watcher reads their release list too, and labels those issues `preview`. Follow a preview on a
branch named for the release, such as `rex-1.1`: run the steps above with
`cargo xtask compat --rex PATH` and `cargo xtask fetch --rex PATH`, so they use an isolated server
instead of your own sessions. `PATH` is the `rex` program from Rex.app on the preview channel, or
from the archive the issue links when Rex.app doesn't bundle the preview yet.

Don't release from a preview branch as an ordinary version. The crate requires its own API
revision, so a crate generated from a preview refuses every server on the stable release. Merge
the branch to `main` once the release is stable, after fetching from the stable build.

## Compatibility matrix

`COMPATIBILITY.md` is generated from `compat/results.json` by `cargo xtask compat`. Each row is
one Rex release tested with one rex-rs version:

- **Handshake.** The crate speaks exactly one API revision (`rex::api::API_REVISION`). The
  server's welcome says which revisions it speaks; if that range leaves out the crate's, the
  server refuses and the row is marked incompatible. This is the signal that a Rex release breaks
  the crate.
- **Live tests.** `tests/live.rs` runs against the server.
- **API drift.** How the server's API differs from the snapshot. On a newer server this is what
  regenerating would add, not breakage.

```sh
cargo xtask compat                          # the running server
cargo xtask compat --rex /path/to/rex       # a Rex binary, started isolated and stopped after
cargo xtask compat --server ADDR --no-live  # handshake and drift only
cargo xtask compat --render                 # rewrite COMPATIBILITY.md from results.json
```

`--rex` starts the binary with `rex server run` on its own socket and state directory with an
empty config and no restored sessions, so it touches nothing of yours. On macOS, Rex.app keeps
its server builds under `~/Library/Application Support/com.superlogical.rex/RexServer/Versions/`.
The command exits with an error if any server is incompatible or fails a live test.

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
pushed. The workflow runs the CI checks, checks that the tag matches the version in
`crates/rex/Cargo.toml`, that `CHANGELOG.md` has a dated section for it, and that the version passed
the live tests on macOS (see below), then publishes to
crates.io, and creates a GitHub release with that section as its notes.

1. Set `version` in `crates/rex/Cargo.toml`, and give the version's `CHANGELOG.md` section a date
   in place of `(unreleased)`, such as `## 0.2.0 (2027-01-15)`.
2. On a Mac with Rex running, run `cargo xtask compat`. It runs the live tests against the real
   server and records the result for the new version. The release workflow refuses to publish
   without a passing macOS result for the version.
3. Commit (including `compat/results.json` and `COMPATIBILITY.md`), push, and wait for CI to pass
   on `main`.
4. Tag and push the tag:
   ```sh
   git tag v0.2.0 && git push origin v0.2.0
   ```

Publishing runs in the `release` environment, which accepts only `v*` tags.

### macOS

Apple silicon and Intel Macs are both supported, and CI covers both on GitHub's machines:

- **Every push and pull request, Intel:** the full test suite on `macos-15-intel`, plus a build of
  everything, tests included, for `aarch64-apple-darwin`, so an Apple silicon build failure is
  caught on the pool that reliably gets a runner.
- **Every push to `main` and pull request, Apple silicon:** the full test suite on `macos-latest`
  and `macos-15` (`.github/workflows/macos-arm64.yml`), also weekly and on demand
  (`gh workflow run macos-arm64.yml`). GitHub's Apple silicon pools are sometimes out of
  capacity, and a job that never gets a runner is cancelled;
  `.github/workflows/macos-arm64-retry.yml` re-runs those, up to three attempts. A job that ran
  and failed is never retried.

A release is gated on macOS by the compatibility matrix instead: the workflow publishes only if
`compat/results.json` has a macOS result for the version with every live test passing. That
result comes from `cargo xtask compat` on a Mac, which tests against a real Rex server rather than
the mock.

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
