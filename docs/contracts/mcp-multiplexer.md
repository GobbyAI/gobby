# External MCP multiplexer

The daemon's client for external MCP servers. `crates/gdaemon/src/mcp_client/` owns it:
`mod.rs` holds the connection `Pool`, `wire.rs` the serde types it shares with its callers and,
later, node commands, `launch_env.rs` a stdio server's launch environment, and `stdio.rs` the
stdio launch. Nothing activates the pool yet; the hub
backend and the node commands that use it arrive in later steps of
`.gobby/plans/external-mcp-transport-multiplexer.md`.

## Rust surface

`Pool` is one concrete type.

| Item | Behavior |
| --- | --- |
| `Pool::new(PoolConfig) -> Pool` | An empty pool. `PoolConfig::default()` is the production policy. |
| `Pool::request(McpRequest) -> McpReply` | Runs one request under its `call_id` and its whole budget, connect included. Every outcome is an `McpReply`. |
| `Pool::cancel(call_id) -> bool` | True when it reached a registered call. An unknown `call_id` leaves a tombstone and answers false; a duplicate or late cancel changes nothing. |
| `Pool::disconnect(Option<&str>)` | Closes one server's connection, or every connection for `None`. A connect in progress to that server finishes first and is closed too. The next request reconnects. |
| `Pool::status() -> Vec<ConnectionStatus>` | Every server the pool has tried, ordered by id: `server_id`, `transport`, `connected`, `in_flight` and `failed_connects`. It carries no spec value. |
| `Pool::shutdown()` | Refuses every later request and connect with `invalid_request`, closes every connection and stops every server process. It returns only after every connect that was in progress has finished and its server process has stopped. |

