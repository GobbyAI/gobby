# Worker Protocol Contract

Status: protocol version 1, R0 (gobby#25948). The frozen corpus is
`tests/contracts/worker_protocol.json`. The Python models are in
`src/gobby/worker/protocol.py`, and the guard order is in `src/gobby/worker/facade.py`.
The Rust client is `crates/gdaemon/src/lifecycle/worker_handshake.rs` (dormant under the Python
default; the Rust handshake runs when RUNNER_DEFAULT is Rust).

This contract is private to the daemon and its worker. It is not a public API.

## Transport and encoding

- Every request and every response is UTF-8 JSON bytes, carried in the length-prefixed frames
  described in Transport and framing.
- A request is stored and replayed exactly as a client sends it. Requests are not canonical.
- A response is canonical: `json.dumps(value, separators=(",", ":"), sort_keys=True,
  ensure_ascii=False, allow_nan=False)` encoded as UTF-8.
- Request bytes are read with plain `json.loads`. Duplicate keys and `NaN` are not refused.
  Bytes that are not UTF-8 JSON, or whose top level is not an object, are `invalid_request`.

## Transport and framing

- The channel is one connected Unix socket pair, created by gdaemon for each spawn in Rust mode.
  gdaemon keeps the parent end, which is close-on-exec. The child inherits only the child end. There
  is no listener, socket path or port, so the connection is bound to that one child and is private
  to this machine. The supervisor that spawns workers is built for Unix only, and a marked start
  refuses on Windows.
- Four variables mark a start that serves the channel. Only gdaemon sets them, and only in Rust
  mode, in the same step that creates the descriptors, so a child never sees the marker without
  them:
  - `GOBBY_WORKER_MARKER` is `1`.
  - `GOBBY_WORKER_CHANNEL_FD` names the child end of the connection.
  - `GOBBY_WORKER_CREDENTIAL_FD` names the read end of the credential pipe.
  - `GOBBY_WORKER_FENCING_EPOCH` is the fencing epoch of the lease gdaemon held at the spawn,
    as 1 to 19 ASCII decimal digits in PostgreSQL BIGINT range.
  The Python default spawn sets none of them. Its argv, environment and inherited descriptors are
  unchanged.
- The credential is drawn per spawn: 32 random bytes, encoded as URL-safe base64 without padding
  (43 characters). gdaemon writes it into a pipe and closes the write end before the spawn. The
  read end is inherited and named by `GOBBY_WORKER_CREDENTIAL_FD`. The credential is never in argv
  or in any environment value.
- Python's `take_worker_boot` consumes all four variables before the inherited descriptors are
  sealed. It then checks them in this order:
  - With no marker, the start is an ordinary start and takes no boot.
  - A marker other than `1` refuses the start. So does a marker on Windows.
  - A channel or credential variable that is missing, is not an integer, or does not name an
    inherited descriptor above stderr refuses the start, and the message names the variable.
  - The credential is read to end of stream and its descriptor is closed. A descriptor that cannot
    be read, or a payload that is not UTF-8, refuses the start, and the message names the
    credential variable.
  - A channel descriptor that is closed, or is open but is not a socket, refuses the start before
    the channel is used, and the message names the channel variable.
  - An epoch that is missing, is not 1 to 19 ASCII decimal digits or is over 2^63 - 1 refuses the
    start, and the message names the epoch variable. Such a worker could not fence its own writes.
    The epoch is bound once and is never read from the database instead.
  - Otherwise the start takes the boot, and the channel descriptor stays open for the worker.
  A refusal exits with status 78, and the supervisor treats that exit as sticky.
- A marked start serves the worker facade over the channel and does not construct the full runner.
  The worker-only boot registers no lifecycle phase and no domain op.
- Every frame is a 4-byte unsigned big-endian length followed by that many payload bytes. The
  payload is one request or response envelope. Each request frame gets exactly one reply frame, in
  order.
- A reader checks the length prefix against its limit before it reads or allocates the body.
  - The Python worker refuses a request frame whose prefix is over 16 MiB (16,777,216 bytes) and
    closes the channel. It also refuses to send a reply over 16 MiB and closes the channel. The
    request bounds in Bounds apply to each request once it is read.
  - The Rust client refuses a reply frame whose prefix is over the limit for its command, and
    reports a channel error.
- The Rust client's reply limits are 65,536 bytes for `handshake` and `initialize`, and 16 MiB
  (16,777,216 bytes) for `invoke`. The Python worker sends no reply over its 16 MiB frame limit.
- A stream that ends before a whole prefix or body arrives is end of stream. The Python worker
  closes the channel. The Rust client reports a channel error.
- The Rust client waits at most 60 seconds for a `handshake` reply and at most 300 seconds for an
  `initialize` or `invoke` reply. A reply that misses its deadline is a channel error. A
  recovery invoke has no reply deadline (see Recovery ops).
- Each call makes one exchange. A channel error, an end of stream, a framing error, a reply over
  its limit or a missed deadline is an unknown outcome for that call (see Unknown outcome). The
  client never resends.

## Request envelope

A request is a JSON object with these keys and no others:

| Key | Type | Rule |
|---|---|---|
| `protocol_version` | int | from 1 to 2^64 - 1 (18,446,744,073,709,551,615). A value outside that range is `invalid_request`. A value in range that is not an accepted version is `protocol_mismatch`. |
| `generation` | int | from 1 to 2^64 - 1 (18,446,744,073,709,551,615). Zero or a value outside that range is `invalid_request`. |
| `operation_id` | str | 1 to 128 characters. Convention `"<generation>:<seq>"`, `seq` from 1. |
| `command` | str | `handshake`, `initialize` or `invoke`. Any other string is `unknown_command` once a handshake is bound. Before a handshake it is `not_handshaken` (step 7). |
| `body` | object | default `{}`. Its shape is checked per command. |

Integers are strict: a bool is refused where an int is expected, and a string
`"7"` is refused. Integers are in the wire range `[-2^63, 2^64 - 1]` only (see Bounds). A missing required key or an unknown key is `invalid_request`.

## Response envelope

A response is a JSON object with `protocol_version` (always 1 in R0), `generation`
(int or null), `operation_id` (str or null), and exactly one of:

- `result`: any encoded JSON value. A result of `0`, `false`, `null` or `{}` is a valid result.
- `error`: `{"code": <ErrorCode>, "message": <str>}`. The message is at most 2,048 characters.

Echo rule. `generation` and `operation_id` are echoed only from a parsed request whose own
value passes its own envelope rule (an integer outside the wire range does not). An unknown key does not prevent the echo. An
`operation_id` that cannot be written as UTF-8 (a lone surrogate from a JSON escape) fails
that rule, so it is not echoed and the request is `invalid_request`. A request that is not
parsed (over 16 MiB, or not JSON) is answered with both fields null.

Example, a handshake accepted:

```
{"generation":7,"operation_id":"7:1","protocol_version":1,"result":{"commands":["handshake","initialize","invoke"],"generation":7,"protocol_version":1,"schema_identity":{...}}}
```

## Versioning

- `WORKER_PROTOCOL_VERSION = 1`. `ACCEPTED_PROTOCOL_VERSIONS = (1,)`.
- Changes are additive. A new version adds a corpus block and an accepted entry. Older
  blocks stay in the corpus and are replayed. A version is removed only at S3-DELETE.
- At R0 landing no pinned or retained gdaemon speaks a worker protocol, so the accepted set
  is `{1}`.
- Corpus replay checks that the corpus `versions` list equals the accepted set.

## Generation

- The generation is assigned by the Rust side (`GenerationSource`, starting at 1 and never
  yielding 0). The first handshake binds it.
- A repeated handshake with the bound generation returns the same result and changes no state.
- A handshake or any other command with a different generation is `stale_generation`.
- Generations are sequential integers that start at 1. They are not secret. The
  credential admits a handshake: the handshake checks auth before it compares generations,
  and a refused handshake binds nothing.
- One worker process serves one generation. In Rust mode each spawn draws its generation once,
  and the child serves that generation.

## Credential and handshake

- The handshake body is exactly `{"credential": <non-empty string>}`. Any other shape,
  including an empty string, is `invalid_request`.
- The facade is built with a credential, or with `None`. With `None`, every handshake whose
  body is well formed is refused with `unauthorized`. A malformed body is refused first as
  `invalid_request`, because guard step 6 checks the body before the credential. There is no
  "allow when unconfigured" path.
- The body credential is compared with `hmac.compare_digest`. A mismatch is `unauthorized`
  with the message `credential refused`.
- The credential is never echoed, logged or stored after the comparison. Error text is constant.
  The worker receives the credential only through its own inherited pipe (see Transport and
  framing), never through argv or the environment.
- The handshake result carries `protocol_version`, `generation`, `commands` (sorted:
  `handshake`, `initialize`, `invoke`) and `schema_identity`, which is the release-pinned
  identity `expected_schema_identity()`. The Rust client compares it with the installed
  identity after the commands check. A mismatch is a protocol violation on the `schema_identity`
  field, and it binds no generation.
- Only the handshake carries the credential. `initialize` and `invoke` carry none. After a
  handshake binds, later commands are admitted by the connection itself: the channel is a
  socket pair held by one child, with no listener, path or port (see Transport and framing). No
  per-command credential is sent.
- A handshake whose schema identity cannot be loaded is `op_failed` with the message
  `schema identity unavailable`. It binds no generation, so the next command is
  `not_handshaken`.

## Commands and guard order

The facade applies these steps in order. The first failing step decides the response.

| Step | Check | Failure |
|---|---|---|
| 1 | Request is over 16 MiB (`DOMAIN_OP_MAX_REQUEST_BYTES`). Nothing is parsed. | `invalid_request`, echo null |
| 2 | UTF-8 JSON with an object at the top level | `invalid_request` |
| 3 | Command is `handshake` or `initialize` and the request is over 65,536 bytes (`MAX_REQUEST_BYTES`) | `invalid_request` |
| 4 | Envelope (table above) | `invalid_request` |
| 5 | `protocol_version` is not accepted | `protocol_mismatch` |
| 6 | `handshake`: body shape, then credential, then generation, then the result. The generation binds only after the result is built. | `invalid_request`, `unauthorized`, `stale_generation`, `op_failed` |
| 7 | No handshake bound (any other command, including unknown ones) | `not_handshaken` |
| 8 | Generation differs from the bound generation | `stale_generation` |
| 9 | Command is not `initialize` or `invoke` | `unknown_command` |
| 10 | `initialize`: body is `{"phase": <known phase>}`, with optional strict booleans `check_bundled_content` on `content_refusal` and `sync_bundled` and `import_landed` on `startup_content`; then unusable; then phase order and content ownership | `invalid_request`, `worker_unusable`, `phase_out_of_order` |
| 11 | `invoke`: body is exactly `{"op", "params"}`; then unusable; then not ready; then op lookup; then params; then the op runs, and an op that raises an `Exception` is `op_failed` | `invalid_request`, `worker_unusable`, `not_ready`, `unknown_command`, `op_failed` |

`command` is a plain string at the envelope level, so an unknown command is `unknown_command`,
never `invalid_request`.

## Phases and statuses

Phases run in declaration order. Each phase is one of the five steps of `GobbyRunner.create`.

1. `storage_and_config`
2. `content_refusal`
3. `startup_content`
4. `config_runtime` (includes `configure_build_root`)
5. `runtime_services`

An `initialize` body for `startup_content` may carry `sync_bundled` and `import_landed`,
strict booleans that default to true. `false` skips that phase's bundled content sync or its
landed workflow import; a non-boolean value (null included), or either member on another
phase, is `invalid_request`.

An `initialize` body for `content_refusal` may carry `check_bundled_content`, a strict
boolean that defaults to true. `false` skips the check for that worker generation.
A non-boolean value or this member on another phase is `invalid_request`. After a successful
`content_refusal` with `false`, the worker requires explicit `sync_bundled: false` on
`startup_content`. Otherwise it returns `invalid_request` before doing any work or advancing
the phase. The separate rule delivery disposition step still runs under its existing contract.

When the compiled native publisher owns bundled content, the daemon sends
`check_bundled_content: false` and waits for a successful `content_refusal` result before
publishing. It sends `sync_bundled: false` even if a native content kind reports an error.
Workers that reject the new member fail before native publication or the next phase request.
When Python owns bundled content, the daemon omits `check_bundled_content`.

An `initialize` body for `runtime_services` may carry `native_cron_handlers`, an array
of unique nonempty strings from the daemon's active native owner snapshot. The daemon
omits the member for an empty set. The worker rejects null, non-arrays, invalid elements,
duplicates and this member on another phase before releasing the phase permit. It installs
the set before runtime services can register cron handlers. A `ready` reply for that
request in the same transport generation proves installation.

An `initialize` result has these keys, always present: `phase` (the requested phase),
`status`, `next_phase`, `message` and `error_type`. Under the additive rule of Versioning, a
`storage_and_config` result also carries `install_dir`, a string, whatever its status; no
other phase's result carries it.

| Status | Meaning | `next_phase` | `message` | `error_type` |
|---|---|---|---|---|
| `ready` | the phase completed | the following phase, or null on the last phase | null | null |
| `refused` | the phase raised `StartRefusal`; its rollback succeeded | null | `str(exc)`, at most 2,048 characters | null |
| `failed` | the phase raised another `Exception`, its rollback failed, or `create` parked out of order | null | `str(exc)`, `rollback failed: ...`, or `create entered a phase out of order`, at most 2,048 characters | the exception class name, `IncompleteCreate` when `create` returned before every phase ran, or `PhaseOrderViolation` when `create` parked out of order |

A refused or failed phase does not advance the next phase. The facade becomes unusable after
a refused or failed phase. A refused or failed phase reports `next_phase` as null.

A `create` that returns before every phase scope has run makes the phase being settled
`failed`, with `next_phase` null, the message `create returned before every phase ran`, and
the error type `IncompleteCreate`. No exception exists for that case, so the error type is
this fixed name. The facade is unusable from then on, so every later `initialize` and
`invoke` is `worker_unusable`.

A `create` that parks at a phase scope that is neither the requested phase nor the following
phase makes the phase being settled `failed`, with `next_phase` null, the message
`create entered a phase out of order`, and the error type `PhaseOrderViolation`. The facade
cancels the create while it waits at that scope and waits for its rollback to finish before it
answers. The facade is unusable from then on, so `initialize` never waits on a phase that cannot
come.

Construction: `WorkerFacade` builds a phase driver whose gate creates futures on the
running event loop. Construct the facade inside a running loop, from async code, never from
synchronous setup. The constructor takes `credential`, `ops` (default: the op table),
`create` (a zero-argument factory for the runner's create coroutine) and, only when `create`
is omitted, `config_path` and `verbose` for the real `GobbyRunner.create`.

Not-ready gating: an `invoke` is refused with `not_ready` until the handshake has bound
and all five phases have reported `ready`. After a refused, failed, cancelled or early-returning phase the
facade is unusable, and every later `initialize` and `invoke` is `worker_unusable`.

## Bounds

| Bound | Value | Applies to | Refusal |
|---|---|---|---|
| `MAX_REQUEST_BYTES` | 65,536 bytes | `handshake` and `initialize` requests | `invalid_request` after the command is read; 65,536 bytes is accepted, 65,537 is refused |
| `DOMAIN_OP_MAX_REQUEST_BYTES` | 16 MiB (16,777,216 bytes) | every request; invoke carries the tool arguments | `invalid_request` before any parse; 16 MiB is accepted, one byte more is refused |

Integers on the wire are in `[-2^63, 2^64 - 1]` only. A result that holds an integer
outside that range is `op_failed`. A request whose `generation` or `protocol_version` is outside
it is `invalid_request`, and its echo leaves out the generation.
An `Int` parameter outside it is `invalid_request`.
`Anything` and `JsonObject` values pass through as decoded JSON.
An integer nested in one reaches the op as it was decoded.
The Rust client reads envelope integers as `u64` or `i64`. It applies the same range to every
integer in a reply, before it parses the reply. A reply that holds an out-of-range integer is
malformed: a protocol violation for `handshake`, and an unknown outcome for `initialize` and
`invoke`.

Reply limits and reply deadlines are in Transport and framing.

Python and Rust keep separate constants. The Rust constant `MAX_DOMAIN_OP_REQUEST_BYTES`
is not shared with the hook ingress bound, which is private to its module.

## Error codes

| Code | Message (fixed unless noted) | When |
|---|---|---|
| `invalid_request` | `invalid request` | a request fails the envelope, a bound, or a body shape |
| `protocol_mismatch` | `protocol version not accepted` | `protocol_version` is not accepted |
| `unauthorized` | `credential refused` | no credential configured, or a wrong credential |
| `not_handshaken` | `no handshake for this worker` | a command other than handshake before any bind |
| `stale_generation` | `generation does not match the bound generation` | a generation other than the bound one |
| `unknown_command` | `unknown command` | an unknown command, or an unknown op name |
| `phase_out_of_order` | `phase is not the next phase` | an `initialize` for a phase that is not next, or a repeat |
| `worker_unusable` | `worker is unusable` | a refused, failed or cancelled phase has made the facade unusable |
| `not_ready` | `worker is not ready` | an `invoke` before the handshake and every phase are ready |
| `op_failed` | dynamic, at most 2,048 characters, or `schema identity unavailable` | an op raised an `Exception`, returned an unencodable value (including an integer outside the wire range), a registration fault occurred, or the handshake could not load its schema identity |

### Error codes per command

A command's error reply carries one of the codes in its row. Each row is the union of that
command's guard steps above, and the Rust client's code sets (`HANDSHAKE_ERROR_CODES`,
`INITIALIZE_ERROR_CODES` and `INVOKE_ERROR_CODES`) equal the rows.

| Command | Error codes |
|---|---|
| `handshake` | `invalid_request`, `protocol_mismatch`, `unauthorized`, `stale_generation`, `op_failed` |
| `initialize` | `invalid_request`, `protocol_mismatch`, `not_handshaken`, `stale_generation`, `worker_unusable`, `phase_out_of_order` |
| `invoke` | `invalid_request`, `protocol_mismatch`, `not_handshaken`, `stale_generation`, `worker_unusable`, `not_ready`, `unknown_command`, `op_failed` |

Out-of-set rule. A reply whose error code is outside its command's row is a protocol violation
for `handshake`. For `initialize` and `invoke` it is an unknown outcome, because the effect may
already have happened. `initialize` never answers `op_failed`: a failed phase is a `failed`
result, not an error.

Registration faults map to `op_failed`, never to `invalid_request`. They are the
`OpRegistrationError`, `TypeError`, `ImportError` and `NameError` raised by a broken
registration. An op module or dataclass module whose import raises any `Exception` is a
registration fault of the same kind. A dataclass whose annotations cannot be evaluated,
for any `Exception`, is a `TypeError` registration fault. The fault is a server fault,
and it fails only the call that hit it.

## Op table and invoke

- `invoke` takes the body `{"op": <str>, "params": {...}}`. `params` defaults to `{}` and must
  have exactly the keys the op declares; any other key set is `invalid_request`.
- The op table `OPS` is built from one `DomainOp(...)` line per op. Names are unique. R0
  registered no op. R3 registers the recovery ops of `gobby.worker.recovery` (see Recovery
  ops below). R4 registers `cron.startup_reconcile` and the periodic ops `periodic.schedule`,
  `periodic.start` and `periodic.poll` of `gobby.worker.periodic`. R5 registers the service ops
  of `gobby.worker.services`, the `services.start.*` ops and the two `services.communications_*`
  ops (see Start ops below). R6 registers the lifecycle ops of `gobby.worker.lifecycle_ops` (see
  Lifecycle ops below). GW-2 registers `mcp_tool_policy` (`gobby.worker.mcp_policy`), the MCP
  gateway's before and after phases, with one JSON object parameter, `request`.
  D41 registers `evaluate_closure_policy` (`gobby.worker.closure_ops`), dormant until a close
  binds it: it takes the closing transaction's `snapshot` and `agent` objects and its `rules`
  rows, runs no query and reads no owner state, and answers Python's `ClosureDecision`.
  While Code Index is proxied, the daemon invokes `refresh_landed_index` after the landing ref and
  receipt are durable. It sends `project_id`, the full `commit` and a bounded array of relative
  `paths`. The worker resolves the registered checkout, uses the managed WAIT refresh and
  hands a failed refresh to its retry trigger. The reply's `indexed` flag reports immediate
  success. The daemon sends each batch once and leaves the landing outcome intact.
- Resolution is lazy: the `"module:qualname"` path is resolved on first invoke, so importing
  `ops.py` loads no module an op names.
- Each parameter has a decoder: `Str`, `Int`, `Bool`, `Optional`, `IsoDatetime`,
  `Literal`, `JsonObject`, `Anything`, `DataclassFields`, `StrArray`. `StrArray` takes a JSON
  array whose every item is a string and decodes it to `tuple[str, ...]`; any other value,
  an array holding a non-string included, is refused. It is written by hand in a
  registration's `params` (`spec_for` never derives it). A value the decoder refuses is
  `invalid_request`. An `Int` outside the wire range is refused. A dataclass whose
  constructor or `__post_init__` raises any `Exception` is `invalid_request` too.
- Sync and async functions are both allowed. A sync op runs inline on the worker loop and
  blocks every other invoke until it returns. An async op holds up no other invoke, and its
  futures resolve on the worker loop.
- An op that raises an `Exception` is `op_failed` with `str(exc)`. An op that raises a
  `BaseException` propagates with no response.
- Result encoding (`encode_value`): `None`, bool, str and finite floats as is; an int in
  `[-2^63, 2^64 - 1]` as is; an Enum
  as its value; a dataclass through `dataclasses.asdict` with `_type` set to its class name
  at the top level only; a datetime as its ISO string; a path as `str(path)` in the host's form, with backslashes separating on Windows and forward
slashes on POSIX; a set or
  frozenset as a list sorted by canonical text; a tuple or list as an array; an exception as
  `_type` plus its attributes (`vars`), or `_type` alone when it has no `__dict__`.
  Anything else (bytes, arbitrary objects, functions, modules, non-finite floats, ints outside the wire range, dicts with
  non-str keys, a dataclass field or dict key named `_type`) is `op_failed`. So is a value
  whose canonical text cannot be written as UTF-8 (a lone surrogate) or that nests past the
  recursion limit. The facade probes the canonical writer before it answers.
- The facade binds no caller and no daemon-owned execution for a worker op. The
  caller-ownership facts below apply to every op; `mcp_tool_policy` is the exception they name.
- Op signatures. The convention is that an op's parameters are keyword-only and named exactly
  as its registration's `params` keys, and an op with no params takes none. The facade calls
  `function(**decoded)`. The signature checker in `src/gobby/worker/ops.py` enforces less than
  the convention: it faults only a positional-only parameter, a declared key the function
  does not take as a named parameter (so a `**params` function cannot serve a declared key),
  and a required parameter (one with no default) that the registration does not declare. A
  positional-or-keyword parameter passes the checker. A fault is a registration fault, and
  the call is `op_failed`.
- Owner context. The facade binds the worker's runner as the owner with
  `owner_scope(owner)` (`src/gobby/worker/gate.py`) around both the op call and the await of
  its value, so an `async` op body runs inside the scope. An op reads the runner with
  `current_owner()`, which raises `RuntimeError("no worker owner")` outside a scope; that
  raise is an ordinary op exception, so the call is `op_failed`.

### Recovery ops

The recovery ops live in `src/gobby/worker/recovery.py` and are registered under the
`recovery.` prefix. The Rust recovery driver (`crates/gdaemon/src/lifecycle/recovery/`)
invokes them in order after every phase of a Rust-mode spawn has reported `ready`. Each op
reads the runner from the owner context and calls the Python step it stands for. The op module
imports every domain module at call time, so importing it loads no other gobby module.

The hook barrier and readiness ops:

| Op | Params | Result |
|---|---|---|
| `recovery.hook_inbox_drain` | `{restart_horizon_ms: Int}` | the drain's `HookInboxBarrierResult`: `replayed`, `timed_out`, `unresolved_run_ids`, `unresolved_session_ids`, `residue_hook_count`, `live_hook_count`, `receipt_count`, plus the `_type` tag of a dataclass result |
| `recovery.hook_barrier_classification` | the drain's seven fields: `{replayed: Int, timed_out: Bool, unresolved_run_ids: StrArray, unresolved_session_ids: StrArray, residue_hook_count: Int, live_hook_count: Int, receipt_count: Int}` | `{settled, session_recovery_safe, excluded_session_ids, queued_run_ids, queued_session_ids}` |
| `recovery.restart_recovery_ready` | `{failed_steps: StrArray}` | bool |

- Drain. The op runs `runner_hook_replay.drain_restart_hook_inbox(runner,
  restart_horizon_ms=...)`. The driver sends the restart horizon: the HTTP bind instant on a
  whole start, and on a respawn the instant at which that spawn's phases finished. The driver
  drops `_type` from the reply and requires the seven fields. With no HTTP app the result is
  zero counts, `timed_out` false and empty id lists.
- Classification. The driver sends the drain's seven fields unchanged, and sends the
  classification only when the drain returned them. The op rebuilds the
  `HookInboxBarrierResult` and runs `runner_hook_replay.classify_hook_replay_barrier` on it
  unchanged. The reply always has all five keys; a reply that lacks a queued key is malformed.
  Every id list is sorted.
  - `settled`, `session_recovery_safe` and `excluded_session_ids` are the classification's
    outcome.
  - `queued_run_ids` and `queued_session_ids` are the queued set: the runs the classification
    left active and unfenced, and the child session of each. The worker derives it by a
    read-only re-read of the candidates the classification read: each unresolved run id, plus
    the `agent_run_id` of each unresolved session it finds. A candidate that is missing,
    terminal (`TERMINAL_AGENT_RUN_STATUSES`) or reconciliation-pending (fenced) is left out;
    every other loaded run joins `queued_run_ids`, and its `child_session_id`, when it is a
    non-empty string, joins `queued_session_ids`. Both lists are empty, with no re-read, when
    the outcome is settled or is not session-recovery-safe. The re-read writes nothing; a read
    that raises fails the op, and the fences the classification wrote are kept.
  - A returned reply with `session_recovery_safe: false` fails the classification slot. The
    barrier is complete only when the classification returned and `session_recovery_safe` is
    true. A queued run does not make it incomplete, and `settled` is not read for it. A failed
    drain or classification leaves the fail-closed outcome: unsettled, unsafe, nothing excluded
    and nothing queued.
- Readiness. `failed_steps` names the slots of this attempt that failed, in order, each by its
  slot name. With an empty list the op sets `restart_recovery_ready` on the HTTP services
  container, unless no container exists or shutdown is in progress, and logs `Restart
  recovery complete`. It returns `true` only when this call set the flag. With a failed step
  it leaves the flag unset, logs `Restart recovery failed; lifecycle admission remains closed
  (failed steps: <names>)` at error level and returns `false`. The driver marks the
  startup-progress row ready only when the reply is `true` and no slot of the attempt failed.
  A reply that is not a JSON boolean is malformed.

The session, handoff and wake ops run after the classification slot and before the readiness
op, in this order. The driver builds their params from the classification's outcome and from
one completeness value: the barrier is complete only when the classification returned and its
`session_recovery_safe` is true (see Classification above). After a failed drain or
classification the outcome is the fail-closed one: unsafe, nothing excluded and nothing queued.

| Op | Params | Result |
|---|---|---|
| `recovery.restart_session_reconciliation` | `{restart_horizon_ms: Int, excluded_session_ids: StrArray, recovery_safe: Bool}` | array of the session ids the dispatcher idled |
| `recovery.dead_handoff_resume` | `{barrier_complete: Bool, held_session_ids: StrArray}` | `null` |
| `recovery.wake_replay_open` | `{held_session_ids: StrArray}` | `null` |

- Session reconciliation. The op runs the worker's wake dispatcher's
  `reconcile_restart_active_sessions` with the three params. The driver sends the restart
  horizon the drain received and the outcome's `excluded_session_ids`. It sends
  `recovery_safe = session_recovery_safe AND barrier_complete`. After a failed drain or
  classification slot the params are fail-closed: `recovery_safe` false and no exclusions. A
  classification that returned unsafe keeps its exclusions and sends `recovery_safe` false.
  With `recovery_safe` false
  the dispatcher idles nothing and does not keep the horizon for later wakes. The op logs the
  count when it idled any session.
- Turn-end idle hold. `held_session_ids` names the queued children: the outcome's
  `queued_session_ids` after a complete barrier, and an empty list otherwise. The handoff op
  and the wake op each set, when the list is not empty, a hold on the worker's wake dispatcher
  that stands in for its turn-end idle reconcile. For a held session that reconcile returns
  `held` and logs it instead of idling the session; every other session goes to the
  dispatcher's own reconcile. The hold lasts for the worker's life, and a second hold on the
  same dispatcher widens the held set instead of wrapping it again. It holds only the
  turn-end half; the restart half is guarded by the session step's exclusions.
- Dead handoff resume. The driver sends `barrier_complete`, the same completeness value the
  session step's `recovery_safe` reads, and `held_session_ids`. After an incomplete barrier the
  driver sends `barrier_complete` false with an empty list, and the op logs that it skipped and
  returns without delivering any staged handoff and without setting a hold. After a complete
  barrier it sets the hold and then redelivers the staged handoffs whose dispatch died.
- Wake replay open. The driver never invokes the wake op after an incomplete barrier: it
  withholds the slot, logs a warning on `gobby.lifecycle` that names it, and publishes it as
  the attempt's position without counting it as succeeded, so no wake is delivered, acknowledged or removed in that attempt. The
  completion-subscriber slot is withheld by the same rule. After a complete barrier the op sets
  the hold, binds the wake replay coordinator to the worker's running loop and opens it. With
  no coordinator it returns after the hold.

- Barrier predicate. The driver computes one completeness value after the classification slot.
  The barrier is complete when the classification returned and its `session_recovery_safe` is
  true. The barrier-dependent params take that value as their completeness input: the session
  op's `recovery_safe`, the agent-run op's `run_ids`, the `barrier_complete` of the monitor,
  handoff and pipeline ops, and the handoff and pipeline holds. None reads `settled`, and none reads
  the provenance alone. The wake and completion ops take no completeness input: the driver withholds
  both slots after an incomplete barrier. A returned classification whose `session_recovery_safe` is
  false fails the classification slot.
  A queued run leaves the barrier complete. Its run is left out of the agent-run op, and its
  child session is the only session that the holds keep from turn-end idling.

The agent, sandbox, subscriber, monitor and pipeline ops run in declaration order after the
barrier slots. The driver builds their params as described above.

| Op | Params | Result |
|---|---|---|
| `recovery.agent_run_reconciliation` | `{run_ids: StrArray or null, excluded_run_ids: StrArray}` | int, the runs reconciled |
| `recovery.sandbox_reaping` | `{}` | int, the orphaned sandbox runners reaped |
| `recovery.completion_subscriber_recovery` | `{held_session_ids: StrArray}` | int, the subscriber notifications recovered |
| `recovery.agent_lifecycle_monitor` | `{barrier_complete: Bool}` | `{completed, errors}` |
| `recovery.pipeline_recovery` | `{barrier_complete: Bool, held_session_ids: StrArray}` | `{completed, errors}` |

- Agent-run reconciliation. The driver sends `run_ids` as null only after a complete barrier.
  The op then runs the startup pass over every active run except the runs in
  `excluded_run_ids`, which are the queued runs, and that pass includes the managed-credential
  half. After an incomplete barrier the driver sends `run_ids: []` and `excluded_run_ids: []`.
  The op then reconciles no run and runs no credential half. With a non-empty list of ids, which only
  the reclassification iteration below sends, the op reconciles those fenced runs and clears the
  reconciliation fence of each run it resolved. An empty list reconciles nothing. The op returns
  0 when the runner has no agent runner.
- Sandbox reaping. The op reaps the orphaned sandbox runner processes. A failure is logged and
  the op returns 0.
- Completion subscribers. The driver invokes this op only after a complete barrier. With held
  sessions, the op first holds their turn-end idle, then recovers the agent completion
  subscribers and returns the count. A failure is logged and the op returns 0. The completion
  and pipeline ops set the same hold on the same dispatcher as the handoff and wake ops above.
- Lifecycle monitor. After a complete barrier the op runs the monitor's startup half only: the
  stale pending cleanup, then the termination reconcile, each under its own guard. No loop task
  starts. A cleanup failure is returned in `errors`, and a reconcile failure is logged only. With
  no monitor, the op returns empty records. After an incomplete barrier it runs neither half and
  returns `{"completed": [], "errors": [["Agent lifecycle monitor", "skipped: the hook replay barrier is incomplete"]]}`.
  The driver logs that text and records the monitor step as failed on the startup row.
- Pipeline recovery. After an incomplete barrier the op calls nothing and returns the skip
  record `["Pipeline recovery", "skipped: the hook replay barrier is incomplete"]`. Resuming and
  interrupting pipeline executions form one pass. A resumed pipeline can adopt an agent run that
  is still fenced, so the pass waits for the next worker's complete barrier. After a complete
  barrier the op holds the listed sessions first, then runs the pipeline recovery with a fresh
  tracker and returns that tracker's completed names and errors.

The construction-step ops take no barrier input. They run before the drain, in declaration
order. Each stands for a step that construction runs in the full runner.

| Op | Params | Result |
|---|---|---|
| `recovery.feedback_orphan_mark` | `{}` | int, the orphaned feedback runs marked interrupted |
| `recovery.memory_dream_reconcile` | `{}` | `[str]`, the interrupted memory dream run ids |
| `recovery.worktree_delete_recovery` | `{}` | `null` |

- Feedback orphan mark. The op returns 0 without doing anything when the runner has no feedback
  service or no cron executor, because construction already did the step or could not. Otherwise
  it calls the helper that construction also uses. The orphaned-run mark and the feedback cron
  registration run in one try, so a failed mark skips the registration. Any failure marks the
  feedback review cron degraded, logs it and returns 0.
- Memory dream reconcile. The op returns `[]` when the runner has no memory manager. Otherwise
  it interrupts the memory dream runs that a dead daemon left running and returns their ids. A
  failure marks the memory dream reconciliation degraded and returns `[]`.
- Worktree delete recovery. The op starts the worktree delete recovery as its own task and
  returns at once. The task recovers the worktree deletes that were left in progress, after a
  short delay, beside the rest of the order.

- Failed calls. An `op_failed` reply, or another error reply from the invoke set, fails that
  slot, and the order goes on. A lost reply, a protocol violation (an undecodable reply
  included), an oversized request or a missing credential ends the worker's start, and the
  supervisor replaces the worker. An incomplete barrier also replaces the worker, once every
  slot and the readiness op have run.
- No deadline. A recovery invoke (`perform_recovery_invoke`,
  `crates/gdaemon/src/lifecycle/worker_handshake.rs`) is awaited with no reply deadline,
  because a recovery step may run longer than any command deadline. The 300-second deadline
  of Transport and framing applies to every other `invoke`. The wait ends when the reply
  arrives, when the channel is lost (an unknown outcome, so the worker is replaced), on
  shutdown or on lease loss. Each reply stays under the 16 MiB invoke reply limit.
- Reclassification iteration. The periodic pass over fenced runs is `reclassify_fenced_runs` in
  `crates/gdaemon/src/lifecycle/recovery/driver.rs`. It runs outside the order and makes these
  calls in sequence:
  1. `recovery.fenced_run_ids` with `{}`, which lists the machine's fenced agent run ids. An
     empty list returns 0 before any drain.
  2. `recovery.hook_inbox_drain`, with the restart horizon of the running spawn.
  3. `recovery.hook_barrier_classification`, with the drain's seven fields.
  4. If the outcome is not `settled`, the iteration returns 0. A queued run makes the outcome
     unsettled, so the iteration returns 0 while one exists.
  5. `recovery.agent_run_reconciliation`, with the fenced ids as `run_ids` and `excluded_run_ids`
     empty. The iteration returns the count that op reports.

  The gate is `settled` alone, as in Python. A settled outcome with `session_recovery_safe`
  false still reaches the agent-run op. The iteration sends no wake op, so it neither sets nor
  releases a turn-end hold and it changes no degraded mark. An error from any call is returned
  to the caller, and it fails no slot. No production caller schedules the iteration at this head.

### Lifecycle ops

The lifecycle ops live in `src/gobby/worker/lifecycle_ops.py` and are registered in
`src/gobby/worker/ops.py` with no prefix: `restart_notice`, `restart_start_proof` and
`admit_managed_activation`. Only Rust mode calls them. gdaemon serves the admin lifecycle rows
itself only in Rust mode (`crates/gdaemon/src/admin_lifecycle/mod.rs`), and in Python mode the
rows stay Python's. The op module imports every domain module at call time. The worker decoders
have no float spec, so a budget in seconds travels as decimal text.

The Rust client. Each call goes through `WorkerOps::invoke` in
`crates/gdaemon/src/lifecycle/worker_ops.rs`, the typed client of the attached generation. A call
is one lent sequence on R4's exchange. The exchange queues at most 4 requests (`QUEUE_DEPTH` in
`crates/gdaemon/src/lifecycle/worker_exchange.rs`) and writes one frame at a time, so a lifecycle
op waits behind any frame in flight, the periodic ops included. The frame is written by
`perform_recovery_invoke`, which sets no reply deadline of its own. The caller's deadline bounds
the call. The call checks its generation's stop flag before it is queued and again at dispatch,
with no await between that check and the write, so no call dispatched after a stop began writes a
frame. A call produces a reply or one of these `OpError` values:

| Outcome | When |
|---|---|
| `NotServing` | no generation is attached, or the worker answered `not_ready` |
| `UnknownCommand` | the worker answered `unknown_command` |
| `OpFailed(message)` | the op raised an `Exception`, so the reply is `op_failed` with its message |
| `Unwritten` | no frame was written: the queue was full, or the deadline passed or the caller went away before dispatch |
| `Deadline` | the frame was written and the deadline passed first; the call sends one `Retire` for its generation, and the supervisor replaces the worker |
| `Channel` | the stop flag was set, the exchange is closed or lost, or any other refusal |

A written call is never resent. Only an `Unwritten` call, which reached nothing on the worker, may
be made again, and only the start proof makes it again. A lost reply is `Channel`, as in Unknown
outcome below.

The shutdown race. Each op races its work against the worker's shutdown request
(`shutdown_requested_event` in `src/gobby/worker/stop.py`), the event that the armed SIGTERM
handler sets. Once the request is set, the op cancels its work and answers `{"aborted": true}`, so a
SIGTERM frees the frame lock at once and Python's shutdown keeps its whole budget. The request wins
even over work that finished in the same loop tick. No Rust binding accepts `{"aborted": true}` as
an answer.

`restart_notice` sends DAEMON BACK.

- Params: `notice`, a `Literal` that admits only `"back"`, and `timeout_seconds`, a `Str` holding
  decimal seconds. gdaemon sends `{"notice": "back", "timeout_seconds": "5"}`.
- Python: a `timeout_seconds` that is not a finite positive number raises `ValueError`, so the
  call is `op_failed`. The budget is capped at 4.5 seconds (`NOTICE_CAP_SECONDS`). The op sends
  `BACK_NOTICE` through `send_daemon_notice` (`src/gobby/sessions/daemon_notices.py`) under that
  budget. A failed send is logged at warning and never raised. The reply is `null`, or
  `{"aborted": true}`.
- Rust: `WorkerNotices` in `crates/gdaemon/src/admin_lifecycle/bindings.rs`. The wait is the
  earlier of the caller's deadline and 5 seconds (`NOTICE` in
  `crates/gdaemon/src/lifecycle/stop/budget.rs`, Python's `NOTICE_TIMEOUT_SECONDS`). A HOLD notice
  sends nothing, because Python's own shutdown sends HOLD inside W2
  (`send_hold_notice_if_restarting`). An aborted reply logs `BACK notice aborted`, and any
  `OpError` logs `BACK notice failed`, both at warn on the `gobby.lifecycle` target. Neither is
  raised. A `Deadline` still retires the worker, as for every op.
- When: after a Rust-mode start whose recovery order failed no slot, gdaemon runs the recovery
  driver's after-healthy hooks (`run_after_healthy`) and then sends BACK on a client pinned to that
  generation (`crates/gdaemon/src/lifecycle/backend/handshake.rs:226-241`). A failed hook is logged
  at warn as `after_healthy hook failed` on the `gobby.lifecycle` target, and BACK is still sent. A
  backend without a recovery driver has no recovery order and sends no BACK. As in Python mode
  (`_init_subsystems` in `src/gobby/runner_lifecycle.py`), every healthy start sends it, not only a
  restart.

`restart_start_proof` begins or polls Python's restart start proof. Both actions return at once.

- Params: `action`, a `Literal` that admits `"begin"` or `"poll"`, and `proof_id`, a `Str`. Both
  actions take `proof_id`. gdaemon sends `""` with `begin`.
- `begin`: cancels and drops every earlier proof, then starts a proof task that first joins every
  earlier proof task still live. So at most one probe runs, and no probe thread outlives the task
  that a newer begin waits on. The reply is `{"proof_id": <32 hex characters>}`. Once the shutdown
  request is set, the reply is `{"aborted": true}`.
- The proof task runs `_restart_start_refusal` (`src/gobby/servers/routes/admin/_lifecycle.py`)
  through `run_cancellable_probe` under `RESTART_START_PROOF_TIMEOUT_SECONDS`, 60 seconds. A
  timeout is the refusal `start proof did not finish within 60s`. The shutdown request cancels
  the probe and joins it.
- `poll`: an unknown `proof_id` raises `ValueError("unknown proof_id")`. Once the shutdown request
  is set, the reply is `{"aborted": true}`. While the proof runs, the reply is `{"done": false}`.
  Once it settles, the reply is `{"done": true, "refusal": <string or null>}`, and the id is
  forgotten. A raise inside the proof escapes from its poll as `op_failed`.
- Rust: `WorkerStartProof` in `crates/gdaemon/src/admin_lifecycle/bindings.rs`. The whole proof is
  bounded at 62 seconds (`PROOF_BOUND`: Python's 60-second probe and its reply). Each begin and
  each poll waits 1 second (`PROOF_CALL`), cut at that bound, and the polls are 250 milliseconds
  apart (`PROOF_POLL`). An `Unwritten` call is made again at the next 250-millisecond tick until
  the bound. The answer:
  - `{"done": true, "refusal": null}` passes.
  - `{"done": true, "refusal": <text>}` is the refusal `<text>`.
  - A begin reply without a string `proof_id`, or a poll reply of any other shape, aborted
    included, is `PortUnavailable`.
  - `NotServing` is `PortUnavailable`.
  - `OpFailed(message)` is the refusal `message`.
  - `UnknownCommand` is the refusal `start proof is unavailable: unknown_command`.
  - `Unwritten` at the 62-second bound is the refusal `start proof did not finish within 60s`.
  - `Deadline` is the refusal
    `start proof call was written and missed its 1s wait; the worker is retired`.
  - `Channel` is the refusal
    `start proof is unavailable: the worker channel is closed or stopping`.
- A failed call logs `start proof call failed` at warn with the call (`begin` or `poll`) and the
  error. Every proof ends by logging `start proof finished` at info on the `gobby.daemon` target,
  with `elapsed_ms`, `retries` and `passed`.
- The restart row (`restart` in `crates/gdaemon/src/admin_lifecycle/handlers.rs`) runs the proof
  before it reserves the stop. A refusal is answered 409
  `{"status": "start_refused", "message": <refusal>}`, and `PortUnavailable` the typed 503. Either
  way nothing is stopped.

`admit_managed_activation` runs Python's managed-activation admission for one restart-intent
request.

- Params: `method`, `raw_path`, `query_string`, `body` (base64), `headers` (the JSON text of a
  list of `[name, value]` pairs), all `Str`, and `budget_ms`, an `Int`. gdaemon sends 4500.
- Rust builds the request in `managed_params` (`crates/gdaemon/src/admin_lifecycle/bindings.rs`):
  the three signed headers when the request is signed, `authorization: Bearer <token>` when a
  managed bearer is present, and the five identity headers (`MANAGED_IDENTITY_HEADERS` in
  `crates/gdaemon/src/admin_lifecycle/admission.rs`). Header values and the raw query travel as
  latin-1 text. The body is read only for a signed request, up to 1 MiB. A bearer request sends
  an empty body.
- Python: a `budget_ms` of 0 or less raises `ValueError`. The budget is `budget_ms`, capped at 4.5
  seconds (`ADMISSION_CAP_SECONDS`). The body must be strict base64. The headers are filtered: the
  three signed headers, an `Authorization` bearer whose token carries the managed agent-token
  version prefix, and the five identity headers are kept, and anything else, a cookie or a
  break-glass header included, is dropped. The op then takes the middleware's decision: the
  signed verifier (`admit_signed_request`) when the route takes a signed request and the signed
  headers are present, and `authenticate` otherwise. A refused decision replies
  `{"admitted": false, "status": <its status, or 401>, "body": {"error": <message>}}`, with `code`
  added to the body when the decision has one. An allowed decision then runs the restart route's
  `_managed_activation_refusal(..., "restart")`. A refusal there replies
  `{"admitted": false, "status": 403, "body": {"detail": <refusal>}}`. Otherwise the reply is
  `{"admitted": true}`. The budget's `TimeoutError` escapes, so the call is `op_failed`. Once the
  shutdown request is set, the reply is `{"aborted": true}`.
- Rust: `WorkerManagedActivation` in `crates/gdaemon/src/admin_lifecycle/bindings.rs`, with a
  5-second wait (`MANAGED_WAIT`). Only the exact reply `{"admitted": true}` admits. A refusal is
  read only in its exact shape: `admitted` false, `status` a 4xx or 5xx code, `body` an object, and
  no other key. The row answers that status and body. Any other reply and every `OpError` is
  `PortUnavailable`, which the row answers with the typed 503. The binding fails closed and never
  admits on an answer it cannot read.
- When: `admit` in `crates/gdaemon/src/admin_lifecycle/admission.rs` calls it for a request that
  carries the signed restart headers, and for a managed agent bearer with no matching break-glass
  credential. A bearer is taken only on a restart-intent request (`/api/admin/restart`, or
  `/api/admin/shutdown` with `restart_supervisor=true`) that carries exactly one `Authorization`
  header. Any other bearer request is refused before the op is called (`presence_refusal`,
  `crates/gdaemon/src/admin_lifecycle/admission.rs:57-67`).

## Service start list

The start list runs in Rust mode only. After the five initialize phases report `ready`, the
supervisor sends the start list. It runs before the recovery order. Python mode starts the same
services in `run_daemon` and runs no list.

- The order is `SERVICE_START_ORDER` in `crates/gdaemon/src/lifecycle/services.rs`. The contract
  `tests/contracts/worker_start_list.json` lists the same entries in the same order. It also lists
  the lifespan starts that `http_serve` can switch off.
- The supervisor owns the order and the failure arms. `run_worker_start` in `services.rs` runs the
  list. `crates/gdaemon/src/lifecycle/backend/handshake.rs` calls it.
- The worker owns the work. The start ops are in `src/gobby/worker/services.py`, and
  `src/gobby/worker/ops.py` registers them. Each op reads the runner from the worker owner context.
  It calls the function that Python mode uses for the same step.

### Start ops

Each entry is one invoke of `services.start.<entry>`. Its reply result is
`{"entry": <id>, "ran": <bool>, "result": <value>}`. A reply whose `entry` is not the entry sent is
a protocol violation.

The params are:

- `services.start.http_serve` takes `{"lifespan": [<names>]}`. The names are the lifespan starts
  that may run.
- `services.start.code_index_tasks` takes `{"bm25_ready": true}`. gdaemon sends it only when
  `code_index_bm25` replied with the result `true`.
- Every other start op takes `{}`.

The entries, in start order:

| # | Entry | Starts |
|---|---|---|
| 1 | `message_processor` | The message processor. The op sets `processor_start_admitted`, then starts the current processor with a 4.5-second bound. A failed start clears the processor if it is still the current one, and replies `ran: false` with an `error` member. The list goes on. |
| 2 | `owner_loop_bindings` | The worker loop as the owner loop. It sets the runner and HTTP services loop fields, the terminal delivery admission and offload, the wake dispatcher, and the wake replay coordinator. |
| 3 | `coordination_waits` | The coordination wait service. Only a PostgreSQL hub database starts it. Otherwise the reply is `ran: false`. |
| 4 | `http_serve` | The worker's HTTP listener. It replies `bound: true` once the listener is up. |
| 5 | `web_chat_runtime` | The web chat runtime. |
| 6 | `generation_endpoint_health` | The generation endpoint health refresh task. The reply is `ran: false` when the coordinator has no `run`. |
| 7 | `terminal_host` | The terminal host, adopted or started. |
| 8 | `websocket_server` | The WebSocket server. |
| 9 | `mcp_connections` | The configured MCP server connections. |
| 10 | `code_index_bm25` | The BM25 projection repair. Its result is the readiness flag. Node mode skips the op and replies `ran: false` with `result: false`. |
| 11 | `embedding_check` | The embedding service check. |
| 12 | `expansion_cleanup` | Stale expansion run cleanup. Node mode skips it. |
| 13 | `vector_store` | The vector store initialization. Node mode skips it. |
| 14 | `code_index_tasks` | The code index tasks. gdaemon sends it only after entry 10 reported ready. |
| 15 | `ui_development_server` | The UI development server, when it is enabled. |
| 16 | `startup_ready` | Finishes the startup tracker and sets `startup_ready` on the HTTP services. |

The lifespan starts run inside `http_serve`, in this order: `pending_interaction_expire`,
`interactive_attention_monitor` and `session_liveness_monitor`. A start whose name is missing
from the `lifespan` param does not run. The check is `_entry_on` in
`src/gobby/servers/_app_lifecycle.py`. A process with no list runs every start.

Two communications ops sit outside the list:

- `services.communications_start` is the communications slot of the recovery order, in hub mode
  only. It holds inbound communications and starts the communications manager. Outbound setup
  completes. Inbound waits for `services.communications_inbound_open`.
- `services.communications_inbound_open` opens the held inbound. gdaemon sends it once for each
  generation, when that generation reaches `Open` (see Front-door admission). It has no reply
  deadline. An error reply is logged, and it fails no recovery slot.

### Failure arms

- An error reply before the listener is bound ends the start. The start fails with
  `RecoveryFailure::StartBeforeBind { entry }` (`crates/gdaemon/src/lifecycle/worker_phases.rs`),
  which names the entry. The supervisor ends the child, resets admission and respawns after backoff.
  The recovery order does not run.
- An `http_serve` reply without `bound: true` takes the same arm.
- A lost reply, a protocol violation or a missed 300-second deadline at any entry is a call failure.
  The supervisor replaces the worker.
- An error reply after bind is recorded as `OpFailed`, and the list stops there. Later entries,
  `startup_ready` included, are not sent. The listener stays bound, and the recovery order runs.
- A start that Python mode degrades logs its failure and returns normally, so the list goes on.
  The tracked starts and the message processor's start degrade. Any other error is an error reply.
- The wall-clock millisecond of the bound reply is the restart horizon that the recovery order uses
  for a respawn.
- Once bound, a listener that ends without a stop request cancels the worker's serve task. The
  worker then exits 1, and the supervisor treats that as a crash.
- In worker form, `activate()` in `src/gobby/runner_init/services.py` leaves the message processor
  stopped until `processor_start_admitted` is set. The `message_processor` op sets it.

## Front-door admission

Admission exists in Rust mode only. gdaemon's front door keeps one admission state for each worker
round. The state decides which requests reach the worker. Python mode has no state, so nothing is
gated. The state and the gate are in `crates/gdaemon/src/front_door/worker_admission.rs`.

### States

- `Unbound`: no listener of this round is bound. Nothing reaches the worker.
- `Pending`: the listener is bound, and the hook barrier is running. Reads and the marked hook replay
  reach the worker.
- `Sealed { complete }`: the recovery order has recorded the barrier carry. Reads reach the worker.
  `complete: true` means the barrier is complete, and the hold slots are still running.
  `complete: false` means the barrier is incomplete. That round never opens.
- `Open`: every request reaches the worker. The replay marker is ignored.

There is no `Closed` state. A stop does not change admission. Only the events below change it.

### Events and edges

Each event carries the round number of its spawn. An event for any other round is ignored, except
that a `reset` with a higher round number moves the state to that round.

The round number is the supervisor's spawn count (`Round.n` in
`crates/gdaemon/src/lifecycle/recovery/driver.rs`). It is a separate counter from the wire generation
that `GenerationSource` draws for each spawn. Both start at 1 and advance once for each spawn, so
they hold the same value, but no code checks that. The report's `generation` and the admission
error line carry the round number. The `stop drain: worker drained` line carries the wire
generation.

- `bound`: `Unbound` to `Pending`. It is sent when the `http_serve` entry replies `bound`.
- `carry_set(complete, cause)`: `Pending` to `Sealed { complete }`. It is sent where the recovery
  driver assigns the barrier carry. `cause` names the slot that made the barrier incomplete:
  `hook_inbox_drain` or `hook_barrier_classification`. It is empty when the barrier is complete.
- `slot_ok`: `Sealed { complete: true }` to `Open`. The first success of `dead_handoff_resume`,
  `wake_replay_open`, `completion_subscriber_recovery` or `pipeline_recovery` opens the round. No
  other slot opens it. In hub mode, gdaemon then sends `services.communications_inbound_open`
  before it runs the next slot.
- `reset`: any state to `Unbound`. gdaemon sends it when a round begins, when a handshake or the
  start list fails, when a worker's exit is observed, before a lease-loss drain, and after a stop
  drain reaps the worker. A reset of a round that has already left `Unbound` retires that round. No
  later event can bind or open a retired round.
- `Sealed { complete: false }` never opens. The recovery order then replaces the worker.
- `Sealed { complete: true }` stays sealed if all four hold slots fail, until a reset.

### What a request sees

The gate matches on the method and the raw request path, before any decoding. Front-door auth runs
before the gate. A request that front-door auth refuses gets that refusal in every state. Native
routes that gdaemon serves itself are answered before the gate, so the gate never sees them.
`/api/health` is the exception: gdaemon forwards it through the gate and then adds its own block
(see Report).

| Request | Unbound | Pending | Sealed | Open |
|---|---|---|---|---|
| Native route (gdaemon answers it) | answered | answered | answered | answered |
| `GET`, `HEAD` or `OPTIONS`, with no `Upgrade` header | 503 | forwarded | forwarded | forwarded |
| Marked hook replay | 503 | forwarded | 503 | forwarded |
| Any other request, or any request with `Upgrade` | 503 | 503 | 503 | forwarded |

A marked hook replay is a `POST` whose raw path is exactly `/api/hooks/execute`. The query is
ignored. It carries exactly one `X-Gobby-Hook-Replay` header, with the value `1`, and it has no
`Upgrade` header. The header name is `HOOK_REPLAY_HEADER` in `src/gobby/hooks/inbox.py`. The inbox
sets the header on every replay it builds. The backend never reads it. The backend checks a marked
replay exactly as it checks any other hook request. A percent-encoded or case-varied path is not a
replay, so it gets the 503.

A refused request gets status 503 and `Retry-After: 1`. The JSON body has `status: "unavailable"`.
Its `backend` object has `state`, `target`, `admission` (the report below), and `wait` when the
supervisor has one.

The same predicate runs at the three points where a connection to the worker opens:

- the HTTP forward, in `front_door/proxy.rs`;
- the upgrade splice, in `front_door/ws.rs`, which answers the 503 above;
- the native WebSocket backend connect, in `websocket/transport.rs`. A direct entry gets the 503.
  A browser entry gets a 101 response, then close code 1013 (try again later) with the unavailable
  reason.

No backend connection opens for a refused upgrade. The node door's relay dials a remote hub, not a
local worker, so the relay is not gated.

### Report

The admission watch keeps one report, built by `Admission::report`:

- `generation`: the round number of the current spawn.
- `state`: `unbound`, `pending`, `sealed` or `open`.
- `failing_slot`: the slot named by the most recent incomplete carry, or null. `Open` clears it.
- `incomplete_generations`: the number of consecutive rounds that ended `sealed` with
  `complete: false`. `Open` clears it.
- `opened_worker_live`: see the next subsection.

The report appears in four places:

- `/api/health` gets a top-level `gdaemon` object: `{"admission": <report>, "degraded": [<names>]}`.
  `front_door/health.rs` adds it to a forwarded body and to a gated 503 body. `degraded` lists
  gdaemon's degraded services.
- A gated 503 carries the report as `backend.admission`.
- `gobby status` prints one line when the block is present:
  `Worker admission <state> (generation <n>, <count> incomplete)`, with
  `, failing slot <name>` added when a slot is named. Python mode prints nothing. The renderer is
  `src/gobby/cli/daemon_health.py`.
- Each incomplete round logs one error line on the `gobby.lifecycle` target:
  `worker admission sealed: hook replay barrier is incomplete`. The line carries the generation,
  the failing slot and the count.

### opened_worker_live and the stop probe

`opened_worker_live` says whether a worker that this supervisor opened may still be alive.

- It starts `true`. Nothing records a worker that an earlier supervisor opened, so a new gdaemon
  cannot rule one out.
- It is set to `true` when a round opens, for that round.
- It survives every reset.
- It becomes `false` only when this supervisor reaps the worker of the round that opened. Any other
  reap leaves it as it is.

The protected-run check in `src/gobby/cli/_daemon_protected_runs.py` reads a gated 503. It runs
before `gobby stop` (`_do_stop` in `src/gobby/cli/daemon_lifecycle.py`) and `gobby restart`
(`_restart_backend` in the same file) stop the daemon. It runs before `gobby cutover`
(`src/gobby/cli/cutover.py`) stops the daemon or promotes a binary, after the candidate build. It
runs before hub backup (`src/gobby/cli/hub_backup/cli.py`) stops the daemon or writes its staging
directory, and hub backup runs it only when it finds a running daemon and the target is not a
rehearsal. The rules are:

- A 503 whose `backend.admission` has `state` `unbound` or `sealed`, and whose
  `opened_worker_live` is exactly `false`, means no protected run.
- Any other 503, any 401, any other non-200 answer, and any answer without a run list is unknown.
- An unknown answer refuses the command, before any stop. `gobby stop`, `gobby restart` and hub
  backup take `--force`. With it they proceed, and the output says the answer was unknown.
  `gobby cutover` has no `--force`. An unknown answer refuses it, and the refusal says to stop the
  daemon with `gobby stop --force`, then re-run.

The probe is a `GET`. Reads are forwarded in `Pending`, `Sealed` and `Open`, so the probe gets a
gated 503 in `Unbound`, or when gdaemon cannot reach the worker in any other state. Only an
`unbound` or `sealed` 503 can read as no protected run. While the 503 reports `opened_worker_live`
as `true`, the answer is unknown. A fresh gdaemon starts in that state, so its stop refuses while
its first round is `Unbound` (before the listener binds), unless `--force` is given. From `Pending`
on, the gate forwards the probe, and Python answers it.

`gobby stop` asks the daemon to stop over `POST /api/admin/shutdown`. A write gets 503 while the
gate is closed. The stop then falls back to the native signal path. `gobby status` reads
`/api/health`, which gdaemon answers in every state, so status works while the gate is closed.

## Worker stop

### Before READY

The five initialize phases run with SIGTERM at Python's default action. A SIGTERM kills the worker
by signal 15, and nothing is unwound. Admission is `Unbound`, so nothing has been forwarded.

### At READY

When the last initialize phase, `runtime_services`, reports `ready`, the facade calls `on_ready`
before it writes that reply (`src/gobby/worker/facade.py`). `_Serving.arm` in
`src/gobby/worker/channel.py` is the callback. Arming does three things:

1. It binds the lease to the runner, when the worker has one. The runner's daemon lease is set,
   and its runtime grants and front-door secret are bound. The lease view is a read-only view of
   gdaemon's lease. The worker binds it before serving and attaches it to the runner only at READY.
2. It installs Python's signal handlers (`setup_signal_handlers` in
   `src/gobby/runner_maintenance/lifecycle.py`) for SIGTERM and SIGINT. A handler reads the shutdown
   intent record and calls `runner.request_shutdown`. Then it sets the stop event.
