# Attention services

The native `attention` route family exposes a roster and three entry updates.
All four routes use the daemon's normal admission. API-key callers,
unconfined browser callers, and the local operator can use the family. A
managed browser can read its own project's roster. An unknown browser session
returns `401 session_invalid`. A confined browser's POST returns
`403 browser_route_forbidden`. Agent and runtime-grant credentials do not
authorize these routes.

## Routes

| Method and path | Request | Successful response and effect |
| --- | --- | --- |
| `GET /api/attention/roster` | No body | `200` with `epoch`, `seq`, and `entries`. The server recomputes the scoped projection and captures its cursor in the same read. |
| `POST /api/attention/{entry_id}/metadata` | `text`, `ttl_ms` | `200` with `status: "updated"`, `entry_id`, and `metadata` containing `text` and `expires_at`. The transient annotation can precede the durable subject. |
| `POST /api/attention/{entry_id}/seen` | `attention_id` | `200` with `status: "seen"` and `entry_id`. Marks the matching existing episode seen. A repeat for that episode returns the same success without advancing the cursor. |
| `POST /api/attention/{entry_id}/respond` | `attention_id`, `fingerprint`, `answer` | `200` with `status: "accepted"` and `entry_id` after the terminal reports delivery. Resolves the addressed actionable episode. |

Roster entries include the session or run identity, project and machine,
lifecycle status, definition, status line, parent session, claimed task,
provider and model, terminal when available, and current attention and provider
error. A session with a claimed task appears even without a terminal. The
status line uses the session's own line or the last nonblank line of its latest
message. Entries with a live annotation also include `metadata`.

Metadata text must contain 1–120 characters with no control characters, and
`ttl_ms` must be an integer in `1..=600000`. Seen and respond require a typed
session or run entry and an existing episode. The store checks subject ownership
and the episode inside its locked transaction for each durable mutation.
Missing episodes return `404 attention_not_found`. A stale episode returns
`409 stale_episode` with the current attention ID and fingerprint.

Respond requires a 64-character lowercase hexadecimal fingerprint and one
non-null answer field. `option` selects an offered integer, `text` supplies up to
2,048 bytes with newline as the only allowed ASCII control character, and `key`
accepts `enter`, `escape`, `tab`, `up`, or `down`. A blocked episode must be
actionable and outside the `composer_blocked` state. Each response is serialized
per entry, and the host resolves the terminal using the admitted caller and
the current episode. For a local target, the family captures the fingerprint
and claims the episode by compare-and-set before injecting. If the captured
prompt differs, it redetects and returns `409 prompt_changed`. A local refusal
or indeterminate write also triggers redetection. For a remote target, it
rechecks the episode, asks the host to inject, and clears the same episode after
delivery or an indeterminate write. A refused remote write leaves the episode
available. `injection_indeterminate` means a partial effect is possible.

## State and publication

`attention_states` is durable in PostgreSQL. The metadata map, `epoch`, and
`seq` belong to the serving process. A restart on the same database preserves
durable rows, starts a fresh epoch at sequence zero, and begins with an empty
metadata map. Clients should replace their view with a fresh roster on an epoch
change or a sequence gap.

The store orders native publication and roster snapshots through one cursor.
Successful durable changes commit before sequence assignment and publication.
Metadata set and clear use the same sequence. Unapplied changes and repeated
clears consume no sequence. Metadata expires from the read view when its TTL
elapses. `attention_changed` and `attention_metadata_changed` are `agent_event`
frames carrying `entry_id`, `epoch`, `seq`, and the changed state or metadata.
The frame publisher receives the full event as its subscription filter and one
JSON frame. A refused frame is logged. The committed state and assigned sequence
are available through the roster, and subsequent events continue in order.

## Turn lifecycle and activation

The D73 turn reducer locks the subject's attention row first, reads the
session, and writes the attention row and `sessions.status` in one transaction
through SES-2's transaction-taking status writer. It performs no worker call
while holding the row lock. A failure before commit leaves both rows unchanged.
Before `CP-WAVE5-CUT`, these reducer writes share PostgreSQL rows with Python,
touch no publication cursor, and emit no events. At activation the native store
takes the cursor for published reducer transitions and runs the empty-row sweep.

The family ships with a compiled Proxy default under D72. Python owns the
published cursor, metadata, and broadcaster until its last in-process writer
is removed. Native published writers use AG-2's attention operations during
that interval. Compare-mode updates reach Python once. An unknown outcome
requires rereading the affected state before considering another write.

At `CP-WAVE5-CUT`, the activation commit binds the native store and broker,
binds the TERM-HOST capture and guarded local write effects, and flips the
family to Native after the last Python publisher is gone. Before activation,
Native replay uses isolated fixtures for `attention.get-roster.no-response-cache`
and `attention.get-roster.publish-after-commit`. The activation commit carries
the two `HTTP GET /api/attention/roster` waivers, their case citations, and the
regenerated parity ledger under D84. The native roster recomputes each read,
and publication follows commit. Resolve cutover defects on the active
generation by fixing forward. S3-DELETE removes the Python attention surface.

See [AG-3 in the port map](../port/map-v2.md#ag-3-agents-3-messaging-attention-and-wake-delivery)
and the [port rulings](../port/rulings.md).