`PoolConfig` is the timing seam: `connect_retry_delays`, `circuit_threshold`,
`circuit_window`, `idle_timeout`, `tombstone_ttl` and `tombstone_cap`. It also names the
stdio supervision paths (see [Stdio children](#stdio-children)): `watchdog_host`, by default this
process's executable (`/proc/self/exe` on Linux), and `server_log`, by default
`<gobby_home>/logs/mcp-servers.log`.

## Wire types

`ServerSpec` is always fully resolved: secret references and OAuth tokens are already values.

| Field | Meaning |
| --- | --- |
| `id` | The server row's UUID. The pool keys its connection by it. |
| `transport` | `stdio`, `http` or `sse`. |
| `command`, `args`, `env` | The stdio program, its arguments and its whole environment. |
| `runtime_hook` | Reserved for the stdio launch environment. |
| `url`, `headers` | The HTTP or SSE endpoint and its request headers. |
| `connect_timeout_ms` | The budget for one connect, retries included. |

`McpRequest` is `{call_id, op, server, tool, arguments, uri, timeout_ms}`. `op` is
`list_tools`, `call_tool` or `read_resource`; `call_tool` needs `tool` and takes `arguments`,
and `read_resource` needs `uri`. `timeout_ms` is the whole budget.

`McpReply` serializes as `{"ok": true, "result": .., "connected": ..}` or
`{"ok": false, "error": {..}}`. `result` is the upstream result object unchanged, and
`connected` says whether the pool still holds a live connection once the reply is made.

`McpError` is `{code, message}` plus the optional `recovery_in_ms`, `www_authenticate`,
`rpc_code` and `data`.

| Code | When |
| --- | --- |
| `invalid_request` | The request is malformed, its `call_id` is already in flight, its transport is not available yet (`http` and `sse` until their step lands), or the pool is shut down. |
| `connect_failed` | Every connect attempt failed, or the spec's `connect_timeout_ms` ran out first. |
| `circuit_open` | The server's circuit is open. `recovery_in_ms` says how long until the half-open probe. |
| `unauthorized` | The server refused the credentials; `www_authenticate` carries its challenge when present. Reserved for the HTTP transports. |
| `timeout` | The request's budget ran out. A `timeout_ms` of 0 answers it before any connect. |
| `cancelled` | `Pool::cancel` named the call, before or during it. |
| `transport_closed` | The connection failed after the request was written, or failed again on the one reconnect. |
| `server_error` | The server answered a JSON-RPC error. `rpc_code`, `message` and `data` are the upstream values unchanged; the pool does not clean them. |
| `result_too_large` | The result exceeds the caller's bound. Reserved for the hub backend, which sets the bound. |

The hand-written `Debug` impls print header names, env keys, argument keys and the presence of a
URL or URI. They never print a header value, an env value, an argument value, a URL or a URI.

## Pool policy

- **Keying.** A connection is keyed by server id. Its fingerprint is the SHA-256 of the spec's
  canonical JSON; a request whose fingerprint differs replaces the pooled connection.
- **Concurrency.** Requests on one connection run concurrently under JSON-RPC ids. One connect
  runs per server at a time; requests that arrive meanwhile wait for it, still under their own
  cancel and deadline. Every connect and every close of a server's connection (replacement,
  idle close, `disconnect` and `shutdown`) runs under that server's connect gate, so no
  connection is published after `shutdown` has drained its server. A replaced connection
  closes in a task that holds the gate; the replacing request waits for the gate under its own
  cancel and deadline, so it never outlives its budget waiting on the old process.
- **Connect retry.** A connect makes up to four attempts: the first, then retries after 1, 2
  and 4 seconds. Each failed attempt is counted in `failed_connects` before the retry wait
  starts. A connect that succeeds resets the count. No attempt starts once the request's
  budget or the spec's connect budget is spent.
- **Circuit.** Three consecutive failed connects open the circuit for 30 seconds, and requests
  answer `circuit_open` meanwhile. After the window one half-open probe makes a single attempt:
  success closes the circuit, failure opens it again.
- **Idle close.** A connection with no request in flight closes after 300 seconds without one.
  There are no health pings.
- **No replay.** A connection found closed before the request is written reconnects once. A
  failure after the write answers `transport_closed` and never replays the request.
- **Deadline and cancel.** A request that reaches its deadline, or is cancelled, while upstream
  sends `notifications/cancelled` and answers `timeout` or `cancelled`. The notification is sent
  in the background, so the answer never waits on it. The deadline and cancel are checked again
  immediately before the write, and the submission itself is bounded by both, which take
  priority over a submission that becomes ready at the same moment; a submission cut
  short queued nothing, so it is never replayed or half-sent.

## Call registry

- A request registers its `call_id` on entry, before connect and retry, and checks for a cancel
  again immediately before the upstream write. Completion removes the entry.
- A cancel for an unknown `call_id` leaves a tombstone that expires after 600 seconds. At most
  4,096 tombstones are kept, the oldest evicted first. A request that finds its tombstone
  answers `cancelled` without contacting the server.

## Stdio children

`stdio.rs` launches the command, args and environment that `launch_env::prepare` gives (see
[Launch environment](#launch-environment)) through `gobby_core::child::OwnedChild`. No daemon
variable reaches the child beyond the inherited ones listed there. Stopping runs the graceful
ladder: SIGTERM with 5 seconds to exit, then SIGKILL with 5 seconds to be reaped. A launch
failure carries no detail, because launch errors can name spec values.

- Supervision. A child launches with `OwnerLoss::ReapTree`, under gobby-core's private child
  watchdog, which `PoolConfig::watchdog_host` hosts as `<host> --child-watchdog <endpoint>`.
  `gdaemon`'s `main` dispatches it first. Disconnect, idle close and `shutdown` stop the
  server's whole process group, grandchildren included. When the pool's process dies, even by
  SIGKILL, the watchdog stops the group with the same ladder. Windows uses gobby-core's Windows
  watchdog path; its runtime proof belongs to the 1.0 Windows work. An empty or unresolvable
  host fails the connect, so no server runs unsupervised. On macOS, after a promote the host path
  holds the new binary, so a launch depends on the watchdog wire version matching across that
  promote until the daemon restarts.
- Server log. On Unix, stderr is appended to `PoolConfig::server_log`. The log's directory must be
  a real directory owned by the daemon's user. One that group or others can write is refused; any
  other is set to 0700 before the log is opened, and a missing one is created 0700 below an
  existing parent. The launch does not check the directories above it. The live caller must admit
  the Gobby home as trusted (owned by the daemon's user, writable by no one else, under trusted
  ancestors) before it creates the pool. A missing log is created mode 0600. An existing one must
  be a regular file owned by that user with one link and no group or other permission, checked on
  the open descriptor. A log others could read is refused, because a mode change revokes no
  handle they already hold. The open never blocks, so a FIFO is refused. A log that cannot be opened or is refused fails the
  launch. On other platforms stderr is discarded until an equivalent owner-only check exists. A
  server's stderr is untrusted output and may carry resolved env values, which is why the log is
  owner-only and is never copied into the daemon's own logs. The order is `prepare`, then the log
  open, then the spawn, so a refused runtime hook starts no process and opens no log.

## Launch environment

`launch_env.rs` ports Python's stdio transport (`src/gobby/mcp_proxy/transports/stdio.py`). Its
public items are `Host` (the environment, home and filesystem root a launch reads), `expand`,
`runtime_args` and `prepare`. `stdio.rs` calls `prepare` with `Host::current()`, off the async
workers. The launch runs in this order:

1. The runtime hook runs first, on the literal args. `chrome_executable_path` removes every
   `--executable-path` flag, as `--executable-path value` or `--executable-path=value`, then
   appends `--executable-path=<chrome>` when it finds a browser. `loopback_browser` is refused
   with `io::ErrorKind::Unsupported`, before any process starts, so a browser never runs without
   its loopback confinement. Its config becomes declared data in the server definition, owned by
   the server registry; native code names no server package and embeds no example config (AGENTS.md
   rule 16, ruling 47). Any other hook, or none, leaves the args unchanged.
2. `${VAR}` and `${VAR:-default}` expand once in every arg and every spec env value, as
   `utils/env.py::expand_env_variables` does. An empty value counts as unset. An unset variable
   with a default takes the default; with no default it stays literal. Names match
   `[A-Za-z_][A-Za-z0-9_]*`. The command is never expanded.
3. The child's environment holds the MCP SDK's inherited variables `HOME`, `LOGNAME`, `PATH`,
   `SHELL`, `TERM` and `USER` from the daemon, skipping any whose value starts with `()`. The
   expanded spec env is applied over them.
4. When the command is exactly `npx`, `npm_config_prefer_offline=true` is set unless the spec
   env already sets it.

Chrome lookup follows Python's `resolve_chrome_devtools_executable_path`, and the first
existing candidate wins:

1. The variables `GOBBY_CHROME_EXECUTABLE_PATH`, `CHROME_EXECUTABLE_PATH` and
   `PUPPETEER_EXECUTABLE_PATH`, with `~` expanded to the home.
2. On `PATH`, the commands `google-chrome`, `google-chrome-stable`, `chromium`,
   `chromium-browser`, `chrome` and `msedge`.
3. The platform's fixed install paths.
4. The platform's Puppeteer and Playwright cache globs under the home, newest name first.

`prepare` fails only when the command is missing or the hook is refused. A failure is a failed
connect (`connect_failed`), with no detail, and starts no process.