3. It starts one stop task (`src/gobby/worker/stop.py`).

### Stop path

A stop has two triggers:

- SIGTERM, or SIGINT. The handler sets the event.
- An HTTP stop, in Python mode. `POST /api/admin/shutdown` writes the `http_shutdown` intent
  record and calls `request_shutdown`. The stop task checks the flag every 0.5 seconds. It sets
  the event when it sees the flag. In Rust mode gdaemon serves the admin lifecycle rows itself,
  writes the intent record at W1 and sends SIGTERM at W2 (see Rust-mode stop below), so the
  worker's trigger is always the signal.

The stop task then runs these steps in order:

1. It sets `stopping`. From then on, the serve loop refuses each frame.
2. It waits up to 1.0 seconds for the frame lock. A frame in flight holds the lock. If the wait
   times out, the stop abandons that frame. The frame's reply is not written. The frame is cancelled
   when the channel closes.
3. It logs `worker stop: shutdown entry` at info. The line follows step 2 and comes before the
   shutdown.
4. It runs `shutdown_daemon_services` (`src/gobby/runner_lifecycle_shutdown.py`) with the callbacks
   that `run_daemon` passes. Two differ. The PID-file cleanup is a no-op, and ownership is
   supervised, because the worker owns no PID file.
5. It closes the channel. The serve loop returns, and the worker exits 0.

