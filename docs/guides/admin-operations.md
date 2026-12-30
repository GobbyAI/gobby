# Admin Operations

Admin operations cover local daemon access, authentication, secrets, service
management, config import/export, portable pack/unpack, setup state, and
diagnostics.

## Mental Model

Gobby is local-first, but the daemon still has operator responsibilities. Admin
operations change local machine state, project state, service state, or backed-up
runtime state. Treat them as operational actions, not normal code edits.

Use the CLI for machine-level operations. Use HTTP admin routes for status and UI
diagnostics. Use secrets for credentials instead of committing values into config
or docs.

The CLI examples in this guide are operator procedures. Agents use domain MCP
tools for task lifecycle and other supported domain operations. A request for
documentation or diagnostics does not authorize a live restart, secret rotation,
restore, or datastore exposure. Rehearse mutations in isolated state.

## Quick Start

Check the daemon:

```bash
uv run gobby status
```

Set local UI auth:

```bash
uv run gobby auth credentials
```

Store a secret:

```bash
uv run gobby secrets set LINEAR_API_KEY --category integration --stdin
```

Check service state:

```bash
uv run gobby service status
```

Dry-run a backup pack:

```bash
uv run gobby pack --dry-run
```

## Authentication

Daemon API auth uses hub-issued API keys. Local `gobby install` provisions this
machine's key in the owner-only `$GOBBY_HOME/bootstrap.yaml` `api_key` field.
Clients send the key as a bearer credential; gdaemon validates it with the hub
and forwards verified identity to Python. Remote nodes enroll with
`gobby auth login` after configuring their hub connection. Keys belong to a user
and machine; provision each node separately.

Browser authentication uses the canonical user stored in PostgreSQL. Reset the
sole installed user's Argon2id password with:

```bash
uv run gobby auth credentials
```

Password reset revokes every `auth_sessions` row for that user, so existing
`gobby_session` cookies stop working. The caller must sign in again. The
browser session cookie is `gobby_session`.

HTTP auth routes:

```text
POST /api/auth/login
POST /api/auth/logout
GET  /api/auth/status
```

### Break-glass access

Daemon startup creates an owner-only `break_glass` credential beside its bound
bootstrap file (default `~/.gobby/break_glass`), with mode `0600`. An existing
credential is never rewritten. This provides HTTP operator access when the hub
cannot validate ordinary credentials. Send it from a loopback peer:

```bash
curl -H "X-Gobby-Break-Glass: $(cat ~/.gobby/break_glass)" \
  http://127.0.0.1:60887/api/projects
```

The daemon checks the observed peer address, file ownership and permissions.
Remote peers and WebSocket connections cannot use this credential. Managed-grant
routes still require a valid grant. The credential is never logged or copied to
clients, and managed sandboxes are denied read and write access. If startup cannot
create it, the daemon warns with its path and continues without this recovery aid.

Temporary credential files live in the owner-only `.break_glass-staging` directory
beside the bootstrap. Managed sandboxes cannot read or write that directory.

If an existing credential is empty or partial, startup reports its path and a
repair hint. Remove the damaged file at that path and restart the daemon to
recreate it. Valid existing credentials remain unchanged.

### Rotate The API Key

Rotate the node's enrolled bootstrap key:

```bash
gobby auth key --show
gobby auth key --rotate
gobby auth key list
```

The command mints a replacement, atomically publishes it to the owner-only
bootstrap, verifies it against the hub, and revokes the previous key. If it
reports uncertain publication or failed revocation, inspect `--show` and `list`
and follow its recovery instructions before revoking an extra key.
Rotation invalidates outstanding managed capability tokens because their signing
key derives from the bootstrap API key. Restart spawned agents after rotation.
Dedicated keys created with `gobby auth key --mint LABEL` remain valid until
explicitly revoked.

Use the authenticated key routes: `POST /api/auth/keys` issues a key for the
caller's machine, `GET /api/auth/keys` lists its user's keys, and
`DELETE /api/auth/keys/{key_id}` revokes one. Save an issued key immediately;
the plaintext is returned only when issued.

