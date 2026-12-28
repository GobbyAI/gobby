# Configuration Guide

Gobby uses a DB-backed daemon configuration for runtime settings, a small
bootstrap YAML file for pre-database startup settings, and project-local JSON
for repository verification and hook policy.

## Reactive runtime configuration contract

`ConfigRuntime` is the daemon's single runtime authority. It publishes immutable,
revisioned desired and active snapshots compiled from the typed registry and the
PostgreSQL `config_store`. Each operation captures one snapshot; consumers never
assemble configuration from individual rows.

Every persistent mutation is an atomic compare-and-swap against `config_state.revision`.
The response distinguishes the committed desired revision from activation state:
live keys activate in-process, restart keys remain pending until restart, and managed
keys change only through their named lifecycle action. A committed mutation remains
committed when local live activation fails and reports the failed-live keys.

## Defining a configuration key

Edit the canonical registry at `crates/gcore/assets/config/runtime_config_registry.json`.
Declare the value type, default, visibility, activation, and secrecy alongside
its validation schema. Define runtime limits as registry keys so they use the
same validation and activation rules as other settings.

From the repository root, regenerate the registry formatting, both Rust
configuration assets, and the [configuration key reference](./configuration-keys.md).
Then run the freshness checks.

```sh
UPDATE_GCORE_CONFIG_REGISTRY=1 cargo nextest run -p gobby-core --features postgres-pool --test runtime_config_registry
cargo nextest run -p gobby-core --features postgres-pool --test runtime_config_registry
```

Until #26054 removes the Python worker, update the Python configuration model
in the same commit. The worker still reads runtime keys, and the native
freshness test and Python contract drift test must agree on the checked-in
assets at each commit.

For a public key, re-record `tests/contracts/http/config_schema.json` and
`tests/contracts/http/config_values.json`, their entries in
`tests/contracts/http/v2_digests.json`, and the v3 `a1_config_*` and
`a1_publisher_*` cases. Update the public key count in
`schema_serves_the_public_contract_projection`. During the Python lockstep
window, also re-record the configuration and candidate validation corpora if
the accepted inputs or validation messages change.

## Configuration Sources

| Source | Scope | Purpose |
| --- | --- | --- |
| `~/.gobby/bootstrap.yaml` | Machine | Startup values needed before the PostgreSQL hub is open |
| `config_store` table in the PostgreSQL hub | Machine | Revisioned desired runtime overrides |
| Bundled MCP templates (`mcp/templates/*.yaml`) synced to `mcp_server_templates` | Hub | Template catalog; nothing is instantiated by `gobby install` |
| `.gobby/mcp/servers/*.yaml` / `~/.gobby/mcp/servers/*.yaml` | Project / machine | Instance YAML synced into `mcp_servers` |
| `secrets` table (`project_id` scoped) | Project then machine | MCP template secrets referenced as `$secret:<name>` |
| `.gobby/project.json` | Project | Project identity, verification commands, sandbox write roots, and project hook settings |

`~/.gobby/config.yaml` is an export/import artifact. Daemon startup reads the
bootstrap topology, registry defaults, and one coherent database snapshot.

## Runtime Configuration

`DaemonConfig` is the typed active projection. Registry defaults plus database
overrides produce its desired value; activation policy determines its active value.
Rows use canonical dotted keys such as `gobby-tasks.validation.candidates` and a
shared codec preserves scalar, list, object, and patterned-key values across Python,
Rust, HTTP, MCP, browser, and YAML surfaces.

Shared indexing behavior is configured under `indexing`. By default, `gcode`
respects `.gitignore`, `.git/info/exclude`, and global git excludes:

```yaml
indexing:
  respect_gitignore: true
  extra_excludes:
    - generated
    - "*.snapshot"
```

For gcode code indexing, `extra_excludes` accepts component-name glob patterns.
These patterns extend the built-in exclusions; they cannot re-enable built-in
excluded paths.

### Bootstrap

`~/.gobby/bootstrap.yaml` contains only values needed before the hub database is
available:

```yaml
datastore_mode: local
hub: false
database_url: "postgresql://gobby:<generated-on-first-install>@localhost:60891/gobby"
files_home: "/absolute/path/to/gobby-files"
postgres_pool:
  acquire_timeout_seconds: 5.0
  open_timeout_seconds: 30.0
  max_lifetime_seconds: 300.0
lease_heartbeat_timeout_seconds: 30
daemon_port: 60887
bind_host: "127.0.0.1"
websocket_port: 60888
ui_port: 60889
```