Before `http_serve` stores its server and serve task, the stop uses an unstarted server and a
finished task. Each server step returns at once in that case.

If the channel closes before any stop is requested, the stop task is cancelled. Python's shutdown
does not run.

### Frames during a stop

- Once `stopping` is set, each frame gets `worker_unusable`. This is the existing code, with the
  message `worker is unusable`. No new code exists.
- A frame that waits for the frame lock is checked again after it gets the lock. If the stop has
  begun by then, the frame gets `worker_unusable`.

gdaemon sends no frame after it observes a stop:

- When gdaemon reads an announced stop, it stops the attached exchange. The exchange takes no new
  request, answers each queued request `Closed`, and lets the request in flight run to its own
  deadline. The link stays open, because the worker reads a closed link as the end of the channel.
  The announced stop is the worker's `shutdown_intent_active.json` marker, read on the lease
  heartbeat. The heartbeat runs once a second by default (`heartbeat_interval` in
  `crates/gdaemon/src/lifecycle/backend.rs`).
- The Python-mode shutdown drain stops the exchange first, before it sends SIGTERM. A Rust-mode
  stop sets the generation's stop flag when it is reserved, before its marker and its SIGTERM,
  and drains the exchange after the worker wait (see Rust-mode stop below).
- A frame that gdaemon sends before it reads the announced stop can reach a worker that has begun
  to stop. That worker answers `worker_unusable`.