Provision a replacement, update the client's `api_key` in its owner-only
bootstrap or explicit key file, and verify access before revoking the previous
key. Explicit revocation takes effect immediately. Verify that the revoked key
returns `401` and the replacement succeeds. Do not distribute one machine's key
to other nodes; enroll those nodes separately.

### Flag-day gterm activation

The first activation of the API-key frame handshake requires a terminal-host
cutover. The Orchestrator coordinates this procedure:

1. Send a global notice through `gobby-agents:send_message` naming the terminal
   interruption. The daemon's own restart hold notice does not mention terminals.
2. Wait for a quiet window with no live spawned worker or close validator.
3. Write an owner-only restore manifest under `~/.gobby/`. Record each native
   terminal's terminal id, cwd, launch command, bound session ref, and seat.
4. Request the host's `host_shutdown` through its authenticated control socket.
5. Promote the coherent `gcode`, `gdaemon`, and `ghook` set using
   `promote_workspace_binary_set`. Promote gterm separately using
   `stage_and_promote_binary_file`, then restart the daemon from the main checkout.
6. Have each owner restore its terminal from the manifest and prove its restored
   session binding to the Orchestrator.
7. Verify the restored bindings. The daemon sends DAEMON BACK itself once it is
   healthy; do not send another.

Later API-key rotations need no terminal drain: gterm reads the bootstrap key on
every frame `Hello`. Spawned agents still need restarting because rotation
invalidates their managed capability tokens. The host control socket continues
using its separate daemon-only control credential.

Source: `crates/gterminal/src/host/control.rs` (`host_shutdown`) and
`crates/gterminal/src/host/frames.rs` (key read during `Hello`), with binary
set promotion in `src/gobby/install/bin_set_coherence.py` and gterm promotion in
`src/gobby/install/bin_freshness_promotion.py`.

### Manual Verification Matrix

Run the HTTP checks with a valid hub-issued API key in `GOBBY_API_KEY`:

```bash
BASE="${GOBBY_DAEMON_URL:-http://localhost:60887}"
: "${GOBBY_API_KEY:?Set a valid hub-issued API key}"

for path in /api/health /api/admin/startup-progress; do
  curl -fsS "$BASE$path" >/dev/null
done

test "$(curl -sS -o /dev/null -w '%{http_code}' \
  "$BASE/api/admin/status")" = 401
test "$(curl -sS -o /dev/null -w '%{http_code}' \
  -H 'Authorization: Bearer invalid-token' \
  "$BASE/api/admin/status")" = 401
curl -fsS -H "Authorization: Bearer $GOBBY_API_KEY" \
  "$BASE/api/admin/status" >/dev/null

# FastMCP's streamable HTTP endpoint is /mcp.
curl -fsS "$BASE/mcp" \
  -H "Authorization: Bearer $GOBBY_API_KEY" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  --data '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"auth-check","version":"1.0"}}}'
```

Then verify clients that acquire the token automatically:

```bash
uv run gobby tasks list --limit 1
uv run gobby mcp-proxy call-tool gobby-tasks list_tasks \
  --json-args '{"limit":1}'
```

In a disposable repository with installed Gobby hooks, create a commit and
confirm the hook completes without a `401`:

```bash
git commit --allow-empty -m "chore: verify authenticated Gobby hook"
```

Finally, open the Web UI, log in with credentials from `gobby auth credentials`,
open Chat, and confirm chat frames continue across `/ws`. This checks the browser
cookie and WebSocket bearer bridge together.

## Secrets

Use `gobby secrets` for local credentials:

```bash
uv run gobby secrets set NAME
uv run gobby secrets set NAME --stdin
uv run gobby secrets list
uv run gobby secrets get NAME
uv run gobby secrets delete NAME
```

Secret values are not printed by normal list output. Reference stored secrets as:

```text
$secret:NAME
```

Prefer secrets for API keys used by integrations, services, and workflows.

`secrets get NAME` checks existence; it does not reveal the value. Select scope
with `--project` or `--global`, which are mutually exclusive. Without either,
the CLI selects the registered current project when available, otherwise global
scope. An unknown explicit project fails rather than falling back to global.
The `set` command uses a hidden prompt or stripped stdin and rejects empty values.