`database_url` is the sole PostgreSQL selector and the required connection
string for Gobby's Docker-managed container. PostgreSQL is the only runtime
hub. In `datastore_mode: local`, the host must be local or loopback. A remote
node uses `hub_daemon_url` and its machine-bound API key; it holds no
`database_url` (see [Nodes](#nodes)).
Local mode requires `files_home`, the owner directory for file storage: replace
the example with an absolute non-root path; `~` is rejected. Remote
mode instead requires `hub_daemon_url`, the owning hub's HTTP origin, and rejects
`files_home`. Local mode rejects `hub_daemon_url`. These checks are defined by
`_parse_mode_owner_fields` in `src/gobby/config/bootstrap.py`.
Startup fails when the DSN or managed service configuration is missing.

`datastore_mode` and `hub` together derive one of three run modes
(`BootstrapConfig.run_mode()`), reported by `GET /api/health` as `mode`:
`standalone` (`local`, `hub: false`), `hub` (`local`, `hub: true`), and `node`
(`remote`). `gobby datastores expose` sets `hub: true` when it promotes the
machine to hub. `hub: true` with `datastore_mode: remote` is rejected.

`postgres_pool` configures the daemon's PostgreSQL client pool. All three values
must be positive. These bootstrap values are resolved before `config_store` is
available and are not overridden by config-store rows or `PGPOOL_*` environment
variables.

`lease_heartbeat_timeout_seconds` sets the native daemon's maximum wait for a
supervised lease heartbeat reply. It defaults to 30 seconds and accepts a whole
number from 1 to 4294967295. The daemon reads the setting at startup. Connection
errors still cause immediate lease loss. Stop and restart waits retain their
existing limits.

Root bootstrap stores the local PostgreSQL DSN directly in `database_url`.
`bootstrap.yaml` is written with mode `0600`; keep that permission so the DSN
stays owner-readable only. Gobby-generated helper bootstraps also use
`database_url`; `database_url_ref` values are no longer supported.

#### front_door block

The optional `front_door` block configures the Rust front door (`gdaemon serve`),
which owns the public `daemon_port` and `websocket_port` and proxies to the Python
backend on loopback:

```yaml
front_door:
  enabled: true            # default; false keeps Python on the public ports (loopback-only)
  routes:                  # route family -> proxy | native | compare; absent = the family's compiled default
    health: native
    terminal_ws: proxy
  tls:
    mode: self-signed      # off | self-signed | files; off is refused on a non-loopback bind_host
    cert: ~/.gobby/tls/front_door.crt
    key: ~/.gobby/tls/front_door.key
    sans: [hub.tailnet.example, 100.64.0.10]
```

`enabled` defaults to `true`. It takes a boolean or, in either quoting, one of
`true`/`yes`/`on` or `false`/`no`/`off` in any case; both parsers accept the same set. `routes` maps a route family
name to `proxy` (forward to Python), `native` (served by gdaemon), or `compare`
(run both, log differences, return the proxied response). Any other value is a
parse error. Unknown family names are accepted, so a newer family can be
configured before this daemon serves it. A family with no entry takes its compiled
default, and `routes` is a test override, not an operator switch (see Family
activation and rollback below). Keys other than `enabled`, `routes`, and
`tls` are rejected, so a typo such as `enable: false` cannot silently leave the
front door on.

A disabled front door is loopback-only: `enabled: false` on a non-loopback
`bind_host` (including the wildcards `0.0.0.0` and `::`) is refused at parse
whatever `tls.mode` says, because Python then binds the public ports itself and
never reads the TLS block.

The `tls` block applies only with the front door enabled. `mode` defaults to
`off`, which serves plaintext and is refused on a non-loopback `bind_host`.
`self-signed` generates an ECDSA P-256 certificate and key at `cert` and `key`
(mode `0600`) on first start and never regenerates over existing files; `sans`
lists the DNS names and IP literals peers dial (the unspecified address is
rejected). `files` serves an operator-supplied PEM pair from `cert` and `key`.
gdaemon prints the certificate fingerprint (`sha256:` plus 64 hex digits) at
start so a remote peer can pin it.

One public port serves both audiences. gdaemon peeks the first byte of each
connection: a TLS ClientHello is served over TLS from any peer, and anything
else is served in plaintext only to a loopback peer. Local clients always dial
loopback (`127.0.0.1`, or `[::1]` for an IPv6 `bind_host`) unless `daemon_url`
is set. A concrete non-loopback `bind_host` gains a companion loopback listener
on the same port so that local dial always has a listener. The block is parsed identically by `src/gobby/config/bootstrap.py` and
`crates/gcore/src/bootstrap.rs`. It stays bootstrap-only and is never copied into
`DaemonConfig` or `config_store`.

Backend port offset: behind the front door, Python binds `127.0.0.1` on
`daemon_port + 100` and `websocket_port + 100` (60987 and 60988 by default).
`backend_ports()` in both modules computes the pair, and it rejects ports that
would exceed 65535. Choose public ports that leave room for the offset.

Changing bootstrap settings affects startup wiring. Restart the daemon after
editing this file.

Authentication is mandatory. Protected HTTP, MCP, memory, hook, and WebSocket
surfaces accept a hub-issued API key or a user-owned browser session;
there is no bootstrap or runtime switch that disables authentication.

Interactive first installation creates the canonical user, then assigns the
local machine UUID to that user in the same database transaction. A fresh
unattended install refuses account bootstrap and directs the operator to run an
interactive install. Startup requires exactly one installed user until account
selection exists.

Machine ownership is established only by installation or authenticated
enrollment. Hook and session ingress can refresh metadata for a known machine;
an unknown machine UUID is rejected and never claimed implicitly.

For multiple daemons sharing datastores across Tailscale, set each client to
`datastore_mode: remote`, keep its `bind_host` local, and point `database_url` at
the datastore hub. See [shared-stack.md](shared-stack.md) for exposure, secrets,
and upgrade requirements.

### Runtime Overrides

Use the `gobby-config` MCP server or HTTP configuration API for runtime changes.
Both transports call the same `ConfigValuesService` operations:

| Tool | Purpose |
| --- | --- |
| `get_config_schema` | Return the typed registry schema and field metadata |
| `get_config_values` | Return one coherent public desired/active snapshot |
| `patch_config_values` | Atomically set or unset values with revision CAS |

Example MCP calls:

```python
snapshot = call_tool("gobby-config", "get_config_values", {})
call_tool(
    "gobby-config",
    "patch_config_values",
    {
        "expected_revision": snapshot["revision"],
        "values": {"memory": {"enabled": True}},
        "unset": ["memory.crossref_max_links"],
    },
)
```

`get_config_values` exposes public registry entries only. Its response contains
`revision`, nested `desired` and `active` projections, `secret_set` metadata,
`pending_restart_keys`, and `failed_live_keys`. Secret payloads are always masked.

Every write supplies the revision from a cached snapshot. A stale revision returns
a retryable `revision_conflict`; refresh the snapshot before composing another
write. Successful responses report `committed`, `revision`, `changed_keys`, and
an `apply_status` of `applied`, `pending_restart`, `failed_live`, or
`reconcile_failed`. Persistence remains committed when live activation fails.

### HTTP Configuration API

The daemon exposes configuration routes under `/api/config`:

| Route | Purpose |
| --- | --- |
| `GET /api/config/schema` | Return the typed registry schema |
| `GET /api/config/values` | Return the public revisioned desired/active snapshot |
| `PATCH /api/config/values` | Apply a revisioned nested set/unset mutation |
| `GET /api/config/effective` | Return resolved active machine configuration |
| `GET /api/config/template` | Export daemon-owned desired values as masked YAML |
| `PUT /api/config/template` | Atomically replace daemon-owned desired values from YAML |
| `POST /api/config/export` | Alias the YAML export operation |
| `POST /api/config/import` | Alias the revisioned YAML replacement operation |
| `PUT /api/config/generation-endpoints/{name}/activate` | Probe and activate a named endpoint |
| `GET`, `POST /api/config/secrets` | List secret metadata or save a named secret |
| `DELETE /api/config/secrets/{name}` | Delete an unreferenced named secret |

`GET /api/config/effective` is an authenticated machine route. It requires the
local runtime bearer token, sets `Cache-Control: no-store`, reads one active
snapshot, resolves active secret references, and exports machine-visible keys.
Public-only and restricted-only keys stay outside this projection.

YAML is a daemon-only desired-override document. Replacement requires
`expected_revision`, validates the complete candidate before writing, preserves
masked secret references, restores omitted registry defaults, and commits the
daemon namespace in one CAS. Supplemental namespaces such as prompt overrides,
UI settings, and tool approvals remain intact. Managed keys use their lifecycle
route instead of YAML replacement.

### Environment And Secret Expansion

Revisioned public values and YAML replacement do not perform general environment
substitution. A string such as `${OPENAI_API_KEY}` is a literal input, not a request
to read the daemon's environment. Supply public scalar secret fields through the
secret-aware values API; it encrypts plaintext and rejects a literal `$secret:NAME`
as plaintext. Structured reference fields have their own schema-specific rules.

Persisted `$secret:NAME` references resolve through the encrypted secrets store.
YAML replacement accepts an explicit reference only when that named secret
already resolves; a masked export preserves the existing binding. This differs
from the scalar values API's plaintext-input contract.
The file-loading helper `expand_env_vars` in `src/gobby/config/_loading.py` supports
`${VAR}` and `${VAR:-default}` for its callers, but the revisioned values and
document services do not call that helper. Do not transfer its syntax to these APIs.
Public reads and YAML exports preserve secrecy through masks and `secret_set`
metadata. The authenticated effective route resolves only the active reference.

#### Family activation and rollback

Each route family's backend is its compiled default: the family's `default_backend`,
which is `proxy` until the family is ported and `native` once it is activated. A
family with no `front_door.routes` entry takes that compiled default. The native
surfaces the front door claims itself are always `native`, whatever the map says.

- Activation. A family changes backend only in its checkpoint's activation commit,
  which changes the compiled default. The change reaches a daemon only when that
  build is installed: `gobby cutover` builds and promotes the binary set, then
  restarts the daemon. Under a window hold, pass the hold's token with
  `--hold-token`.
- Rollback. Each promotion keeps the outgoing binaries as a generation under
  `~/.gobby/bin/generations/`. `gobby rollback list` shows the generations, and
  `gobby rollback restore <generation>` puts one back and restarts the daemon, which
  returns every family to the backend that generation compiled in. The version
  restored over is burned and refused by every later promotion, so the fix ships
  forward under a new version.
- Not an operator switch. `front_door.routes` stays a validated bootstrap key for
  test harnesses and isolated test daemons, where a test pins a family to `proxy`,
  `native` or `compare`. It is not how a family is activated or rolled back on a
  live daemon. Compare evidence from such a run is read with
  `gdaemon compare-report --since <unix seconds>`, which exits 1 on any difference,
  native error or mismatch, and on an empty window.

##### First activation: the runtime family

The runtime family (`/api/runtime` and `/api/config`, A1) is the first family to
activate, and every later family repeats these steps with its own names.

- Compiled default. The runtime family served through Proxy during development.
  The activation commit sets its `default_backend` to Native. An isolated home
  with no `front_door.routes.runtime` entry exercises that default.
- Harness mode selection. Tests pick the backend in a temporary home only, by
  writing `front_door.routes.runtime` as `proxy`, `compare` or `native` into that
  home's `bootstrap.yaml` and restarting the isolated gdaemon with the same
  binaries. `crates/gdaemon/tests/a1_native_replay.rs` replays every A1 corpus case
  natively with the backend down. Its `dormant_leg_replays_unchanged` uses
  explicit Proxy selection for the recorded HTTP and non-stdio MCP responses.
- Compare smoke. `tests/e2e/test_runtime_family.py` runs the family in `compare` on
  an isolated daemon, exercises its routes, and passes only when
  `gdaemon compare-report` exits 0 over that window.
- Backend-kill evidence. The same module routes the family `native`, kills the
  Python backend, and checks that the runtime routes still answer while a route no
  family claims returns the typed backend-down 503. With the backend killed, a
  managed challenge, a first handshake and a rotating second handshake still serve.
  A separate periodic test suspends the admitted Python worker after the first
  handshake and checks that the native rotation step persists one due successor.
- Cuts. Each ready family is its own checkpoint (ruling 49 in
  `docs/port/rulings.md`). The port coordinator cuts it once its dormant code has
  landed, its activation dependencies are met and its proof is green. Its activation
  commit changes `default_backend` to `native`, and the change reaches the live
  daemon only through `gobby cutover`. D13 once required a live Compare day before
  each native cut; for ready-family cuts ruling 49 drops it, so a family goes live
  the day it is ready. Non-family checkpoint cuts stay under the operator's authority.
  Compare stays an isolated proof: the Compare smoke above, the corpus replay and the
  forward rehearsal still run before the cut.
- The way back to Proxy. The E2E switches an isolated home to explicit Proxy,
  then clears the entry to exercise the compiled Native default with the same
  binary. After a cut, a misbehaving family takes a fix forward: a new commit,
  which may set the compiled default back to Proxy, ships through the next
  `gobby cutover`. Restoring a retained generation is an unrehearsed recovery that
  runs only on the operator's word.

## Nodes

Enroll a machine with `gobby auth login` using the
[shared-stack client setup](./shared-stack.md). Login writes the machine-bound
`api_key`, `api_key_id`, and pinned `hub_cert` into the node's bootstrap.
The node selects its hub with these fields:

```yaml
datastore_mode: remote
hub_daemon_url: "https://hub.example:60887"
api_key: "<machine-bound key from gobby auth login>"
api_key_id: "<key UUID from gobby auth login>"
hub_cert: "/absolute/path/to/pinned-hub-cert.pem"
```

Run `gdaemon serve` on the node. It takes the local PID claim, launches no Python
backend, and holds no `database_url`. Its front door relays HTTP requests to
`hub_daemon_url`. The native `POST /api/runtime/handshake/challenge` is answered
locally with the node's key before forwarding. WebSocket connections on the
node's WebSocket listener target the hub's `/ws`, preserving the query string.
An HTTPS hub requires the pinned certificate; an HTTP hub ignores `hub_cert`.
These paths are implemented by `NodeServices::prepare` in
`crates/gdaemon/src/state.rs` and `FrontDoor::handle` in
`crates/gdaemon/src/front_door/mod.rs`.

The node also opens an authenticated `/api/nodes/channel` WebSocket, sends its
version in a hello, and waits for the hub's acknowledgement. It sends a Ping
every 30 seconds and reconnects with exponential backoff from 1 to 60 seconds.
The hub updates the machine's heartbeat at admission and at most once per
60 seconds of Ping traffic. It rechecks key revocation every 25 seconds with a
four-second deadline, independent of incoming frames. Both ends use a
90-second idle deadline. Close codes in `crates/gdaemon/src/nodes/channel.rs` are:

| Code | Meaning |
| --- | --- |
| `1008` | Invalid hello |
| `1011` | Hello, admission, or pre-acknowledgement database check failed or timed out |
| `4401` | API key revoked |
| `4408` | Channel idle deadline expired |
| `4409` | A newer channel replaced this machine's connection |

With a valid API key, `GET /api/machines` returns `{"machines": [...]}` containing
only the caller's machines, ordered by `first_seen`, then `id`.
`GET /api/machines/{id}` returns one unwrapped machine object. Both expose `id`,
`ref`, `hostname`, `os`, `label`, `tailscale_name`, `first_seen`, `last_seen`,
`last_heartbeat_at`, `node_version`, and `connected`. Timestamps use RFC 3339;
nullable values remain `null`. `connected` is true only while the hub holds an
acknowledged live channel; standalone doors always report false. Missing key
identity returns `401 missing_auth`; malformed, missing, or foreign machine IDs
return `404 machine_not_found`; unavailable machine storage returns
`503 machines_unavailable`. The implementation is
`crates/gdaemon/src/nodes/machines_api.rs`.

## Core Runtime Sections

This section lists the high-signal sections most operators tune. The complete
shape is the `DaemonConfig` schema from `GET /api/config/schema`.

### Daemon And Network

```yaml
daemon_health_check_interval: 10.0
test_mode: false
cors_origins:
  - http://localhost:*
  - https://localhost:*
mcp_allowed_hosts: []

websocket:
  enabled: true
  ping_interval: 30
  ping_timeout: 10

ui:
  enabled: false
  mode: auto
  host: localhost
```

Ports must be between `1024` and `65535`. Timeouts and intervals must be
positive unless the field explicitly documents `0` as a special value.
Daemon bind host and HTTP/WebSocket/UI ports belong to bootstrap, not this
runtime fragment. Do not submit bootstrap keys to the values API.

#### MCP allowed hosts

`mcp_allowed_hosts` adds `Host` header values that the `/mcp` route accepts while
the daemon binds loopback (`127.0.0.1`, `localhost`, or `::1`; the default is
`127.0.0.1`). Set it when a proxy such as Tailscale Funnel forwards to the daemon
under a public hostname. The empty default keeps the loopback Host check unchanged.
While `mcp_exposure.mode` is not `off`, Gobby admits this node's Tailscale DNS name
itself, so the list is only needed for other hostnames.

- Each entry equals the forwarded `Host` header. A port-less Funnel request sends
  `node.tailnet-name.ts.net`. A Serve port sends `node.tailnet-name.ts.net:8443`.
  Append `:*` to accept any port.
- Config validation rejects entries with a scheme, a path, a wildcard host, or
  uppercase letters. Each entry also allows the matching `https://<entry>` Origin.
- Bearer authentication runs before the Host check. Without a bearer, every host
  gets `401`. With a bearer, an unlisted host gets `421 Invalid Host header`.
- On a non-loopback `bind_host`, the SDK skips the Host check, so the setting has
  no effect. The field is restart-required; apply it with `gobby restart`.

#### Tailscale exposure

The Web UI and `/mcp` exposures are recorded in hub config and restored on every
daemon start, so a reinstall or a move to another machine needs no re-setup. Both
default to `off`: a fresh install exposes nothing. Record them with the CLI, which
checks Tailscale before it records anything:

```yaml
ui_exposure:
  mode: off        # off | tailnet
  port: 443        # HTTPS port for the tailnet-only Web UI
mcp_exposure:
  mode: off        # off | tailnet | funnel
  port: 443        # HTTPS port for /mcp; Funnel allows only 443, 8443, 10000
```

- `ui_expose` in `bootstrap.yaml` is retired. The daemon refuses to start while it
  is present. Remove it, then run `gobby ui expose --port <port>`.
- The Web UI port may not equal the Funnel port. A Funnel port carries only `/mcp`,
  and Gobby refuses any other route on it.
- The node's DNS name comes from `tailscale status` on the machine that runs the
  daemon. It is never hardcoded.
- Both settings are restart-required. Apply a change with `gobby restart`.
- `gobby status` reports both exposures and Funnel state.

Recipe: `/mcp` public over Funnel, Web UI on tailnet port 8443

1. Record the tailnet-only Web UI: `gobby ui expose --port 8443`.
2. Publish `/mcp` over Funnel: `gobby ui mcp-expose --port 443 --funnel`. Funnel must
   be allowed for this node in the Tailscale admin console. If Tailscale refuses,
   the command exits with its error, removes any handler it just added, and records
   nothing.
3. Restart the daemon so it admits the node's name on `/mcp`: `gobby restart`.
4. Verify.

| Request | Expected |
| --- | --- |
| `GET https://node.tailnet-name.ts.net/` | `404`: only `/mcp` is served on the Funnel port |
| `GET https://node.tailnet-name.ts.net/api/health` | `404` |
| `POST https://node.tailnet-name.ts.net/mcp`, no bearer | `401` from Gobby |
| `GET https://node.tailnet-name.ts.net:8443/` from a tailnet device | `200` |

With a bearer, a host missing from `mcp_allowed_hosts` gets `421`, but the node's own
name is admitted automatically. A `404` on `/mcp` means the Serve path mapping
differs from this recipe. Check `tailscale serve status`.

To remove the public route, run `gobby ui mcp-unexpose`. Then restart, so the daemon
stops admitting the name.

#### Public `/mcp` keys

Give each Funnel client its own key. Do not reuse the enrolled key:

```bash
gobby auth key --mint grok-connector
```

The key prints once. Store it in the client. Then:

- `gobby auth key list` shows key IDs.
- `gobby auth key revoke <KEY_ID>` revokes one. Revoked keys stop authenticating. The
  bootstrap's current key cannot be revoked this way.

Caveat: a minted key is full-scope. It authorizes the same MCP tools as the enrolled
key, so anyone holding it can call every tool the daemon exposes over `/mcp`. Mint one
key per client, label it for that client, and revoke it when the client goes away.
Narrower scopes for public clients come with OAuth, tracked in #24360.

### Logging And Telemetry

```yaml
logging:
  level: info
  format: text
  dir: ~/.gobby/logs
  max_size_mb: 10
  backup_count: 5
  llm_max_size_mb: 50
  llm_backup_count: 5
  runtime_max_size_mb: 50
  growth_warn_mb_per_interval: 100

telemetry:
  traces_enabled: true
  metrics_enabled: true
  exporter:
    otlp_endpoint: null
    otlp_protocol: grpc
    otlp_headers: {}
    prometheus_enabled: true
```

`logging.max_size_mb` and `logging.backup_count` control formatted daemon and
parser log rotation. `logging.llm_max_size_mb` and `logging.llm_backup_count`
independently control the higher-volume `llm.log` surface. The 50 MiB default
keeps more feature-call history without enlarging other logs.
`logging.runtime_max_size_mb` is a health threshold for the append-only
`runtime.log`; it does not truncate the file.
`logging.growth_warn_mb_per_interval` controls the warning threshold for total
log-directory growth between resource-monitor samples.

On Windows, quote `logging.dir` and use forward slashes, for example
`"C:/Users/name/.gobby/logs"`. Point an external collector's `GOBBY_LOG_DIR` at
the same absolute directory.

`telemetry.exporter.otlp_endpoint` sends in-process spans from Gobby. External
log collection uses independent `filelog` receiver paths and an independent
collector backend exporter. See [Observability](observability.md#log-files) for
the eight-file taxonomy, rotation behavior, Prometheus queries, privacy notes,
and the tested collector deployment.

### MCP Proxy

```yaml
mcp_client_proxy:
  enabled: true
  connect_timeout: 30.0
  proxy_timeout: 30
  tool_timeout: 30
  tool_timeouts: {}
  search_mode: llm
  min_similarity: 0.3
  top_k: 10
  refresh_on_server_add: true
  refresh_timeout: 300.0
```

`search_mode` accepts `llm`, `semantic`, or `hybrid`. Embedding model settings
live in `embeddings`, shared by memory, skills, code index, and semantic tool
search.

### LLM Feature Routing

```yaml
chat:
  profile: feature_high
  candidates:
    - candidate: codex/gpt-5.6-sol
      reasoning_effort: xhigh
    - candidate: claude/opus
      reasoning_effort: high
gobby-tasks:
  validation:
    profile: feature_mid
```

Profiles take the enum values `feature_low`, `feature_mid`, and `feature_high`.
Feature configs select ordered `provider/model` candidates. Provider auth and
model discovery come from the provider CLIs, local compatible backends, shipped
catalog metadata, and secrets managed by the relevant provider integration.

### Decision classifier (`ai.decisions`)

`ai.decisions` is the default decision endpoint. `ai.decisions.overrides` routes one
decision type to its own endpoint. The keys are `choice`, `noul`, `score`, and `box`.
Each override is a full endpoint with the fields below. A type with no entry uses the
default. With no overrides, every type uses the default endpoint.

The contract is a System One-style decision: a caller sends a state and typed
questions, and the backend returns probabilities. Each wire adapts that
contract to its server. Gobby calls the configured endpoints. It never
starts, loads, or stops a decision server.

```yaml
ai:
  decisions:
    api_base: http://127.0.0.1:11434
    wire_api: systemone
    model: clef:27b
    identity_contract: response_version
    max_input_tokens: 8192
    max_request_bytes: 65536
    overrides:
      box:
        api_base: https://openrouter.ai/api
        wire_api: openrouter-decisions
        model: typesafe/jev-1.14-20261014
        api_key: $secret:OPENROUTER_API_KEY
```

This routes Choice, Noul, and Score to the local Ollama Clef model and Box to
OpenRouter's Jev model.

| Field | Default | Meaning |
| --- | --- | --- |
| `api_base` | unset | Endpoint base URL. Unset means this endpoint serves no decision type. |
| `wire_api` | `systemone` | `systemone`, `openrouter-decisions`, or `workers-ai`. |
| `model` | unset | Decision model. Required when `api_base` is set. |
| `api_key` | unset | Bearer token, or a `$secret:` reference. |
| `identity_contract` | unset | `model_card` or `response_version`. `model_card` requires `wire_api: systemone`. |
| `timeout_seconds` | `2.0` | Request timeout. |
| `max_input_tokens` | `8192` | Application budget for state plus questions. Must stay below the backend maximum. |
| `max_request_bytes` | unset | Optional cap on the compact UTF-8 JSON body, assets included. When set, it must be at least `4 * max_input_tokens + 3`. |
| `backend_max_state_tokens` | per wire | Whole-request token maximum: `65536` on `systemone` and `workers-ai`, `64000` on `openrouter-decisions`. |
| `backend_max_question_tokens` | `32000` on `openrouter-decisions`, else unset | State plus one question maximum. |
| `long_context` | `false` | Opt in to 262144-token limits and the long-context header. Not valid with `workers-ai`. |
| `failure_cooldown_seconds` | `60` | Seconds the endpoint stays unavailable after a failed request. |

Routing rules:

- `overrides` accepts only the keys `choice`, `noul`, `score`, and `box`. Each
  override needs `api_base` and `model`.
- Box runs only on `openrouter-decisions`. A `box` override on `systemone` or
  `workers-ai` fails at config load, naming the type, the `wire_api`, and
  `openrouter-decisions`.
- Without a `box` override, Box uses the default endpoint. If that endpoint is on
  `systemone` or `workers-ai`, a Box request fails before any dial with reason
  `unconfigured`.
- Limits, identity, cooldown, usage, and logs are per endpoint. A cooldown on one
  endpoint does not block another. A failure on one endpoint fails only the
  questions routed to it.
- Questions routed to the same endpoint share one request, whatever their types.
  For example, Choice and Noul on the default endpoint go in one request.

Each consumer has its own `mode`: `off` (the default), `shadow`, or `enforce`.
`enforce` also requires `evaluated_model` and `evaluated_backend`, which name
the recorded evaluation that justifies it. The consumers are described in
[LLM feature routing](llm-features.md#decision-consumers).

Request limits apply before any dial. A request over the token or byte limit
returns `oversize` and does not open the cooldown. A backend HTTP 413 returns
`http_status` and does open the cooldown. Every typed reason is listed in
[`gobby-decisions`](mcp-tools.md#internal-registries).

#### `systemone` wire

The default wire, `POST {api_base}/v1/systemone`. It serves Choice, Noul, and Score.
It refuses Box. Two local servers use it.

Kev, run by you on a local port:

```yaml
ai:
  decisions:
    api_base: http://127.0.0.1:8100
    wire_api: systemone
    model: jev-latest
    identity_contract: model_card
```

Local Clef, served by `clef_mlx.py serve`. It binds `127.0.0.1:8000` by
default. Keep it on `127.0.0.1`: the server has no authentication and fetches
any remote image URL a request names.

```yaml
ai:
  decisions:
    api_base: http://127.0.0.1:8000
    wire_api: systemone
    model: clef-flash
    backend_max_state_tokens: 16384
    identity_contract: response_version
```

The server's default limit is 16,384 tokens for the whole prompt, and by
default it truncates state silently. `backend_max_state_tokens: 16384` makes
the truncation guard catch that. The server echoes the requested `model`.

LM Studio, version 0.4.26 Build 4 or newer, serves `/v1/systemone` at the
server root. `api_base` takes the server root, because Gobby appends
`/v1/systemone`:

```yaml
ai:
  decisions:
    api_base: http://127.0.0.1:1234
    wire_api: systemone
    model: <identifier of the decision model you loaded>
    api_key: $secret:LM_STUDIO_API_KEY
    backend_max_state_tokens: <from your live capture>
```

- Load the decision model yourself, for example with `lms load <model>`, and set
  `model` to its loaded identifier. Gobby sends no load request.
- Set `backend_max_state_tokens` from your live capture. The wire default is
  unverified for LM Studio.
- Set `api_key` only when LM Studio's authentication is on.
- Whether a `/v1/systemone` request loads a named model just in time is
  unverified. Keep the named model loaded, or turn just-in-time loading off.

#### `openrouter-decisions` wire

The only wire that serves Box. Box needs Jev 1.14 and images of 280 to 1568 pixels
per side.

```yaml
ai:
  decisions:
    api_base: https://openrouter.ai/api
    wire_api: openrouter-decisions
    model: typesafe/jev-1.14-20261014
    api_key: $secret:OPENROUTER_API_KEY
```

Gobby sends `provider: {"zdr": true, "data_collection": "deny"}` on every
request. No config field controls it. The default limits are 64,000 tokens for
the whole request and 32,000 for state plus one question. `long_context: true`
raises them to 262,144 and sends the long-context header. OpenRouter's
acceptance of that header is **unverified**.

#### `workers-ai` wire (hosted Clef)

```yaml
ai:
  decisions:
    api_base: https://api.cloudflare.com/client/v4/accounts/<account_id>
    wire_api: workers-ai
    model: clef
    api_key: $secret:CLOUDFLARE_API_TOKEN
```

`model` is `clef` or `clef-flash`. The token needs Workers AI Read and Edit.
Cloudflare documents a 65,536-token context window and truncates long text
state to fit. Where it truncates, and how `usage.input_tokens` is scoped, are
unverified until the live capture.

#### Identity contracts

- `model_card` reads the server's `/v1/models` card. Only `systemone` servers
  expose one, and the card must carry the identity fields. Kev's card key names
  are unverified until the live capture.
- `response_version` takes identity from the response's `model`. A server that
  echoes the name you requested fails the alias check.

Neither Clef form nor LM Studio reaches `enforce` yet. Local Clef cards carry no identity, and the server echoes the requested
name. Hosted Clef has no documented versioning, and LM Studio's cards carry no
identity fields and name loaded instances, not versions. Both stay in `shadow`
and evaluation until a live capture passes the identity check.

#### Local Clef latency

These figures are community-reported on an M5 Max with text input. Gobby did
not measure them. Latency is at 1k and at 16k tokens:

| Conversion | Latency at 1k / 16k tokens |
| --- | --- |
| `clef-flash-4bit` (9B) | 0.31 s / 7.0 s |
| `clef-flash-8bit` (9B) | 0.34 s / 7.7 s |
| `clef-4bit` (27B) | 1.4 s / 26.0 s |
| `clef-8bit` (27B) | 1.5 s / 32.0 s |

The promotion gate's p95 bar is 1 s, and the default timeout is 2 s. The 27B
conversions exceed 1 s even at 1k tokens. Flash meets the bar only on short
states. `clef_mlx.py` also runs one request at a time, so concurrent consumers
queue.

`GET /api/llm/status` reports whether `decide` is available. The wire record
with the dated sources is `docs/evidence/decisions/wire-contracts.md`.

### Storage, Embeddings, And Memory

```yaml
databases:
  qdrant:
    url: http://localhost:6333
    api_key: null
    port: 6333
    collection_prefix: code_symbols_
  falkordb:
    host: 127.0.0.1
    port: 16379
    password: null
    graph_name: gobby_kg
    graph_search: true
    graph_min_score: 0.5
    rrf_k: 60

ai:
  embeddings:
    model: nomic-embed-text
    dim: 768
    api_base: null
    api_key: null

memory:
  enabled: true
  backend: local
  auto_crossref: false
  crossref_threshold: 0.3
  crossref_max_links: 5
  access_debounce_seconds: 60
  index_reshow_after_injections: 5  # memory-index re-show horizon, >= 1
```

The full `gobby install` and the `gobby install embedding` component accept
`--embedding-url`, `--embedding-provider`, `--embedding-model`, and
`--embedding-dim` to override the bundled provider defaults. Provider identity for a custom URL comes from fingerprinting the
server: Ollama answers `GET /api/tags`, LM Studio answers `GET /api/v1/models`,
vLLM's `/v1/models` entries carry `owned_by: "vllm"`, and any other reachable
`/v1/models` endpoint routes as generic `openai-compatible`. Pass
`--embedding-provider` to override that identification for custom endpoints.

When `--embedding-dim` is omitted alongside a custom URL or model, the
installer probes `/v1/embeddings` on the target endpoint to detect the dim. If
only the endpoint changed and the LM Studio or Ollama default model is still in
use, a failed probe falls back to that provider's default dim and the health
check verifies it. Custom models and generic `openai-compatible` endpoints must
probe successfully or pass `--embedding-dim` explicitly.

Embedding structure is managed configuration. Change `ai.embeddings.model`,
`dim`, `api_base`, `query_prefix`, or `catalog_key` through
`gobby embeddings switch` or `/api/embeddings/switch/*`. The switch lifecycle
stages new physical collections, records a durable journal, and flips the active
generation atomically; generation leases keep collection names pinned during
projection replay. `ai.embeddings.api_key` follows the normal live secret policy
and can be updated through the revisioned values surface.

The configuration model defaults to `nomic-embed-text` and 768 dimensions;
the installer selects provider-specific model IDs. Inspect
`gobby embeddings catalog` and the endpoint's served models before choosing a
replacement. For example, a server already exposing
`text-embedding-qwen3-embedding-4b` can be selected during installation:

```bash
gobby install embedding --embedding-url http://localhost:1234/v1 \
                        --embedding-model text-embedding-qwen3-embedding-4b
# --embedding-dim is auto-detected from the endpoint; pass 2560 to skip the probe.
```

A vLLM (or vllm-metal) embedding server is operator-started and serves one
model per process, so it always runs on its own port, separate from any vLLM
generation endpoint. The served model is resolved live from `/v1/models` and
the dim is always probed, never defaulted:

```bash
gobby install embedding --embedding-provider vllm --embedding-url http://localhost:8323/v1
# or switch an existing installation to a vllm-served catalog model:
gobby embeddings switch qwen3-0.6b-q8 --provider vllm --api-base http://localhost:8323/v1
```

`memory.backend` accepts `local` or `null`. Qdrant and FalkorDB connection
settings are required shared infrastructure even when embeddings are disabled;
memory-specific behavior lives under `memory`. Production startup requires the
managed Qdrant URL and FalkorDB credentials to be configured and healthy.

### Sessions

```yaml
session_summary:
  enabled: true
  profile: feature_low

message_tracking:
  enabled: true
  poll_interval: 5.0
  debounce_delay: 1.0
  max_message_length: 10000
  broadcast_enabled: true

session_lifecycle:
  active_session_pause_minutes: 30
  stale_session_timeout_hours: 24  # skips the one live session of a CLI still running on this machine
  expire_check_interval_minutes: 60
  transcript_processing_interval_minutes: 5
  transcript_processing_batch_size: 10
  transcript_archive_dir: null  # unset uses <GOBBY_HOME>/session_transcripts
  # Where each CLI keeps its transcripts. Only the native daemon reads these five keys.
  claude_transcript_dir: null  # unset uses ~/.claude/projects
  codex_transcript_dir: null  # unset uses ~/.codex/sessions
  droid_transcript_dir: null  # unset uses ~/.factory/sessions
  grok_transcript_dir: null  # unset uses ~/.grok/sessions
  agy_transcript_dir: null  # unset uses ~/.gemini/antigravity-cli/brain

context_handoff:
  warn_tokens: 200000
  block_tokens: 225000
  small_window_tokens: 256000
  small_window_warn_ratio: 0.50
  small_window_block_ratio: 0.75
  extended_window_tokens: 500000
  extended_warn_tokens: 250000
  extended_block_tokens: 300000
  warn_every_tool_calls: 5
```

Context windows strictly below `context_handoff.small_window_tokens` use the
configured warn and block ratios. Windows from `small_window_tokens` up to but
excluding `extended_window_tokens` use `warn_tokens` and `block_tokens`, as do
sessions without a known valid window. Windows at or above
`extended_window_tokens` use `extended_warn_tokens` and `extended_block_tokens`.
Warnings repeat at every turn start and after each configured number of tool
calls while pressure remains elevated.

### Tasks And Workflows

```yaml
gobby-tasks:
  enabled: true
  show_result_on_create: false
  expansion:
    enabled: true
    profile: feature_high
    default_strategy: auto
    timeout: 300.0
  validation:
    enabled: true
    profile: feature_mid
    max_iterations: 10

workflow:
  enabled: true
  timeout: 24.0
  debug_echo_context: false
  definition_regex_max_length: 2048

hooks:
  adapter_timeout: 26.0
  provider_timeout: 120
```

Docs leaf work can run inside
a parent epic's isolation context. Agent process termination is separate from
task lifecycle completion; agent runs still release resources through
`gobby-agents:end_agent_run`.

Rule authors should target semantic workflow events such as `turn_start`,
`turn_end`, `before_tool`, and `after_tool`. Provider runtime events are adapter
details below that authoring API. See [rules.md](./rules.md) for the complete
rule model.

`workflow.definition_regex_max_length` limits definition-supplied regular
expressions to 2,048 characters by default. Set a positive integer through daemon
configuration. Registry writes read the current setting, so changes apply to the
next sync, import, or API update without a restart. Command patterns, regex-valued
fields, condition helper regex literals, and Jinja `regex_search`/`regex_replace`
filter literals are checked before persistence. Rejection identifies the definition,
field, actual length, and configured limit. Existing rows are checked when rewritten.

Hook deadlines must stay strictly ordered:
`20 < workflow.timeout < hooks.adapter_timeout < 30 < hooks.provider_timeout`.
The fixed 20-second blocking-effect budget and 30-second ghook transport window
are part of the validation ladder. These runtime fields have live activation
policy; inspect the write response and active snapshot for application failures.
A `hooks.provider_timeout` change also requires `gobby install`
to rewrite provider settings. Claude caps `SessionEnd` at 60 seconds; Codex
keeps its enqueue-only `SessionEnd` hook at 3 seconds. Antigravity stores a `timeout` on every action in
`~/.gemini/config/hooks.json`; the bundled template uses 45 seconds through
`AGY_HOOK_TIMEOUT_SECONDS`. Unlike the other standard installers, that Antigravity
per-hook timeout is not rewritten from `hooks.provider_timeout`, so changing the
provider ceiling does not change Antigravity's 45-second action deadline.

### Code Index

```yaml
code_index:
  enabled: true
  maintenance_interval_seconds: 3600
  maintenance_index_timeout_seconds: 900
  nightly_repair_enabled: true
  nightly_repair_cron: "0 2 * * *"
  nightly_repair_timezone: null
  nightly_repair_timeout_seconds: 28800
  nightly_repair_concurrency: 1
  maintenance_log_file: ~/.gobby/logs/code-index-maintenance.log
  missing_root_purge_observations: 3
  embedding_enabled: true
  graph_enabled: true
  symbol_summary:
    enabled: true
    profile: feature_low
    candidates: []
    batch_size: 20
    max_concurrency: 2
    max_tokens: 100
  sync_worker_interval_seconds: 5.0
  sync_worker_projection_timeout_seconds: 300.0
  sync_worker_batch_size: 50
  sync_worker_breaker_failure_threshold: 5
  sync_worker_breaker_backoff_seconds: 30.0
  sync_worker_breaker_max_backoff_seconds: 900.0
```

`nightly_repair_*` schedules `gcode repair`. A changed indexer version uses the
configured timeout for its one-time full reindex; normal runs reconcile pending
local imports and graph projection drift.

gcode owns the supported language and content-extension set. Configure additional
path exclusions with `indexing.extra_excludes`.

### Hooks And Webhooks

```yaml
hook_extensions:
  websocket:
    enabled: true
    broadcast_events:
      - session-start
      - session-end
      - pre-tool-use
      - post-tool-use
    include_payload: true
  webhooks:
    enabled: true
    endpoints: []
    default_timeout: 10.0
    async_dispatch: true
```

Webhook endpoints support custom headers, retries, and blocking behavior through
the `can_block` flag. Failures remain fail-open by default; set `fail_closed: true`
on a blocking endpoint when transport or HTTP failures must block the action.

### Tool Approval And Chat

```yaml
tool_approval:
  enabled: false
  default_policy: auto
  policies: []

chat:
  profile: feature_high
  default_mode: plan
```

Tool approval policies use glob-style `server_pattern` and `tool_pattern`
entries with policy values `auto`, `approve_once`, or `always_ask`.

## Downstream MCP servers

MCP servers are **templates** plus **instances**. Bundled templates live under
`src/gobby/install/shared/mcp/templates/` and sync into `mcp_server_templates`.
`gobby install` instantiates none of them; it prints the catalog and:

```text
gobby mcp-proxy add-server <name> --template <template> [--global]
```

Instances are `mcp_servers` rows. Declare them as YAML and let sync expand the
template:

```yaml
# .gobby/mcp/servers/github.yaml  (project) or ~/.gobby/mcp/servers/github.yaml (machine)
name: github
template: github
enabled: true
values:
  token: $secret:github_personal_access_token
```

Project files instantiate into that project's scope; files under
`~/.gobby/mcp/servers/` instantiate as global. Name resolution is project first,
then global. Secret parameters accept a `$secret:<name>` reference only — never
a raw value. `gobby secrets set NAME` writes the current project's scope
(or `--global` for machine scope). After setting a secret, run
`gobby mcp-proxy refresh --server NAME`.

`~/.gobby/mcp-servers.json` is not live configuration. If the file is still on
disk, `gobby install` warns once and leaves it untouched; delete it when
convenient.

## Project Configuration

`.gobby/project.json` binds a repository to a Gobby project and stores
repository-local verification, sandbox, and hook settings:

```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "name": "my-project",
  "created_at": "2026-01-15T10:30:00Z",
  "verification": {
    "unit_tests": "uv run pytest tests/ -v",
    "type_check": "uv run mypy src/ --no-incremental",
    "lint": "uv run ruff check src/",
    "format": "uv run ruff format --check src/",
    "integration": null,
    "security": null,
    "code_review": null,
    "custom": {
      "frontend_tests": "cd web && npm test"
    }
  },
  "sandbox": {
    "extra_write_paths": ["var", "data/generated"]
  },
  "hooks": {
    "pre-commit": {
      "run": ["lint", "format"],
      "fail_fast": true,
      "timeout": 120,
      "enabled": true
    },
    "pre-push": {
      "run": ["type_check", "unit_tests"],
      "fail_fast": false,
      "timeout": 1800,
      "enabled": true
    }
  }
}
```

Verification commands are project-owned and should use the repository's normal
toolchain. For Python projects in this repo, use `uv run` commands. Gobby hooks
read this file through the project context utilities; task expansion also uses
the verification section when generating validation criteria.

The committed schema contains only repository-portable fields:

| Field | Purpose |
| --- | --- |
| `id` | Stable project UUID shared by every clone |
| `name` | Project display name |
| `created_at` | Project creation timestamp |
| `verification` | Named repository verification commands |
| `validation_detection` | Optional custom validation-command matchers |
| `sandbox` | Optional project-contained writable roots for spawned-agent sandboxes |
| `hooks` | Repository hook policy |

Commit `.gobby/project.json`. Gobby strips leftover `github_url`, `github_repo`,
`linear_team_id`, `linear_project_id`, `linear_sync_enabled`, `linear_synced_at`,
`parent_project_id`, and `parent_project_path` whenever it updates the file.
Worktree and clone isolation writes those parent fields to a gitignored
`.gobby/isolation.json` sidecar in the isolated checkout; tracked
`.gobby/project.json` stays byte-for-byte as git checked it out.

Task and memory state are database-owned and must stay untracked.
`gobby tasks backup` and `gobby memory backup` write machine-local snapshots to
`~/.gobby/backups/<project-uuid>/tasks.jsonl` and
`~/.gobby/backups/<project-uuid>/memories.jsonl`. The pre-push hook refreshes
these snapshots without staging or committing them. Explicit task restore and
memory restore commands remain available for disaster recovery and migration.

## Spawn Cap

The top-level daemon config key `max_active_agents` caps active agents per project.
It defaults to 20 and must be at least 1. Spawn admission and batch dispatch read
the active daemon configuration, so a live config update applies to subsequent spawns:

```yaml
max_active_agents: 20
```

## Packaging Diagnostics

`GOBBY_SKIP_UI_BUILD=1` skips rebuilding web assets during `uv build` and uses
the already staged `src/gobby/ui/web/dist/` files. This is useful for packaging
diagnostics when the UI assets are known current. It is unsafe for release
builds unless those staged assets were freshly built and verified.

## Validation Rules

All config updates are validated with Pydantic before they are accepted. Common
constraints include:

| Type | Constraint |
| --- | --- |
| Port | `1024` through `65535` |
| Positive timeout | Greater than `0` |
| Workflow timeout | Greater than `0` |
| Hook timeout policy | `20 < workflow < adapter < 30 < provider` (seconds) |
| Weight or threshold | `0.0` through `1.0` |
| MCP search mode | `llm`, `semantic`, or `hybrid` |
| Provider auth mode | `subscription`, `api_key`, or `adc` |
| Memory backend | `local` or `null` |
| Build isolation | `none`, `worktree`, or `clone` |

## Troubleshooting

### Daemon Uses The Wrong Port

Check `~/.gobby/bootstrap.yaml` first. The HTTP, WebSocket, and UI ports are
bootstrap values because the daemon needs them before the database is fully
loaded.

### Runtime Setting Does Not Stick

Read `gobby-config:get_config_schema` and `get_config_values`. Compare the key's
`desired` and `active` values with its schema activation policy. The public
snapshot includes defaults; it is not a list of stored override rows.
`pending_restart_keys` identifies values waiting for restart, while
`failed_live_keys` identifies committed values whose local activation failed.
Use `patch_config_values` with the snapshot's `revision` to change a value, or
put the canonical dotted key in `unset` to restore its registry default.

A `revision_conflict` requires a fresh read and a newly composed patch. A
`reconcile_failed` response still reports `committed: true`; inspect the next
snapshot and daemon diagnostics before taking recovery action. Do not replay a
committed mutation as though persistence failed.

When `hooks.provider_timeout` changes, rerun `gobby install` so the
Claude, Codex, Droid, and Grok client configurations receive the new
outer deadline.

### Secret Is Masked Or Missing

Masked secret values are intentionally skipped on save. Check `secret_set` to
distinguish a configured secret from an unset value without exposing its payload.
For a schema-designated secret field, the revisioned public values API accepts
a plaintext string and stores it through the encrypted secret service; it rejects
a literal `$secret:NAME` as plaintext. Do not print or log the submitted secret.
Use `unset` for removal. Named secrets and YAML reference preservation have
separate semantics; see [Environment And Secret Expansion](#environment-and-secret-expansion).

### MCP Server Does Not Connect

List templates with `gobby mcp-proxy list-templates` and instances with
`gobby mcp-proxy list-servers`. Confirm the instance is in the caller's project
or global scope, `enabled: true`, and that secret parameters resolve
(`gobby secrets set NAME` in the same scope, then
`gobby mcp-proxy refresh --server NAME`). Instance YAML lives at
`.gobby/mcp/servers/<name>.yaml` or `~/.gobby/mcp/servers/<name>.yaml`.

## See Also

- [configuration-keys.md](./configuration-keys.md) - Exact keys, key patterns, defaults, and allowed values
- [cli-commands.md](./cli-commands.md) - CLI command reference
- [memory.md](./memory.md) - Memory configuration and operations
- [observability.md](./observability.md) - Logs, metrics, traces, and collector deployment
- [rules.md](./rules.md) - Rule engine configuration
- [search.md](./search.md) - Search and embedding behavior
- [webhooks-and-plugins.md](./webhooks-and-plugins.md) - Extension development

_Last verified: 2026-10-12_
