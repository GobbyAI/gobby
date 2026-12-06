# Native WebSocket transport

This contract covers gdaemon's browser and direct WebSocket entries, the private
leg to Python, the worker-independent transport, and the family handler and
publish interfaces. It extends the transport in B3 of
`.gobby/plans/native-ws-transport.md` (#24622).

Code is the source of truth. Where this document names a symbol, the file and
symbol are given so a reader can confirm it.

## Entry modes and path claims

gdaemon's front door (`crates/gdaemon/src/front_door/mod.rs`, `FrontDoor::handle`)
recognizes two public entries. Each upgrade is handed to `NativeWs::accept` with
its entry mode; every other upgrade keeps the HMR splice.

| Listener | Request | Result |
| --- | --- | --- |
| Direct WS listener (`ws_listener = true`) | Any upgrade, any path | `EntryMode::Direct` |
| Direct WS listener | Non-upgrade request | 426 Upgrade Required, `Upgrade: websocket` |
| HTTP listener | Upgrade on `/ws` or `/ws/...` | `EntryMode::Browser` |
| HTTP listener | Any other upgrade (for example `/__vite_hmr`) | `ws::splice` to the HMR backend, unchanged |
| Either | Path under `/_gobby/` | Private handler; see [Private endpoints](#private-endpoints) |

Both public listeners share one `NativeWs` built in `crates/gdaemon/src/serve.rs`.
`is_browser_ws` (`front_door/mod.rs`) defines the browser claim as exactly `/ws`
or a path beginning with `/ws/`.

The compiled default is bridged. Each accepted socket uses a private leg and
joins the broker under the current binding generation. For the worker-independent
form, `NativeWs::with_leg_free(Some(settings))` takes the frame limit and
keepalive settings at construction and serves sockets with no binding or worker
dial. Those sockets survive worker retirement. `with_leg_free(None)` disables
the transport and preserves direct 503 or browser upgrade followed by 1013.
The handshake and earlier front-door refusal take precedence in either form.
CP-WAVE5-CUT supplies the configuration and switches the compiled default.

```mermaid
flowchart TD
    A[Public request] --> B{path under /_gobby/?}
    B -- yes --> P[publish::handle: bind or publish, else 404]
    B -- no --> C{native lease admin or backend refusal?}
    C -- yes --> R[Lease admin or 503 refusal]
    C -- no --> D[Authenticate and carry admission]
    D --> E{upgrade?}
    E -- no --> F{direct listener?}
    F -- yes --> G[426]
    F -- no --> H[normal routes]
    E -- yes --> I{direct listener?}
    I -- yes --> N[NativeWs::accept, Direct]
    I -- no --> J{/ws or /ws/...?}
    J -- yes --> M[NativeWs::accept, Browser]
    J -- no --> S[ws::splice to HMR backend]
```

## Credential owners

The front door authenticates and attaches `Admission` and any `ResolvedKey`
before native dispatch (`front_door/claims.rs`, `serve_phase`). An earlier
refusal such as resolver failure returns immediately. Forwarded identity headers
are stamped from the verified identity, and family callbacks receive the typed
`Caller` captured at upgrade. A confined browser's testing cookie requires
exact `/ws`, a loopback peer and Host, and a live signed scope. An ordinary
bootstrap API key admits without session authority even if it carries
`X-Gobby-Session-Id`.

| Entry | Bridged owner | Worker-independent refusal |
| --- | --- | --- |
| Direct | `WebSocketServer._authenticate` on the leg | Raw HTTP 401 for missing or non-Bearer authorization, or 403 for an invalid token that reaches the WebSocket owner |
| Browser | `server.auth_service.authenticate` on the leg | 101, then close 4401 `Authentication required` |

The bridged form forwards the Python owner's refusal. The worker-independent
form uses the already verified front-door identity and applies these entry
outcomes in `websocket/admission.rs`. See the SEAM-WS port record for the
direct testing-cookie and resolver-failure differences in the transport replay.

## Family handlers and lifecycle

`RouteTable` builds the WebSocket registry from the `WsFamilyPorts` declared by
Native families. A selected `WsClaim` runs with the connection ID, verified
caller and `WsSender`. A family can retain the sender for addressed text or
binary frames, await a write receipt, and close the connection. On a bridged
socket, an unclaimed frame keeps its opcode and bytes when forwarded to Python.
On a worker-independent socket, the broker handles subscription controls and
Rust answers application ping and unknown types.

A confined browser can send only allow-listed application types whose project
and session selectors agree with its signed scope at every depth. A refused
claim reaches neither a family handler nor the private leg. The uniform error
message is `Browser message refused`. Invalid JSON and non-object input keep the
broker's validation errors.

Browser broadcasts become eligible after the welcome enters the writer queue.
While a verified bridge awaits the private welcome, it observes public Close
and EOF. It holds early application frames within the existing socket queue
limits and replays them in order after the welcome write and connect hooks.
Connect hooks run after the welcome frame's write receipt. An admitted connection
runs disconnect hooks once, including after a failed welcome write. A refused
upgrade never enters that lifecycle. On-loop handlers finish before the next
application read. Off-loop handlers retain ordering for the same key, with
different keys able to run concurrently. Retirement cancels non-durable work
before attachment and then session cleanup. Daemon shutdown deactivates the
families, closes both forms with 1001, runs the disconnect hooks and then gives
durable work the existing bounded drain. The terminal host and retention stop
after that.

## In-process publisher

`FamilyContext::publisher` exposes `FramePublisher` in `gcore`. It uses the same
broker for filtered text/binary fanout and for server-side subscription on a
single connection. This shares the browser confinement and recipient eligibility
checks with Python publish. A targeted `WsSender` uses the same connection's
writer and retirement path. The private bind and publish endpoints remain
available to Python while the hybrid daemon runs.

## Private endpoints

Two private routes live under `/_gobby/ws/`, served by
`crates/gdaemon/src/websocket/publish.rs`:

| Route | Method | Purpose |
| --- | --- | --- |
| `/_gobby/ws/bind` | POST | Installs a binding for one generation |
| `/_gobby/ws/publish` | POST | Applies publish and subscribe operations for the current generation |

Any other path under `/_gobby/` returns 404, and so does any method other than
POST on these two routes. `/_gobby/ws/bridge` is not a public route: a public
request to it gets 404, and it is reachable only as the leg target gdaemon dials
on loopback (see [Bridge leg](#bridge-leg)).

### Proof

`NativeWs::prove` (`transport.rs`) runs before any request body is read. All three
checks must pass:

1. The transport peer is loopback (`is_loopback`).
2. `x-gobby-front-door` equals the shared front-door secret (constant-time compare).
3. `x-gobby-backend-token` authorizes against the supervisor `TokenSlot`
   (`BackendConfig.write_token`, kept on `RuntimeState`).

A failed proof returns 403 and changes no state.

### Bind

Body: a JSON object with exactly `max_message_size`, `ping_interval` and
`ping_timeout` (`deny_unknown_fields`). Each is a positive integer; the two ping
values are seconds. A body must open with `{`.

On success gdaemon mints a fresh 128-bit generation (32 hex characters) and returns
`{"generation": "<hex>"}` with 200. Installing a binding retires the previous
generation's legs with 1012 `Service restart`.

### Publish

Body: `{"generation": "<hex>", "ops": [...]}`, with no unknown fields. Each op is
either a publish (`filter` object plus `frames` array of strings) or a subscribe
(`leg` number plus `events` array of strings). Nothing applies unless the proof
passes and the generation is current. Ops then apply in order. A subscribe
changes only a private leg of that generation. One that names any other
connection, such as a leg that has since closed, is skipped and the rest of the
batch applies. Filtered publishes may reach either transport. Success returns 204.

## Status codes and limits

| Where | Condition | Status |
| --- | --- | --- |
| Private | Path other than the two routes, or non-POST | 404 |
| Private | Proof fails (peer, front-door secret, backend token) | 403 |
| Private | Body is not a JSON object or fails the schema | 400 |
| Private | Declared `Content-Length` over the limit, or body grows past it | 413, unread |
| Private | Publish frame larger than the bound for its generation | 413 |
| Private | Publish generation is not current | 409 |
| Private | Bind while shutting down | 503 |
| Public | Malformed or unsupported upgrade handshake | 400 or 426, from the handshake check |
| Public, direct | No ready bridged leg, or worker-independent mode disabled | 503 (`BackendState::Down`) |
| Public, direct | Owner refusal with a 4xx or 5xx status | That status, with the owner's body |
| Public, browser | No ready bridged leg, or worker-independent mode disabled | 101, then close 1013 |
| Public, browser | Owner refusal | 101, then the owner's close code |

Limits, with their sources:

- Bind body: 4 KiB (`BIND_LIMIT`, `publish.rs`).
- Publish body: 16 MiB (`PUBLISH_LIMIT`, `publish.rs`).
- Public frame: the bind's `max_message_size` per bridged generation, or the
  worker-independent constructor's `max_message_size`.
- Connect, handshake and first private frame share 2 s (`READY_TIMEOUT`).
- Private send and close deadlines: 2 s and 1 s (`transport_support.rs`).
- Broker queue per connection: 16 batches and 64 MiB (`broker.rs`).
- Keepalive: a ping every `ping_interval` seconds, and a pong wait of
  `ping_timeout` seconds. A missed pong closes with 1011 `keepalive ping timeout`.

## Bridge leg

`NativeWs::accept` opens one private leg per public upgrade. The leg request is a
client handshake to the backend's `/_gobby/ws/bridge` on loopback. It carries:

| Header | Value |
| --- | --- |
| `x-gobby-front-door` | The front-door secret |
| `x-gobby-ws-generation` | The captured generation |
| `x-gobby-ws-entry` | `direct` or `browser` |
| `x-gobby-ws-path` | The public path and query |
| `x-gobby-ws-leg` | The connection id as a decimal number |
| `x-forwarded-for` | The canonical public peer address |
| `x-forwarded-proto` | `https` when the public request said so, else `http` |

Public request headers copied to the leg, first value only: `authorization`,
`cookie`, `x-gobby-break-glass`, `origin`, `user-agent`, `x-gobby-user-id`,
`x-gobby-machine-id`, `x-gobby-key-id`. Nothing else from the public request
reaches the leg. Client-supplied `x-gobby-ws-*` and `x-forwarded-*` headers are
never copied.

The bridge (`native_bridge.py`) refuses the leg unless the peer is loopback, the
pair secret matches, the generation equals the publisher's current generation,
and each synthesized header arrives at most once. A duplicated synthesized header
is refused. The client scope keeps only the copied headers above.

### bridge_ready

The bridge's first private frame must be:

```json
{"type": "bridge_ready", "version": 1, "generation": "<hex>", "admitted": true}
```

For a refusal, `admitted` is `false` and the frame adds one of:

- Direct: `status` (number) and `body` (string).
- Browser: `close_code` (number) and `reason` (string).

Only `bridge_ready` at version 1 for the captured generation is read. Anything
else, a missing frame, or a late frame fails closed as unavailable.

## Public close codes

| Code | Reason | When |
| --- | --- | --- |
| 1001 | `Server shutting down` | `NativeWs::shutdown` closes both public forms and bridged legs. Once shutdown has begun, also a private leg that ends without a close frame or whose token stops authorizing |
| 1009 | `Message too big` | A public frame exceeds the bound |
| 1011 | `keepalive ping timeout` | Pong missed |
| 1011 | `Bridge unavailable` | The private leg ends without a close frame before shutdown has begun |
| 1011 | `Broadcast queue overflow`, `Broadcast send timed out` | Broker limits |
| 1012 | `Service restart` | A new generation replaces the binding, or the backend status stops authorizing the token |
| 1013 | `WebSocket server unavailable` | Browser entry without a ready bridged leg or with the worker-independent form disabled |
| 4401 | `Authentication required` | Browser owner refusal |

Closing a public socket waits at most 1 s (`CLOSE_TIMEOUT`, `transport_support.rs`),
so a shutdown does not hold a connection open past one second. Sends to a private
leg wait at most 2 s (`PRIVATE_SEND_TIMEOUT`).

## Generation and retirement

- A bind mints a new generation. The previous binding's legs close with 1012, and
  the new binding starts with no legs.
- `retire_on_backend_change` re-checks the binding's token each time the backend
  status changes. A binding whose token no longer authorizes is removed, and its
  legs close with 1012, or with 1001 once shutdown has begun. Each check runs under
  the binding lock, so a delayed change never retires a replacement that proved its
  own token.
- `NativeWs::begin_shutdown` refuses later binds with 503 and admits no new socket.
  Open sockets keep relaying until `NativeWs::shutdown` closes both public forms
  with 1001.
- The runtime owner calls `NativeWs::shutdown` once the families have deactivated,
  before the terminal host and retention stop and the write fence is revoked
  (`end_services`, `crates/gdaemon/src/state_services.rs`). It does so only when the
  process is ending. A standby, a lost lease and a restart of the terminals keep the
  sockets open.
- Under a committed stop, that step is cut `T4_SERVICES` before the stop's end, so the
  terminal host and retention keep their allocation. A cut during the durable drain
  aborts the work left, as the drain's own 2 s bound does. `serve_owned`
  (`crates/gdaemon/src/serve/owned.rs`) calls `NativeWs::shutdown` again after the owner
  ends, using the same cut. Once the cut has passed, the fallback can still retire
  sockets and returns without waiting for unfinished hooks or starting another drain.
  It is the only shutdown call when the owner never started a lifetime.
- A publish whose generation is no longer current is refused with 409, and nothing
  in it applies.

## Python publisher

`NativePublisher` (`src/gobby/servers/websocket/native_publish.py`) is attached to
`WebSocketServer.native_publisher` by `init_servers` (`runner_init/servers.py`) only
when the supervisor fd and front-door secret are both present in the environment
(`native_publisher_from_environment`). Without both, the publisher is `None` and
startup is unchanged.

When a publisher is attached:

- `WebSocketServer.start()` calls `publisher.bind()` before ready and serves no
  `websockets` listener. A bind failure raises, and `_start_websocket_server`
  records it as a subsystem failure.
- `BroadcastMixin.broadcast` hands the encoded frames to `publisher.publish` and
  skips local fanout. gdaemon's broker owns fanout and subscription filtering.
- `publish` and `subscribe` are synchronous and return a future. Each call takes its
  place in the queue order when it is made, and its operations enqueue after every
  earlier call's, even when encoding yields to the loop. The future resolves to `None`
  when its operations are settled or dropped. Cancelling a call before it queues its
  operations leaves none behind. A later call still enqueues after every earlier call,
  including one cancelled while it waits for its place.
- A call captures the publisher's generation when it is made. An operation whose
  generation has ended by the time it enqueues is dropped, and its future resolves to
  `None`.
- A frame that fails to encode fails its call with the encoding error. No operation of
  that call is queued.
- Calls waiting for their place or encoding count as one place each against
  `MAX_RETAINED_OPS` and `MAX_WAITING_FUTURES`, together with queued operations. A call
  whose encoded operations would exceed either cap fails the generation at its exchange
  and queues none of them, and its future resolves to `None`.
- A `publish` with frames declares `source_bytes`, the size of the payload its frames
  encode from. Admission reserves those bytes against `MAX_RETAINED_BYTES` together with
  the queued encoded bytes, so a call that would exceed the byte cap fails the generation
  before it encodes. The reservation ends at the call's exchange, where its encoded bytes
  are checked against the cap together with the queued bytes and the reservations of
  calls still waiting, and then counted until settle. A call without frames charges its
  message's filter JSON, which is its own payload.
- `stop()` cancels calls still waiting for their place or encoding, so awaiting their
  futures raises `CancelledError`. Calls whose operations are queued settle to `None`.
  `BroadcastMixin.broadcast` catches only `TypeError` and `ValueError`, so a broadcast
  that `stop()` cancels raises `CancelledError` in its caller.
- A workspace event is encoded by `canonical_json_async`, which yields to the loop about
  every 64 Ki characters of output (`CANONICAL_PIECE_CHARS`) and returns its buffer
  without a copy. Its fragment frames are built by `fragment_event_async`, which yields
  between 48 KiB base64 input blocks. Each frame's publish literal is encoded in string
  slices of 8 KiB and yields about every 64 Ki of literal output, so each encode step handles
  about one 64 KiB piece. The operation and request bodies are each joined once, as single
  copies. The bytes equal the generic encoders' (`canonical_json`, `fragment_event`, and
  `json_dumps` of `json_dumps` of each frame), so subscribers see the same frame bytes as before.
- Ordering caveat: a workspace event is encoded before its publish takes its place. A
  direct broadcast that starts during that encode can enqueue ahead of it. Lifecycle
  publications are serialized by the lifecycle worker, so their order is unchanged.
- `broadcast_session_event` does not return early for an empty client set in this
  mode, because the broker may still have subscribers.
- `WebSocketServer.stop()` drains terminals before `publisher.stop()`, so no fanout
  starts after the stop.
- A publish call splits into operations of at most 4 MiB encoded (`PUBLISH_CHUNK`), kept in
  frame order. A frame larger than that goes alone in its own operation. No frame is
  refused or dropped by the split.
- A POST carries whole operations up to 1 MiB (`MAX_BATCH_BYTES`), or one larger operation
  alone. This bounds each request's latency under the 15 s `REQUEST_TIMEOUT`; it is a
  mitigation, not a demonstrated cause of the timeouts. A failed publish logs its batch
  size and elapsed time. The 16 MiB publish limit above is gdaemon's bound. It covers one
  frame at the default 5 MiB `max_message_size` with every byte escaped, about 10 MiB.
- A publish or bind that outlives `REQUEST_TIMEOUT` is ambiguous: its generation retires,
  the door unbinds, and the publisher rebinds on `REBIND_INTERVAL`. The 15 s deadline
  covers the host-load loop stalls seen in the logs; it does not cure a sustained bind
  stall.
- `spawn_agent` admission waits up to `front_door_wait()` (40 s) for a rebind before it
  refuses with "native WS front door unbound", so a transient unbind does not fail a
  pipeline spawn step. An unbind that outlasts the wait still refuses.

Python-only mode (no publisher) is unchanged.

## Retired and remaining paths

Native application claims route `/ws` and `/ws/...` to the selected transport.
Other HTTP-listener upgrades, including `/__vite_hmr`, retain the existing
splice. The Python endpoints (`src/gobby/servers/_app_ui.py`) and Python
subscription handlers still serve Python-only mode. S3-FREEZE proves the
worker-independent path. S3-DELETE removes the private-leg form.

## Cutover proof

gdaemon is promoted only through `promote_workspace_binary_set`
(`src/gobby/install/bin_set_coherence.py`), which signs each staged binary and
writes the identity stamp. The port coordinator runs the cutover and proves the
candidate with `gdaemon schema plan` before promotion. Read the installed sha256
from `~/.gobby/bin/`.

_Last verified: 2026-12-02_