`gobby secrets rekey --posture key-file|passphrase` rewraps the data-encryption
key without re-encrypting every secret. Preserve recovery material and arrange
supported passphrase delivery to noninteractive services before changing posture.
See the [secret contract](../contracts/secrets.md).

## Service Helpers

The service CLI installs and manages the daemon under the host service manager:

```bash
uv run gobby service install
uv run gobby service status
uv run gobby service enable
uv run gobby service disable
uv run gobby service uninstall
```

On macOS this uses launchd. On Linux it uses systemd. Service environments do not
inherit all shell variables, so put required values in `~/.gobby/bootstrap.yaml`,
Gobby secrets, or managed config instead of relying on an interactive shell.

## Configuration Export And Import

The Configuration API exports and imports UI-managed configuration:

```text
POST /api/config/export
POST /api/config/import
```

## Pack And Unpack

`gobby pack` creates a portable archive of its selected state. It can include a
PostgreSQL logical dump, bootstrap config, machine ID, secret material,
transcripts, summaries, services, hooks, certs, scripts, current project
`.gobby`, hub-owned files, and Qdrant/FalkorDB Docker volumes. Its inventory is
defined in `src/gobby/cli/pack.py`; it is not a copy of every local file.

Common commands:

```bash
uv run gobby pack --dry-run
uv run gobby pack gobby-pack.tar.gz
uv run gobby pack --no-docker
uv run gobby pack --no-transcripts
uv run gobby unpack gobby-pack.tar.gz --dry-run
uv run gobby unpack gobby-pack.tar.gz
```

Packing may stop daemon or service components to create a consistent snapshot.
Coordinate that window and use `--dry-run` before a real pack on active machines.
Dry-run lists contents; it does not prove restore success.

Unpack requires the destination's existing files-home configuration and preserves
that root when merging bootstrap. It skips archived `machine_id` unless
`--restore-identity` explicitly selects same-machine disaster recovery.
`--force` suppresses overwrite confirmation; `--no-postgres` and `--no-docker`
skip those restore payloads, not every service lifecycle action. A failed
extraction can leave partial state and stopped services. Inspect the failure
before restarting or repeating the restore.

## Verified Hub Backups

Use `gobby hub-backup --output DIRECTORY --json` for a staged, restore-verified
hub backup. The output directory must be absent and outside the source files
tree. Inspect the published manifest and each store's archive/restore evidence;
an existing archive alone is insufficient. The normal command coordinates a
stopped-daemon maintenance window and restores prior daemon lifecycle.

