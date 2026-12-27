# HTTP contract corpus

Recorded request/response cases for the HTTP surface that gdaemon's front door
proxies. pytest (`tests/contracts/test_http_corpus.py`) and the Rust harness both
replay them. The corpus is the parity gate for every Stage 2 native takeover: a
family flips from `proxy` to `native` only when gdaemon's handler replays its
cases equal.

## Case format

The `hooks_recorded` family freezes `POST /api/hooks/execute` as `parity: "proxy"`,
`origin: "python"`; see [Hook ingress](../../../docs/contracts/hook-ingress.md).
Its operator-authenticated cases cover an envelope v1 Notification without a
session row, replay using the same fixed envelope ID, a below-floor capability,
and rejection of a flat body without `schema_version`. Replay order is material:
`hooks_execute_replay` follows `hooks_execute_ok` on the same isolated daemon.
An envelope must name the daemon's own machine, as the hub's ghook stamps it, so
these cases carry the isolated daemon's fixed `machine_id`
(`21000000-0000-4000-8000-000000000002`).
Envelope version 1 is independent of corpus version 2.
The `hooks` family is gdaemon's dormant native door on the same path. Its one case,
`hooks_execute_missing_auth`, satisfies the parity check only; `hooks_ingress.rs` covers
the door itself. The recorded cases move to `hooks` when the door is activated.

The `webhooks` family stays on Proxy by default. Its `webhooks_list_missing_auth`
case pins the front door's 401 for `GET /api/webhooks` while the backend is down.
`hooks_webhooks.rs` covers the native list and test routes.

Each case is one JSON file at `schema_version` 2:

```json
{
  "schema_version": 2,
  "name": "health_ok",
  "family": "health",
  "backend": "up",
  "credential": "none",
  "request": {"method": "GET", "path": "/api/health", "query": {}, "headers": {}, "body": null},
  "response": {"status": 200, "headers": {"content-type": "application/json"}, "body": {"status": "@mask@"}},
  "mask": ["/response/body/status"]
}
```

