# Rust Helper Release Guide

This guide covers the multi-crate Rust release flow for maintainers. Releases
are cut from the `GobbyAI/gobby` monorepo; the legacy `GobbyAI/gobby-cli` repo
holds pre-monorepo release history only.

## Current Release Set

| Crate | Binary | Version | Tag | Publishes? |
|---|---|---:|---|---|
| `gobby-core` | n/a | `0.10.0` | `gobby-core-v0.10.0` | crates.io only |
| `gobby-code` | `gcode` | `1.8.0` | `gcode-v1.8.0` | crates.io + GitHub binaries |
| `gobby-daemon` | `gdaemon` | `0.4.0` | `gdaemon-v0.4.0` | GitHub binaries and signed Unix node bundles |
| `gobby-hooks` | `ghook` | `0.9.0` | `ghook-v0.9.0` | crates.io + GitHub binaries |
| `gobby-terminal` | `gterm` | `0.1.0` | `gterm-v0.1.0` | crates.io + GitHub binaries (four Stage-0 triples) |
| `gobby-client` | `gclient` | `0.1.0` | `gclient-v0.1.0` | crates.io + GitHub binaries (four Stage-0 triples) |
| `gobby-mcp` | `gmcp` | `0.1.1` | `gmcp-v0.1.1` | crates.io + GitHub binaries (six targets) |

## Version Rules

- Bump only crates whose shipped behavior, public API, or release artifacts
  changed.
- `gobby-core` is pre-1.0. A minor bump is breaking under Cargo semver, so every
  active consumer crate's `gobby-core` path dependency must move its explicit
  `version` in the same release. crates.io rejects path dependencies without
  a `version` field, so never drop it.
- Keep tag prefixes aligned with the package release contract: `gcode-v*`,
  `gdaemon-v*`, `ghook-v*`, `gterm-v*`, `gclient-v*`, `gmcp-v*`, and
  `gobby-core-v*`.
- Publish `gobby-terminal` version *V* before tagging `gclient-v*` that
  depends on *V*. `gobby-client` cannot publish until that exact
  `gobby-terminal` version is on crates.io.

## Merge Order

Release prep lands on `0.9.0`. The maintainer creates lightweight release tags
from the promoted `0.9.0` commit after its CI passes. At POST-CLEAN, fast-forward
`main` to the 1.0 commit.

## Tag Order

Read the versions from the release commit's crate manifests. Verify each tag is
absent and push each tag in its own invocation with `git push origin "refs/tags/$tag"`.

1. If crates.io lacks the manifest version of `gobby-core`, push `gobby-core-v*`
   and wait for the crates.io index to expose that version.
2. Push `gcode-v*`, `ghook-v*` and `gmcp-v*`, each separately.
3. Push `gterm-v*` and wait for the crates.io index to expose the exact version
   declared by `gobby-client`.
4. Push `gclient-v*`.
5. After all five member releases have their signed assets on GitHub, push
   `gdaemon-v*`. This workflow verifies the member assets and assembles the node
   bundles.

Before the first tag, validate the crates.io packages locally with
`cargo package --locked -p gobby-core -p gobby-terminal -p gobby-client -p gobby-code -p gobby-hooks -p gobby-mcp`.

If remote tags already exist without a workflow run, inspect their commits,
release state, and published artifacts before choosing a maintainer recovery.
Do not delete or move published tags as routine retry behavior.

GitHub documents the three-tag event limit in its
[push event reference](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#push).

The release workflows verify binary crate tag/version alignment where the
installer expects GitHub assets. `gobby-core` has no binary artifact matrix.

Published crates use the repository `CARGO_REGISTRY_TOKEN` secret via
`cargo publish`, which reads the token from the environment.

## Local Install Check

From the main checkout, use the shared cutover command to build and promote
`gcode`, `gdaemon`, and `ghook` as one coherent set. Start the isolated test hub
and set `GOBBY_SCHEMA_TEST_DATABASE_URL`; candidate catalog preflight requires
this setting, and `DATABASE_URL` alone does not supply it:

```bash
GOBBY_SCHEMA_TEST_DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  uv run --no-sync gobby cutover --path . --wait
~/.gobby/bin/gcode --version
~/.gobby/bin/gdaemon --version
~/.gobby/bin/ghook --version
```

Cutover builds and proves the candidate, then stops the running daemon before
promotion. It signs staged binaries when required, promotes through new inodes,
writes version/install sidecars and the common schema identity pin, verifies
the resolved daemon binary, then starts the daemon. A promotion or verification
failure leaves the daemon stopped; resolve the reported failure, then run
`gobby start`. Coordinate the restart
with active sessions. Do not overwrite installed signed binaries in place or
write identity pins by hand. See the
[cutover reference](cli-commands.md#gobby-cutover).

## Validation

Before tagging, run the focused release checks:

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p gobby-core --all-targets -- -D warnings
cargo clippy -p gobby-core --all-targets --no-default-features -- -D warnings
cargo clippy -p gobby-code -- -D warnings
cargo clippy -p gobby-code --no-default-features -- -D warnings
cargo clippy -p gobby-daemon --all-targets -- -D warnings
cargo clippy -p gobby-daemon --all-targets --no-default-features -- -D warnings
cargo clippy -p gobby-hooks --all-targets -- -D warnings
cargo clippy -p gobby-hooks --all-targets --no-default-features -- -D warnings
cargo nextest run --workspace --no-default-features
cargo test --doc --workspace --no-default-features
cargo nextest run -p gobby-core
cargo test --doc -p gobby-core
cargo nextest run -p gobby-code
cargo test --doc -p gobby-code
cargo nextest run -p gobby-daemon
cargo nextest run -p gobby-hooks
cargo test --doc -p gobby-hooks
cargo build --workspace --no-default-features
cargo build --release -p gobby-code -p gobby-daemon -p gobby-hooks
```

The repository CI still owns cross-target release packaging. Local validation
only proves manifests, lockfile resolution, and native release binaries.

_Last verified: 2026-09-13_
