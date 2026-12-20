# Hook ingress contract

`POST /api/hooks/execute` accepts a ghook envelope and returns the provider's
hook response. This document freezes the Python hub route for contributors
porting the route or implementing node forwarding. The HTTP corpus records the
hub wire behavior; it does not prove node parity.

## Request

Send `Content-Type: application/json` and `Authorization: Bearer <key>`.
ghook obtains the key through `gobby_core::local_token`; on a node this is the
machine-bound node key in `bootstrap.yaml`. Credentials are supplied at runtime
and never committed to the corpus.

The body is an envelope v1 JSON object:

```json
{
  "schema_version": 1,
  "hook_type": "Notification",
  "input_data": {"machine_id": "<machine UUID>", "message": "contract probe"},
  "source": "claude",
  "critical": false,
  "enqueued_at": "2026-01-01T00:00:00Z",
  "response_capability": "hook-response.v1"
}
```

`hook_type` and `source` are required. Supported sources are `claude`, `codex`,
`grok`, `droid` and `agy`. `input_data` defaults to an empty object; `critical`
defaults to false. `enqueued_at` and `response_capability` are request metadata.
`X-Gobby-Envelope-Id` identifies the spool file stem and enables deduplication.
`X-Gobby-Session-Id` supplies the platform session identity; it may be absent.

Managed PreToolUse and PermissionRequest hooks, including provider aliases, send
`X-Gobby-Live-Decision-Id` with a fresh canonical UUID. This header and
`X-Gobby-Envelope-Id` are mutually exclusive. The hub rejects a malformed live
ID or a live ID on an unsupported event with HTTP 400. Nodes forward these
requests and the response headers directly. The decision has no inbox request,
processing lease, or replay.

The route rejects a non-object with HTTP 400 `{"detail":"JSON object required"}`.
A missing or unsupported schema version gets HTTP 400, for example:

```json
{"detail":"Unsupported schema_version: None. Supported: 1"}
```

Missing required fields and an unsupported source also return HTTP 400:

```json
{"detail":"hook_type required"}
{"detail":"source required"}
{"detail":"Unsupported source: unsupported. Supported: claude, grok, codex, droid, agy"}
```

The unsupported source value in that detail is the submitted value.

A `hook_type` that is not a non-empty string, a number for example, gets
HTTP 400 `{"detail":"hook_type required"}` in the native door. Python ran such
a delivery through its adapter (D18 correction).

The corpus's `schema_version: 2` describes the recording format, independently
of envelope `schema_version: 1`.

Authority: [`_normalize_hook_request`](../../src/gobby/servers/routes/mcp/hooks.py)
and [`runtime_compat.py`](../../src/gobby/hooks/runtime_compat.py).

## Capability floor and successful response

The producer must advertise exactly `response_capability: "hook-response.v1"`.
Missing or other values are below the floor. Before claiming an envelope, the
route returns HTTP 200 with a provider-specific graceful allow response and the
message `Gobby hook error (non-fatal): hook-response capability below floor.
Tool execution will proceed normally.` The provider contract determines whether
the message is context or a system message.

Normal HTTP 200 carries the provider hook response unchanged, with an optional
`_gobby_delivery_receipt`:

```json
{
  "receipt_id": "<receipt UUID>",
  "original_envelope_id": "<envelope file stem>",
  "delivery_generation": 1
}
```

That object is the value of `_gobby_delivery_receipt`, not the entire hook
response. A receipt requires a database and a resolved session; a request with
no session row can return 200 without one. If writing a receipted response fails,
`ReceiptGuardedJSONResponse` releases the receipt for redelivery.

Authority: [`_graceful_error_response`](../../src/gobby/servers/routes/mcp/hook_responses.py)
and [`attach_delivery_receipt`](../../src/gobby/hooks/receipt_redelivery.py).

## Machine binding

`input_data` must carry `"machine_id"`. A request with verified front-door
identity must name that identity's machine. Any other request comes from the
hub's own ghook and must name the hub's machine. After the capability floor
check and before any envelope claim, a missing or different machine gets
HTTP 403:

```json
{"code":"hook_machine_mismatch"}
```

The native door adds three refusals with the same HTTP 403, where Python ran the
delivery (D18 corrections):

- When the hub's machine id is missing, every hook gets the 403, a hook with
  verified front-door identity included.
- A machine other than the hub's must be a UUID. A verified key whose machine
  is not a UUID gets the 403 even when the envelope names that machine.
- An agent token must be minted on the hub's machine. One minted on another
  machine gets the 403 even when the envelope names the hub.

Replaying the same envelope cannot change its machine, so the hub's inbox drain
quarantines a spooled envelope that gets this response and does not replay it.
Session lookups then bind only rows owned by that machine.

Authority: [`_envelope_machine_mismatch`](../../src/gobby/servers/routes/mcp/hooks.py)
and [`session_binds_event`](../../src/gobby/hooks/session_binding.py).

## Duplicate envelopes and replay

Only spooled requests use this protocol. An expired tool request left in the
inbox cannot authorize the original call. The drain discards it.