### Rust-mode stop

A Rust-mode stop is one committed stop that gdaemon's stop driver runs: `stop_worker` in
`crates/gdaemon/src/lifecycle/backend/stop.rs`. The admin lifecycle rows commit one
(`crates/gdaemon/src/admin_lifecycle/handlers.rs`), and so does a SIGTERM, SIGINT or SIGHUP to
gdaemon (`crates/gdaemon/src/serve/doors.rs`). SIGHUP stops gdaemon only in Rust mode. They all
share one reservation, `StopControl` in `crates/gdaemon/src/lifecycle/stop/control.rs`. `begin`
reserves the stop at t0 and sets the attached generation's stop flag. While one stop holds the
reservation, another `begin` gets `StopBusy`, which an admin row answers with the 503
`shutdown_in_progress`. `hand_off` commits the stop with one synchronous send and publishes its
budget. A signal's t0 is its arrival.

The driver runs six phases. Each logs `stop phase <name>` at info on the `gobby.daemon` target
when it ends (`phase` in `crates/gdaemon/src/lifecycle/stop/mod.rs`). The budget is
`crates/gdaemon/src/lifecycle/stop/budget.rs`. Every deadline is measured from t0.

1. W0, `admission_closed`. The driver takes the generation's exchange driver (`take_for_stop`).
   The stop flag has been set since `begin`, so no new frame reaches the worker. A frame already
   dispatched keeps running. A stop that will exit starts cutting the lease's periodic work here,
   before the marker. This phase closes the frame fence. Front-door admission is a separate gate,
   and it is reset only after W3.