- `name` matches the file stem.
- `backend` is the state of the Python backend behind the front door while the
  case runs: `up` or `down` (see [Backend state](#backend-state)).
- `request` is an executable recipe: the exact method, path, query, headers, and
  JSON body Python sends. It never holds an `Authorization` or runtime-grant
  header, and every value in it is a fixed non-secret constant.
- `response` is the normalized recording: the status, the allowlisted headers,
  and the body after secret redaction and masking.
- `mask` lists the RFC 6901 JSON pointers of volatile fields.

The loader rejects any case whose `schema_version` differs from the manifest's,
or whose `backend` is missing or neither `up` nor `down`.
A `schema_version` bump re-records every case.

## Manifest

`manifest.json` holds:

- `schema_version`, the corpus version;
- `cases`, the case file names in replay order;
- `families`, one entry per family: `{"parity": "proxy" | "native", "origin": "python" | "gdaemon"}`.
  - `parity` is the route backend the Rust harness replays the family under.
    A family is `native` when gdaemon implements it, and `proxy` otherwise.
    A family whose default backend is Proxy stays `proxy` until its activation,
    even when it serves through claims, as `ui` does.
    The parity guard requires a registered family whose router serves routes to declare
    `native` even while its default backend remains Proxy, as for `cron`, `hooks`,
    `memory`, `pipelines`, `projects`, `sessions`, `skills`, `templates` and `webhooks`.
    The Templates case checks that its native credential-free GET refusal matches the Python
    recording when the backend is down.
    `auth` is `native`; its three cases are grant refusals on `POST /api/embeddings`
    and satisfy the parity check only, while the v3 corpus covers its own routes.
  - `origin: python` families are recorded from the live e2e daemon. Their `up`
    cases are replayed by both harnesses.
  - `origin: gdaemon` families are authored from a gdaemon contract, such as the
    typed 503 the front door returns while the backend is down. Python neither
    records nor replays them.

## Backend state

Every case declares `backend`, and each harness replays a case only in that
state:

- Python replays and records only `up` cases of `origin: python` families,
  against the isolated front-door e2e daemon, whose backend is always up.
- Rust replays every case. An `up` case runs against a stub backend that serves
  the recorded response. A `down` case runs against a bound, non-listening
  loopback address that refuses connections.

Python cannot produce a `down` response, so `down` cases are authored by hand
from the gdaemon contract and never recorded. `front_door_backend_down` is the
typed 503 for a path the front door proxies. `health_backend_down` is the same 503 from
gdaemon's native `health` handler, which also sets `x-gobby-served-by: gdaemon`.
`code_index_backend_down` is the front door's 503 for a request under
`/api/code-index` that the native family does not claim. It is a POST because the
Compare soak scores every GET under a registered family's prefix.
`ai_embedding_switch_backend_down` pins the same 503 for a POST to the embedding
switch status path. The native status handler serves GET, so this request falls
through to the backend and is excluded from Compare soak scoring.

## Credential recipes

`credential` names the headers added immediately before Python sends a case.
They are materialized fresh on every run and never persisted:

- `none` adds nothing.
- `operator` adds the isolated daemon's operator bearer
  (`daemon_auth_headers(daemon_instance.gobby_home)`).
- `grant` adds `BoundaryHarness.grant_headers()`: the operator bearer, an
  encoded runtime grant, and the principal's identity headers.

The Rust harness replays against a stub backend and needs no credential.

## Response headers

Only these response headers are recorded and compared, on both sides:
`cache-control`, `content-type`, `retry-after`, `x-gobby-user-id`,
`x-gobby-machine-id`, and `x-gobby-key-id`.

## Normalization

Normalization applies to the copy the recorder writes and the copy replay
compares. The request that is sent is never normalized.

1. **Secret redaction** runs first, on every body, whatever `mask` says and
   whether or not a value varies. The value of any object key named `dsn`,
   `password`, `api_key`, `token`, `deployment_token`, `payload_checksum`,
   `signature`, or `proof`, at any depth, becomes `"@secret@"`.
2. **Masks** then replace each pointed-at value with `"@mask@"`, keeping the key.
   A pointer to an absent field leaves it absent. `~0` and `~1` unescape to `~`
   and `/`.

`mask_vector.json` is the shared vector (`{"input", "mask", "expected"}` per
entry) that both the Python and Rust helpers must reproduce, including a
redaction entry.

Masked fields in the first corpus:

- `health_ok`: `status` and `hook_runtime` depend on the host's services,
  `install_dir` on the checkout path, and `gterm_host` on the terminal host
  process.
- `config_values`: the per-fixture temporary `terminal_host/socket_dir`, under
  both `desired` and `active`.
- `runtime_handshake`: both `fencing_epoch` fields; the grant's `issued_at` and
  `expires_at`; and each capability's `valid_until` and `credential_generation`.
  It also masks `capabilities/postgres/role_name`, which the database derives
  from the deployment token, machine, project, and generation.

Every other grant field keeps its recorded value. `schema_identity` pins the
migration set, so a new migration re-records `runtime_handshake`.

The current schema identity is defined in
[`src/gobby/storage/schema_expected_identity.json`](../../../src/gobby/storage/schema_expected_identity.json)
and recorded in [`runtime_handshake.json`](runtime_handshake.json). These files
are the source of truth for the migration version, checksum, and asset root.

## Re-recording

From the worktree root, against the isolated test hub:

```bash
GOBBY_RECORD_HTTP_CONTRACTS=1 DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test GOBBY_TEST_PROTECT=1 uv run pytest tests/contracts/test_http_corpus.py -k test_record_http_contracts
```

The recorder sends each committed case to a fresh front-door e2e daemon and
rewrites its file in place. The requests, credentials, and masks stay as
committed. Record twice and diff the results: any value that differs between
the two recordings needs a mask. Then run the module without the variable to
confirm that every case replays equal.