`hub-backup restore` verifies the manifest and requires the daemon stopped plus
an explicit `--database-url` target. It restores hub files, PostgreSQL globals
and data, and reconciles principals. It does not automatically restore every
Qdrant/FalkorDB artifact. `--clean` drops database objects and `--yes` skips
confirmation. Rehearse against an isolated target and follow
[Hub Backup Disaster Recovery](cli-commands.md#hub-backup-disaster-recovery).

## PostgreSQL Operations

`gobby postgres install` invokes the shared PostgreSQL installer. Inspect its
reported installation/configuration result before assuming the datastore is ready.

For a PostgreSQL-only logical backup, stop the daemon, then use
`gobby postgres backup --output DIRECTORY`. This verifies the database backup;
it does not capture hub files or other datastores. Use the verified hub backup
workflow above when those artifacts are also needed.

`gobby postgres restore DUMP_OR_DIRECTORY` restores into the configured target
database and refuses while the daemon is running. Rehearse against an explicitly
configured isolated target first. `--clean` drops existing objects, `--yes` skips
confirmation, and `--allow-unverified` bypasses normal archive verification.
Preserve failure output and keep a partially restored target stopped until its
state is understood.

`gobby postgres scoped-roles --json` lists active managed execution roles without
credential material. `gobby postgres force-revoke-run EXECUTION_UUID` revokes all
roles for one execution, confirming unless `--yes` is supplied. Coordinate the
affected execution before revoking its access. A pending retry is an incomplete
revocation, not a successful cleanup.

Use `gobby postgres force-revoke-run EXECUTION_UUID --release` to release the
operator revocation and allow the run to re-handshake, confirming unless `--yes` is supplied.

## Lifecycle And Recovery

Start and restart from the main checkout. Startup validates native/schema
identity, claims the singleton, starts local managed services, and waits for
health and readiness. Remote mode skips local Compose lifecycle. An accepted
OS service request alone does not establish readiness.

`gdaemon` owns the active-daemon PostgreSQL lease, standby promotion and drain.
Python reads the native runtime row for grants; it does not acquire the lease
or fence writes. A normal SIGTERM to `gdaemon` drains its backend before
releasing native ownership. Native Windows local daemon operation is unsupported;
install and run Gobby inside WSL 2. Remote-mode Windows remains supported.

Lease administration uses an operator bearer key. The operator switch ships
the native `gobby lease` commands for these routes.

| Command | Method | Route | Behavior |
| --- | --- | --- | --- |
| `gobby lease status [--json]` | GET | `/api/admin/lease/status` | Reports active/standby mode, holder PID and heartbeat age. |
| `gobby lease promote [--json]` | POST | `/api/admin/lease/promote` | Promotes a standby when the lease is free. A held lease or a still-open lease lifetime on this daemon returns HTTP `409`. |
| `gobby lease recover --yes [--stale-after SECONDS] [--json]` | POST | `/api/admin/lease/recover?stale_after_seconds=30` | Recovers a verified stale owner and attempts promotion. A fresh owner or a still-open lease lifetime on this daemon returns HTTP `409`. |

The recovery threshold defaults to 30 seconds and can be fractional. It must
be greater than zero and at most 86,400 seconds. The CLI exits `2` before
sending a request if `--yes` is missing or the threshold is invalid. A refused
runtime requires a full restart. Node mode runs without a singleton lease.

Stop/restart can be refused by maintenance ownership, protected cron runs, or
pending handoffs. Inspect the reported blocker. `--wait` defers eligible work;
`--force` and `--wait` are mutually exclusive and do not bypass every gate.
Native terminals survive ordinary daemon restarts; `--terminals` drains them.

For schema disagreement, use the coherent [cutover procedure](release-guide.md#local-install-check).

## Rolling Back A Cutover

Every promotion of a managed binary first keeps the outgoing installed binaries as a
generation under `~/.gobby/bin/generations/`. A generation is named by its id or its
sequence number.

The native `gobby rollback` command manages these generations with `list`,
`pin GENERATION`, `pin extend GENERATION`, `unpin`, `burn`, and `hold`. These
verbs ship with the operator switch. Use the checkout CLI for the restore
procedure below while the Python CLI is available. Native restore is tracked
as a separate port step.

```bash
uv run gobby rollback list [--json]
uv run gobby rollback pin GENERATION --until TIME [--task REF]
uv run gobby rollback pin extend GENERATION --until TIME
uv run gobby rollback unpin GENERATION
uv run gobby rollback burn GENERATION [--bin NAME]
uv run gobby rollback restore GENERATION [--bin NAME ...] [--all] [--hold-token TOKEN] [--wait]
```

`--until` takes an ISO-8601 time (a naive time is local time) or `+<N>m` or `+<N>h`.
`list` marks each generation as pinned, held, or installed (its gdaemon matches the
installed gdaemon). A pin keeps its generation past pruning until its `--until` time.

`restore` puts a generation back as the installed binaries. Without options it
restores gdaemon alone; `--bin` names members and `--all` restores every member the
generation records. Before anything stops, it checks the retained files, the probed
versions, any window hold, and, for a partial set, the installed schema identity.
It then stops the daemon with restart intent, replaces the members through the
install promotion entry points, verifies each restored version, and starts the
daemon. Before the stop it applies cutover's stop admissions (protected cron runs and
unresolved handoffs); `--wait` defers them instead of refusing. A daemon whose
answer to the protected-run check cannot be read (an error status or a malformed body)
also refuses, and `--wait` cannot help: stop it with `gobby stop --force`, which also
skips the wait for unresolved handoffs, then run the restore again. If the restore fails
after the stop, the daemon stays stopped and the error names the members replaced.
A replaced version that differs from the restored one is burned, and a burned version
is refused by every later promotion, so the fix ships under a new version. `burn`
forbids a generation's recorded version of a binary by hand.

A window hold keeps the generations from the earliest one that holds the installed
bytes onward while it is unexpired, and refuses every managed-binary promotion without
its token:

```bash
uv run gobby rollback hold set --task REF --until TIME [--session ID]
uv run gobby rollback hold extend --hold-token TOKEN --until TIME
uv run gobby rollback hold status [--json]
uv run gobby rollback hold clear [--path CHECKOUT]
```

`hold set` prints `hold token: ...` once and refuses while another hold is unexpired.
`hold status` never prints the token. `gobby cutover --hold-token TOKEN` and
`gobby install --hold-token TOKEN` present the token to their promotions.

The landing freeze is turned on or off by the `set_landing_freeze` tool (`on`, `reason`,
and an optional `task_id`). `task_id` binds an on freeze to a task; the binding needs
that task's claim and is accepted only with `on=true`. A bound freeze refuses new landings
for everyone except its claim holder, and only that holder may change it. An unbound
freeze refuses every new landing. A freeze governs ref movement only: a candidate that is
already landed still reports landed while it is set. `hold clear` also clears a freeze that is on and bound to
a task in the checkout at `--path` (default: the current directory), even when no hold
is stored. An unbound freeze is left alone.

`hold clear` is operator-only. It refuses a spawned seat before it clears anything, and it
refuses a caller with no spawn marker that cannot read the operator's bootstrap credential,
the same condition `rollback restore` applies. The refusal message begins with
`spawned_agent_refused`, and the hold and any bound freeze stay in place.

When the daemon is running, `gobby hub-backup` applies cutover's stop admissions
(protected cron runs and unresolved handoffs) before it writes anything or stops the
daemon. `--wait` defers them. `--force` interrupts a protected cron run and bypasses
unresolved handoffs, as `gobby stop --force` does; `--wait` and `--force` cannot be
combined. A refusal leaves the running daemon alone and writes nothing. Rehearsal
targets and runs with no daemon running skip the admissions.

## Setup And Diagnostics

Useful admin routes:

```text
GET  /api/health
GET  /api/admin/startup-progress
GET  /api/admin/status
GET  /api/admin/metrics
```

`/api/admin/status` is the most complete runtime diagnostic endpoint. It reports
process state, background tasks, MCP servers, sessions, tasks, memory, skills,
pipelines, provider models, savings, agents, file descriptor state, database
state, and last shutdown information.

## CLI

Admin command families:

```bash
uv run gobby status
uv run gobby auth ...
uv run gobby secrets ...
uv run gobby service ...
uv run gobby pack ...
uv run gobby unpack ...
uv run gobby sync ...
```

Use task lifecycle MCP tools for agent task state. Do not use admin commands as a
shortcut around task claiming, validation, commit linking, or task closure.

## HTTP

Admin HTTP routes power Web UI status, setup flows, auth checks, metrics,
and config screens. Use HTTP for read-oriented diagnostics and UI workflows. Use
the CLI for machine-level service and backup operations.

## MCP

There is no single admin MCP server. Administrative state is split across
domain-specific servers:

- `gobby-config` for configuration-oriented state.
- `gobby-metrics` for metrics and usage reports.
- `gobby-tasks` for task lifecycle.
- `gobby-cron` for scheduled operations.
- `gobby-memory` for persistent knowledge.

Use progressive discovery before calling any server.

## File Locations

- `src/gobby/cli/auth.py`: auth CLI.
- `src/gobby/cli/secrets.py`: secrets CLI.
- `src/gobby/cli/service.py`: service manager CLI.
- `src/gobby/cli/pack.py`: pack/unpack.
- `src/gobby/cli/hub_backup/`: verified hub backups and restore.
- `src/gobby/servers/routes/auth.py`: auth HTTP routes.
- `src/gobby/servers/routes/admin/`: setup, health, status, metrics, usage,
  savings, and lifecycle routes.
- `src/gobby/servers/routes/configuration.py`: config export/import and prompt
  routes.
- `~/.gobby/`: global daemon state, secrets, packs, and caches.
- `.gobby/`: project-local Gobby state.

## See Also

- [configuration.md](configuration.md)
- [system-requirements.md](system-requirements.md)
- [observability.md](observability.md)
- [prompts.md](prompts.md)
- [cron-scheduler.md](cron-scheduler.md)

_Last verified: 2026-10-10_