2. W1, `marker_written`. An HTTP stop writes Python's two marker files,
   `shutdown_intent_active.json` and `shutdown_source.json` (`publish_intent` in
   `crates/gdaemon/src/lifecycle/shutdown_intent.rs`), in a blocking task bounded at 0.4 seconds
   (`MARKER_IO`). The bound ends at t0 + 0.4 s, or 0.4 seconds after a driver that started later
   than that. A write that fails or misses the bound is logged at warn, and the stop goes on. A
   signal stop writes no marker. The line is logged either way.
3. W2, `worker_terminated`. SIGTERM goes to the worker's process group whatever W1's outcome.
   The marker slot then closes, so a writer that is still running publishes nothing. The driver
   waits for the group leader, without reaping it, until the worker deadline. That is 28 seconds
   from SIGTERM (`WORKER_WAIT`: 1 second of entry slack, then Python's 27-second worst case,
   `DRAIN_TIMEOUT`). SIGTERM counts as sent no later than t0 + 0.5 s (`MARKER_IO` plus the
   0.1-second `SIGNAL_DISPATCH`), so the deadline is at most t0 + 28.5 s. Python's whole shutdown
   runs inside this phase (see Stop path above, and Stop order in
   `docs/contracts/runner-lifecycle.md`). The exchange driver keeps running through the wait, so a
   call in flight gets the worker's reply. When the wait ends, the exchange answers each queued
   request `Closed` and cuts the call in flight at the worker deadline at the latest (`drain_by`
   in `crates/gdaemon/src/lifecycle/worker_exchange.rs`).