With `X-Gobby-Envelope-Id`, the route claims the envelope before adapter
execution and renews its processing lease. A duplicate with a stored terminal
response returns that same response with HTTP 200. A vanished or stale
processing marker may be reclaimed and executed again.

STOP and `turn_end` **block** responses have a 120-second grace: replay is
allowed only within that grace and when `processed_at` is at or after
`hooks/inbox/processed/.stop_replay_epoch`. Session start advances the epoch.
Aged or pre-epoch stop blocks are removed so execution can re-evaluate. This
bound does not expire ordinary PreToolUse denials.

Unreclaimed duplicates without a replayable response get HTTP 409:

```json
{"status":"processing","reason":"duplicate envelope already processing"}
{"status":"processed","reason":"duplicate envelope previously processed"}
{"status":"malformed_marker","reason":"duplicate envelope marker malformed"}
```

Authority: [`execute_hook`](../../src/gobby/servers/routes/mcp/hooks.py) and
[`envelope_terminal_response`](../../src/gobby/hooks/envelope_dedupe.py).

## Retryable failures

A live client requires both `X-Gobby-Hook-Verdict: evaluated` and a valid
provider decision response. An incomplete evaluation can return HTTP 503 with
`{"status":"retry","retry_kind":"no_verdict"}`. A missing verdict, a malformed
body, or backpressure refuses the tool. On an adapter or socket timeout the
spawned seat receives a denial. The unspawned seat receives a warning and the
host applies its ordinary permissions. An evaluated denial applies to both.

An uninitialized hook manager returns HTTP 503
`{"detail":"HookManager not initialized"}`. This is not a retry envelope;
it has no `status` or `retry_kind` fields. The native door answers it when a
delivery reaches adapter execution with no adapter bound, after the machine
check and the envelope claim, and it releases the claim first. Python answers
it before both. The ledger entry for `POST /api/hooks/execute` records that
order difference at the flip (D84).

Retryable failures release the processing claim and return HTTP 503 with one
of these bodies. ghook retains the spool envelope for retry:

```json
{"status":"retry","retry_kind":"preflight_timeout"}
{"status":"retry","retry_kind":"ingress_backpressure"}
{"status":"retry","retry_kind":"adapter_timeout"}
{"status":"retry","retry_kind":"authority_ended"}
```

`authority_ended` is native only. The native door answers it when the write
fence refused one of the hook's guarded transactions because its lease
lifetime's authority ended: the fence was revoked, or the epoch rose. It
outranks the hook's own result, a hold's answer and the request timeout, and
it carries no verdict header and no session credential. ghook denies a live
tool decision on it, as on every retry other than `adapter_timeout`. A request
that timed out leaves its claim to its worker, which releases it when that
worker ends refused. An inbox replay refused the same way releases its claim
and keeps its file for a pass under the next lifetime. The binding that
activates the inbox drain must run each replay inside a capture of the serve
pool; with none in force the refusal is not seen.

Authority: [`execute_hook`](../../src/gobby/servers/routes/mcp/hooks.py) and the
native door ([`execute.rs`](../../crates/gingress/src/execute.rs)).

## Receipt acknowledgement file

A live decision that has receipt-staged effects uses `live-<decision UUID>` as
its receipt carrier. Only a successful flush of the provider response creates
`hooks/inbox/live-<decision UUID>.json` with the acknowledgement below. An
ordinary decision with no staged effects creates no file. An abandoned live
receipt expires on the existing idempotency window. The daemon settles pending
acknowledgements for the resolved session before evaluating its next decision.

ghook spools `<gobby_home>/hooks/inbox/{c|n}-<ts13>-<uuid>.json`; the envelope
ID is the file stem. After a successful 2xx response with a receipt and successful
provider output, ghook atomically replaces that same file with:

```json
{
  "kind": "delivery-receipt",
  "receipt_id": "<receipt UUID>",
  "original_envelope_id": "<envelope file stem>",
  "delivery_generation": 1
}
```

A successful response without a receipt deletes the envelope file. A failed
provider-output write keeps the original envelope. Receipt acknowledgement is
generation-specific; this file is not another hook request.

Authority: [`envelope_filename`](../../crates/ghook/src/transport.rs) and
[`settle_delivered_inbox`](../../crates/ghook/src/dispatch.rs).

## Node forwarding

[Node-halves plan section 1.5](../../.gobby/plans/node-halves.md#15-node-hook-ingress-arm-category-code-depends-11-12-14)
owns the node forwarding implementation. It requires forwarding ghook's bearer
key and hub bytes, local claim/replay/renewal, receipt sweeping before forwarding,
finalization on hub 2xx, and release of claims on retryable outcomes. Hub 409
`processed` marks the local envelope processed; other failures release it.
A missing envelope ID or below-floor capability passes through without a local
claim. A client disconnect still permits finalization and releases an attached
receipt when delivery fails. Node behavior is proved against a fake hub in that
plan; these hub corpus cases make no node parity claim.

The recorded `hooks` family is `parity: "proxy"`, `origin: "python"`; see the
[HTTP corpus](../../tests/contracts/http/README.md).

_Last verified: 2026-10-15_