4. W3, `worker_reaped`. The group is swept before the leader is reaped. When the leader exited
   in time, the rest of its group gets up to 1.5 seconds (`GROUP_EXIT_WAIT`, cut at the worker
   deadline) to leave on its own, and the members still alive then are killed. A leader alive at
   the deadline is killed with its group at once. The reap and the stderr settle end by the reap
   end, 0.5 seconds after the worker deadline (`KILL_REAP`). The driver then logs
   `stop drain: worker drained` at info on the `gobby.lifecycle` target, with the fields `pid`,
   `generation` (the wire generation), `code`, `signal` and `leader_killed`. It notes the child's
   exit to the recovery driver, which resets front-door admission, and ends the generation
   (`crates/gdaemon/src/lifecycle/backend/stop.rs:189-207`).
5. W4, `handoff_released`. A restart releases its handoff guard, bounded at 0.25 seconds
   (`T3_GUARD`) and at the teardown end. A stop that exits parks its guard for T3. The line is
   logged whether or not the stop holds a guard.
6. W5, `marker_read`. If the HTTP stop's marker writer is still inside its renames, the driver
   waits for it until the reap end. A writer still there at that point ends the stop with an exit
   and no respawn (`stop marker still pending; not respawning`), before this phase is logged.
   Otherwise the driver reads the marker as the base loop does after any exit. An HTTP stop
   follows its committed intent. A restart finishes its generation, releases the reservation and
   respawns the worker. A stop exits. A marker that disagrees with the committed intent is logged
   at warn and changes nothing. A signal stop always exits. A marker it reads supplies only
   whether terminals are drained.

A failed SIGTERM or a failed reap ends the driver with an error before W4. Teardown follows, and
any guard is parked for T3.

A stop that exits is followed by gdaemon's teardown, after the worker is gone:

| Phase | Line | Bound | Where |
|---|---|---|---|
| T1 | `jobs_ended` | 0.25 s (`T1_JOBS`) | `settle_pulse`, `crates/gdaemon/src/lifecycle/backend/teardown.rs` |
| T2 | `lease_released` | 1 s (`T2_LEASE`) | `release_lease`, `crates/gdaemon/src/lifecycle/backend/teardown.rs` |
| T3 | `handoff_released` | 0.25 s (`T3_GUARD`) | `release_parked_handoff_guard`, `crates/gdaemon/src/lifecycle/backend/stop.rs` |
| T4 | `services_stopped` | 1 s (`T4_SERVICES`) | `crates/gdaemon/src/state.rs` |
| T5 | `front_door_closed` | the teardown end | `by_teardown`, `crates/gdaemon/src/serve/ending.rs` |
| T6 | `exited`, or `reexec` | the teardown end | `end_runtime` and `log_end`, `crates/gdaemon/src/serve/ending.rs` |

- T1 to T4 each get their allocation from the moment they start, cut at the teardown end,
  t0 + 31.5 s (`TEARDOWN_END`). The four allocations sum to 2.5 seconds (`TEARDOWN`).
- T5 and T6 have no allocation of their own. The doors, the runtime owner and the runtime's
  blocking tasks are bounded only by the teardown end. Doors that miss it log
  `stop exceeded its budget` at error, and serve returns an error.
- T6 logs `reexec` when the process re-executes. That happens only after a restart committed
  while no spawn can follow, in a childless lifetime or a gated start, with no marker pending
  (`end_without_worker` in `crates/gdaemon/src/lifecycle/backend/stop.rs:288-301`), and only when
  no shutdown signal reached gdaemon before its end (`ServeExit::of` in
  `crates/gdaemon/src/serve.rs:129-134`). A restart committed during a crash backoff respawns the
  worker instead. Otherwise T6 logs `exited`.
- The teardown end is 0.5 seconds (`RUST_MARGIN`) inside the CLI's 32-second SIGKILL
  escalation (`DAEMON_STOP_ESCALATION_SECONDS` in `src/gobby/shutdown_budget.py`). The
  allocations sum to it: 0.4 + 0.1 + 1 + 27 + 0.5 + 2.5 = 31.5 seconds.
  `crates/gdaemon/src/lifecycle/stop/budget/tests.rs` pins the sum and reads the Python
  constants at test time.
- Teardown lines are logged only while a committed stop's budget is published. A restart that
  respawned has finished its generation, so it logs no T line.

A stop committed with no worker alive, during a crash backoff, a childless lifetime or a gated
start, runs
`stop_without_worker` (`crates/gdaemon/src/lifecycle/backend/stop.rs:241-286`). It writes the W1
marker under the same bound and slot, then releases or parks the handoff guard, then follows its
intent. It logs no W line. A writer still inside its renames when the slot closes gets 50
milliseconds (`SLOT_SETTLE`) to finish. A writer still there after that means the file system
stalled, and that stop does not respawn. A restart with no marker pending respawns the worker when
a spawn can follow, during a crash backoff (`run_stop_without_worker` in
`crates/gdaemon/src/lifecycle/backend/monitor.rs:281-293`). When no spawn can follow, in a
childless lifetime or a gated start, it asks the process to re-execute (`end_without_worker`). Any
other stop exits.

Through W2 the stop leaves front-door admission as it was, so a round that is `Open` forwards the
Stop hooks that arrive during the worker's grace. Only the reset after the reap at W3 changes it
(`note_child_exited`, `crates/gdaemon/src/lifecycle/backend/stop.rs:201-203`). After the
Stop-hook grace, which a stop runs and a restart skips (`_run_graceful_shutdown_sequence` in
`src/gobby/runner_lifecycle_shutdown.py:583-589`), Python closes its HTTP admission. The close is
`_close_http_admission` in `src/gobby/runner_lifecycle_shutdown.py`, and it sets
`http_admission_closed`. The worker's middleware in `src/gobby/servers/middleware/auth.py` reads
that flag and refuses requests from then on.

### Python-mode drain

Python mode keeps the drain it had before R6. It has no stop driver, gdaemon writes no marker,
and no stop phase line is logged.

- `drain_for_shutdown` in `crates/gdaemon/src/lifecycle/backend.rs` runs when gdaemon sees a
  shutdown signal. It stops the exchange first. Then `BackendChild::drain` in
  `crates/gdaemon/src/lifecycle/backend/child.rs` sends SIGTERM to the worker's process group, when
  gdaemon owns that group, and sleeps the whole `drain_timeout`, even when the runner exits sooner.
  `drain_timeout` is 17 seconds by default, set in `crates/gdaemon/src/lifecycle/backend.rs`. Then
  it sends SIGKILL to the group and reaps the leader, with the reap bounded at 5 seconds. When
  gdaemon does not own the group, the drain sends no signal and waits for the exit with no
  deadline.
- The drain logs `stop drain: worker drained` at info on the `gobby.lifecycle` target after the
  reap, with the same fields as a Rust-mode stop. A Python-mode runner has no wire generation
  (`worker_generation` returns `None`, `crates/gdaemon/src/lifecycle/backend/child.rs:223-226`), so
  the line records no `generation` field.

### Drains outside a stop

- Lease loss. In Rust mode, `drain_after_lease_loss` resets admission, stops the exchange and
  sends SIGTERM. It then drains as W2 and W3 do from that SIGTERM: a 28-second wait, then the
  sweep and the reap within 0.5 seconds. Python mode resets admission, ends the generation and
  runs the 17-second drain. Neither logs `stop drain: worker drained`.
- Retire. A Retire for the attached generation, sent when a written op call missed its deadline,
  takes the stop reservation. An admin stop that races it gets `StopBusy`. The Retire sends
  SIGTERM at once, drains as W2 and W3 do, and then releases the reservation. When a stop already
  holds the reservation, that stop's driver ends the worker instead.
- Announced exit. A worker that announces its own stop has `exit_grace` to exit before gdaemon
  drains it. The default is 60 seconds, set in `crates/gdaemon/src/lifecycle/backend.rs`. After
  the grace, Rust mode drains with `drain_until`: 28 seconds from SIGTERM, then the sweep and the
  0.5-second reap. Python mode drains with the 17-second drain.
- The `worker_terminated` and `worker_reaped` lines come from `end_worker`. A Retire's drain, a
  Rust-mode lease-loss drain and an aborted start's drain run it too, so those two lines also
  appear outside a committed stop. `drain_until` logs neither.
- An exit that no drain caused resets admission when gdaemon observes it. A restart intent
  respawns the worker as a new round.

## Caller-ownership facts

- `require_machine_owned` returns at once for a worker op, because no caller scope is bound
  (`src/gobby/hub/caller_scope.py`). `mcp_tool_policy` is the exception: for each phase it binds
  the scope user that its request's typed `authority` carries, so machine ownership is checked
  under that user.
- `is_daemon_execution()` reads `False` for a worker op, because no daemon-execution scope is
  set (`src/gobby/utils/session_context.py`).
- A native route that exposes a worker op must check machine ownership itself before it
  calls the op. The `daemon_execution` recipient exemption cannot fire from a worker op. These
  facts are frozen in the `ops.py` module docstring and are tested.

## Unknown outcome

- The Rust client makes exactly one exchange per call.
- A lost reply (a `ChannelError` on the exchange) is returned as a distinct unknown outcome for
  all three commands. It is never an error that invites retry, and the client never resends.
- For `initialize` and `invoke`, a reply that fails validation is also an unknown outcome,
  because the effect may already have happened. A handshake reply that fails validation is a
  protocol violation.
- A reply whose error code is outside its command's row in the per-command table is a protocol
  violation for `handshake`, and an unknown outcome for `initialize` and `invoke`.
- An unknown outcome on `handshake` or `initialize` ends the worker child. The next spawn takes a
  new generation, and the ended generation is refused as stale. R1 registers no lifecycle phase,
  so R2 inherits this rule for the phases it registers.
- R2's phase rule (Rust mode only). After a Ready handshake the supervisor sends `initialize` for
  each phase in declaration order and sends nothing after the first reply that is not `ready`. An
  unknown outcome on any phase ends the child, as above. A `failed` phase also ends the child, and
  the startup-progress row records the phase with a fixed error text. A `refused` phase refuses
  the supervisor for good with a fixed reason built from the phase id the supervisor sent, never
  from the worker's message, which goes to the daemon log only. An error from initialize's own
  set also refuses it for good, as `worker initialize failed: <class>`. A ready
  `runtime_services` finishes the start.
- Reconciliation belongs to the caller. Reconciling lifecycle phases belongs to R2. The
  caller chunk reconciles domain ops. An `op_failed` reply means the op ran and may have had a
  partial effect.

## runner_protocol

`runner_protocol` is an integer field of the gdaemon schema identity
(`src/gobby/storage/schema_identity_pin.py`). It appears inside `schema_identity` in the
handshake result. It is a separate counter from `protocol_version`, which versions this wire
format. A change to one never implies a change to the other.

## Corpus

`tests/contracts/worker_protocol.json` is frozen, with exact request and response bytes.
It has one version block (`protocol_version` 1) with 17 request cases and 5 response vectors.

- `credential` is `corpus-credential`.
- The handshake result's `schema_identity` is stored as the placeholder string
  `"$schema_identity"`. Replay substitutes that exact string with the canonical text of
  `expected_schema_identity()`. A corpus with a literal identity object fails the replay.
- The oversize cases (over 64 KiB and over 16 MiB) are built by the tests, not stored.
- The Rust tests read the same corpus through `CARGO_MANIFEST_DIR`.

## R1 hand-off

R1 wires the live boot. Each item lives in the section named after it:

- the transport and framing for the three commands: Transport and framing;
- the generation of each spawn: Generation;
- comparing the returned `schema_identity` with the installed identity: Credential and handshake;
- the credential, which is per spawn and rides its own inherited pipe: Transport and framing;
- the connection, bound to one child and private to the machine, which stands in for a per-command
  credential: Credential and handshake;
- unknown outcomes for lifecycle phases: Unknown outcome, where R2 inherits the rule;
- the runner-mode switch that selects the Rust handshake: the status line at the top of this file.

R1 registers no domain op and no lifecycle phase.
