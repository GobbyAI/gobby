# Schema 3 HTTP, MCP, WebSocket and CLI corpus

This directory holds the schema 3 cases. The manifest lists every case file, in replay order.
The loader refuses any other JSON file here, except the declared vector `grant_encoding.json`.
Raw templates live in `templates/`, and the loader never reads them. The recorder
(`python -m tests.contracts.recorder_v3`) reads the templates and writes the recorded case files to
its `--out` directory. The manifest and the templates are committed by hand.

## Communications enablement

The communications cases run in a daemon whose startup block enables communications. The manifest
key `startup.communications` holds three entries, applied before that daemon starts: `config`
(`communications.enabled` set to `true`), `channels` (one Slack row with a fixed id) and `secrets`
(names only). The routes answer 503 `Communications manager not available` when no manager is
running, so the block is what lets the list, send and channel cases answer at all. The voice family's startup entry
(`startup.voice`) holds only `config`, with `voice.enabled` and `voice.stt_enabled` set to `true`.
The other families have no startup entry and start from the default daemon.

## Seeded channel

The startup channel is `corpus-slack`, a Slack channel with the fixed id
`5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0001` and the destination `C0CORPUS0001`. The channel's
`default_destination` is required: a Slack send with no destination in its metadata or attached
session fails without it (`src/gobby/communications/outbound.py:205-220`,
`src/gobby/communications/adapters/base.py:180-191`). Its bot token and signing secret are
`$secret:` references. The recorder generates each secret value at run time and writes it under
the daemon's home, so the recorded config shows the `$secret:` reference, not the value. The
gobby_chat row that a communications-enabled daemon creates at every start is recorded too, with
its random id normalized and its timestamps masked.

## Provider captures and message rows

Provider hits go through the loopback edge in `tests/contracts/comms/`, which logs each request's
host, method, path and sanitized `semantic` fields (`destination`, `text`, `filename`,
`payload_sha256`). A case's `provider_edge` side effect is that ordered list for the capture
window, compared entry by entry, so a replay that reaches a different endpoint, skips a step, or
sends a different destination, text or attachment with the same reply is a difference. The Slack
channel is checked for `active` and quiet before a capture window opens, so the channel's own
initialization is never recorded as a case side effect.

The three persisted sends (`comms_send`, `comms_attachment`, `comms_mcp_send_message`) also
declare a `comms_messages` table delta and record the one outbound row each writes.
`comms_send_missing_channel`, the refused send, declares the same Slack capture and table delta
and records both empty: a refusal reaches no provider and writes no row.

## Unordered collections

The channel list answers (`comms_channels_list`, `comms_mcp_list_channels`) come from a read with
no `ORDER BY` (`list_channels`, `src/gobby/storage/communications.py:84-92`), so row order is not part of the contract. Each declares the collection rule
`{"name": "unordered", "key": "name"}` on its list pointer. The Python and Rust normalizers sort
that list by the JSON text of the key field, on the recording and the replay alike, before the
case's positional normalizers and masks apply. A reversed list matches; a changed channel is a
difference. The rule is legal only among a case's own normalizers, not in a table delta or a side
effect.

## Route coverage

A v3 http case earns ledger coverage only for the route its request reaches. The Python loader
(`tests/contracts/corpus_v3.py`) matches the request path to the ledger key's route template one
segment at a time: a literal segment must be equal and a `{parameter}` segment matches exactly one
non-empty segment, so a response relabelled onto another route of the same method is refused. The
Rust loader does not apply this check.

## What the proxy self-replay proves

`v3_cases_proxy_self_replay` (`crates/gdaemon/tests/http_replay/mod.rs`) replays every case
through the Rust front door to a stub target that answers with the recorded response, and its
observed table deltas and side effects are the recorded ones. It therefore proves that the Rust
loader accepts every case, that the normalize and compare plumbing returns no difference for an
unchanged recording, and that the comms and voice paths route to the proxy. It does not prove
native parity: no Rust implementation of these routes runs, and nothing is observed from one.
Native parity needs a replay against a native route whose response, table deltas and provider-edge
capture are observed from the Rust code, not served from the recording.

## Voice masks

The voice cases run with voice and speech-to-text enabled by the voice startup entry. The voice
routes are grant-gated, and the grant carries the `audio_transcribe` capability only when both keys
are on (`src/gobby/runtime_grants/service.py:177-181`). The three HTTP voice cases present a runtime
grant (`X-Gobby-Runtime-Grant`) that the daemon's own handshake issues for the recording machine and
project. No speech engine is installed or downloaded for the corpus: nothing warms a model, so the
warmup statuses are `idle`.

`voice_status` and `voice_status_want_tts` answer 200. Every key of the status body is masked under
`/response/body/` except the three flags `enabled`, `stt_enabled` and `tts_enabled`, which a replay
must match. The masked keys are the engine-naming values (`whisper_model`, `tts_provider`), the
availability and warmup fields, the TTS provider's detail keys (its reference-audio path, which
holds the daemon's home, its device and its token cap) and the audio capability flags. A mask hides
a value, not a key, so a replay must still answer the same key set; the TTS provider's detail key
names (`tts_chatterbox_max_generation_tokens` among them) are part of the recorded contract.
`voice_transcribe_missing_file` answers 422 with the request-validation envelope for the missing
`file` field, before any engine runs.

No case records the voice routes with voice disabled. With voice off the grant carries no audio
capability and the routes refuse with a 401 `wrong_capability` envelope; that refusal was recorded once and dropped when the voice cases moved to a voice-enabled daemon,
so it is not part of this corpus.

## Uncovered voice WebSocket rows

The voice WebSocket rows `tts_stop`, `voice_audio`, `voice_mode_toggle`, `voice_prepare` and
`voice_status_request` are not in any HTTP or MCP case. No case in this directory covers them. The
VOICE chunk's oracle in `docs/port/map-v2.md` records their frame sequences in its own first
checkpoint, under `tests/contracts/voice/`.

## Memory HTTP cases

The `memory` family covers the 25 memory HTTP rows of the ledger (`/api/memories` and
`/memory/dream`). Its startup entry turns on the memory, graph and dream engines
(`tests/contracts/recorder_v3_engines.py`): each daemon gets its own FalkorDB graph and Qdrant
collection prefix on the docker test stack, named from a run token, and embeddings come from the
loopback fake edge (`tests/contracts/llm_edge.py`). The recording process deletes every store it issued when it exits.
The graph counts answer names the run graph, so `/response/body/graph` is masked.

The family's routes, and the `POST /api/auth/keys` route its minted API key recipe sends, are listed
in its family policy file, `tests/contracts/family_policy/memory.json`, never in the pilot policy.

The family is shared: the cases without a group run on one daemon. Four named groups run on their
own daemons: `seeded` (cases that change seeded memories and dream runs, each seeded by SQL with
fixed ids and timestamps), `jobs` (graph rebuild, invalidate and a dry-run dream, which start
in-process jobs that a later rebuild status read would observe), `no_graph` (memory and dream on,
graph off, for the "FalkorDB not configured" and "KnowledgeGraphService not initialized" answers)
and `graph_clear` (the graph clear success, which requeues its project's seeded memory for graph
extraction).

Each row has a success case and a failure case. `POST /api/memories/graph/clear` answers 200 with
the graph on and the memories it marked pending, and 400 with the graph off.
`POST /api/memories/invalidate` records its success only: it takes an optional project id and
reports vector and crossref errors inside its 200 body, and its one unguarded step, the FalkorDB
clear, fails only on a store fault mid-request. Its failure side closes by a cannot-record row of
the family policy file (owner MEM-1).

The admission matrix (`tests/contracts/memory_admission.py`) records each row once per caller
class: no credential, a minted second API key (`api_key:minted`), the local operator, a CLI cookie, a managed browser cookie, a
session token presenting another session's id (`agent_token`) and a session token for its own
session. Every cell of a row sends the same request: an absent id (404), an invalid typed
parameter or body (422), an absent project id, or a read. An admitted invalidate cell still clears
the absent project's (empty) indices and starts a background index rebuild; no other case on the
shared daemon observes it, and the two recording schedules agree. Agent tokens are admitted only on the agent capability
matrix rows (graph counts and graph rebuild status), and a managed cookie gets 403 on every
mutation.

## Memory MCP cases

The `memory` family also covers the 32 `gobby-memory` and `gobby-review-learning` MCP rows of the
ledger. The tools are listed in the family policy file's `tools` blocks. Each tool has a success
case and a failure case on the REST tool route, sent with a session token of a seeded session.
The session's agent is the synthetic seat the family startup defines, which selects no rule. Each
case seeds its own project (`{"project": {}}`), and its memories, dream runs and tasks are SQL
rows of that project with fixed ids and timestamps, so cases that share a daemon never observe
each other. The failure is always the tool's own refusal, never the proxy's argument check, which
answers before the tool runs: an absent memory or run id, an invalid memory type or project id, a
blank rationale, the graph turned off (the `no_graph` group), a review-learning value the service
rejects or a review-learning call with no project to read, the backups and the dream trigger
turned off (the `mcp_off` group), or a fault seeded state produces in the store (a memory whose
`created_at` is `infinity` for the statistics, and a trigger refusing the rebuilt row's update
for the embedding reindex). A tool none of these
reaches has a `cannot_record` row in `tests/contracts/family_policy/memory.json`, named
`<ledger key> failure`, with its reason: `surface_memories`, which answers empty rather than
failing, and `search_knowledge_graph`, whose reader turns every graph error into an empty result.

The behaviour cases run on the `mcp` group's daemon. Six groups hold the cases whose answers,
effects or seeded state cross projects or engines: `mcp_global` (the promote and demote
successes, which make a memory global or project-only), `mcp_reindex` (the embedding reindex,
which counts every memory of the database), `mcp_stats` (the statistics success, whose vector
count is the whole run collection's), `mcp_off` (the backup, restore and dream refusals) and one
group for each seeded fault (`mcp_stats_fault`, `mcp_reindex_fault`). One listing case per
server records `list_tools`, and one `get_tool_schema` case per tool records its description and
input schema, on the family's main daemon.

`surface_memories` is recorded at the turn prompt floor: a one-word and a five-word prompt answer
empty without a search, a substantive six-word prompt is searched, and a six-word skill-load
prompt and a missing prompt search the session's last agent reply. That reply is seeded as the
embedded text (content and rationale) of the memory the case's http step creates, so the fallback
search finds it at the surface score floor. `review_task_memories` is recorded on a task closed by
the caller and by its spawned child (accepted), and by its parent, by an unrelated session of the
project and with no recorded session (`foreign_session_closure`).

## Memory engine cases

The `memory_engines` family records the memory graph, dream and surfacing engines on one daemon
whose startup turns memory, graph, dream and `completions` on. The `completions` engine switch
writes one generation endpoint at the loopback LLM edge (`tests/contracts/llm_edge.py`), routes
`memory.kg.candidates` and `memory.dream.candidates` to it, and syncs the bundled prompts the
model-backed features render. The startup config pins `memory.kg.max_rebuild_concurrency` to 1, so
one rebuild worker meets the pinned pages in memory order, and
`memory.temporal_decay_half_life_days` to 0, so ranking reads no wall clock.

A case that reaches the model declares an `llm_edge` side effect whose `match.script` names a
script under `tests/contracts/llm_edge/`: completion routes with ordered pages, and optional
`embeddings` groups that pin texts to an axis (optionally leaning `toward` a second axis), so
entity names form two clean clusters and surfaced memories sit near their query without
collapsing as duplicates. The recorder loads the script before the case's first seed step and
records each completion request (route, page, status, response format, never a prompt digest)
until every page is served, the optional `match.settle` predicate holds and the edge log is quiet.

Every case is self-contained, because `--reverse` reverses the cases of a daemon: each seeds its
own project, memories and, for a dream reader, a restart-interrupted run with a fixed id whose
options cover the seeded trigger, so the trigger reopens that run instead of minting a random id.
A seed http step may declare a `status` other than 200 or 201 (the trigger's 202) and a `settle`
predicate in the seeds directory that the recorder polls after the answer. The pinned relation
pages keep each malformed relation on a page with no well-formed relation, because the generation
call refuses a page that breaks the relation schema whole. `GET /api/cron/jobs` is listed in
`tests/contracts/family_policy/memory_engines.json`.

## Memory waiver baselines

The memory plan's waiver inventory names 64 behaviours whose Python answer the native port
changes. `tests/contracts/memory_waivers.py` maps each one this corpus records to its `memory`
case, and that case carries the tag `debt:<inventory id>`; a test checks that the map and the
tags name each other. The four CLI behaviours map to the operator CLI corpus's cases. The map is
hand-written, so it lives outside `v3_pins`, whose modules the recorder regenerates.

Each internal-error redaction baseline but one records the raw store error reaching the caller,
produced by the case's own seeded state, never by a stopped store: a memory of the case project
whose `created_at` is `infinity` for a read, or a scoped trigger on `memories` that refuses the
case's insert, update or delete for a write. The cases run on the `redaction` group's daemon, and
the restore fault on `redaction_restore`, whose config points the backup file into the case
checkout so the backup a seed step writes is the one the restore reads. The rebuild status baseline reads
the failed job a seed step's foreground rebuild (answered 500) leaves behind. A raising
review-learning tool is answered from the proxy's exception path, whose `fallback_suggestions`
quote the live tool registry rather than the tool, so those cases mask that field. The crossref
rebuild's reported processing and the forfeited dream revert run on `waiver_branches`.

The prompt-syntax baselines run on `prompt_overrides`, whose engines match the memory engine
family's. Each case seeds an override of `memory/extract_relations` (global) or `memory/dream`
(the case project) holding a Jinja conditional block, and the rebuild or the dream renders it
against the case's scripted pages over at least one memory. The edge matches routes on the system
message only, so the recorded proof is the seeded override and the completed answer. A dream run
writes its project's daily report after it turns terminal, so each dream case settles on its own
run once the summary names the report (or the reason it could not be written).

The one exception is the embeddings reindex redaction, the
`memory_embeddings_reindex_absent_project` case. It seeds nothing: a request argument
(`project_id=not-a-uuid`) produces it on an unseeded run. The project write fence refuses a
project id it cannot find before the service's own catch, so the route answers 500 with the raw
text.

Eight inventory behaviours close by `cannot_record` rows in
`tests/contracts/family_policy/memory.json`, and a test refuses a row for any other one. Two of
them are excused handler redactions, invalidate and reconcile, reached only by a fault no seeded
state produces: the invalidate's one unguarded step is the FalkorDB graph clear, which fails only
on a store fault mid-request, and reconcile's are two id selects, which the hub's superuser test
role, which has bypassrls, reads past every trigger, grant and row policy. Every later store error
of either is caught into the 200 report. Each of their rows names the Python oracle for its 500
path, and a test requires it; no Python test drives either 500 today, so each row says so, and
the memory leaf that ports the route proves the redacted 500 by unit test. The six graph-store
redactions (graph counts, entities and neighbors, and the recluster, densify and graph search
tools) need a graph store that fails while the graph is on. A startup group naming a closed
FalkorDB port cannot produce one: with the graph switch on, the engines write the test stack's
address after the group's config, so the store answers; with it off, no FalkorDB password resolves
and the graph is off, and a group cannot supply the password reference, because its config is
patched before its secrets are written. Entities, neighbors and graph search would not reach their
raw error even then, because the reader turns an unreachable store into a 502 or an empty result.

## WS chat family

The `chat_ws` family records the 17 chat message types of the daemon's WS dispatch table, each
with its success path and, where the handler has one, its inline `error` frame. Its startup entry
holds two keys that the daemon start applies around the family startup
(`tests/contracts/recorder_v3_agents.py`):

- `engines` turns the web chat sandbox off (`web_chat_sandbox.enabled` false), so the daemon runs
  the agent binary it finds on its PATH and not an srt wrapper.
- `fake_agents` maps `claude`, `codex` and `grok` to a session script under `agents/`. The agent
  wire family's launcher for each binary (`tests/contracts/agent_wire/`) is written into the run's
  `path-bin`, which leads the daemon's PATH, with the script beside it. The daemon's own binary
  lookups find the fakes by name; no real agent CLI runs. A script is walked in order and ends
  with a read that waits until the daemon closes the agent's stdin.

A daemon that runs fake agents is ready for its first case only after it has sent its back notice
(the `Daemon notice sent:` line of its log). The notice reaches every live session as a wake
turn, so a session a case had already started would take a second turn in one recording order
and not the other.

The three `chat_message` stream cases and `chat_ws_continue_in_chat` start agent sessions and run
on daemons of their own (`daemon: own`): the welcome frame lists the conversations a daemon holds
live, so every other case shares one daemon on which no session is live and its welcome lists
none. A case whose reply is not an inline error carries `until` in its invocation, a set of
frame field values: the recorder collects replies until one frame holds all of them, then until
the stream is quiet. An agent session's start, and the git lookup behind `worktree_switched`,
can take longer than the quiet period, which would otherwise end the capture first. Only the Python recorder reads `until`;
both loaders accept and ignore it. The streamed reply's message id and the session ref are
per-run values and are aliased. The `chat_messages` delta of a stream case compares each row's
conversation, sequence and text; it leaves out the role column, whose reply value is a bundled
definition name that the name scan refuses in a case file. The `set_mode` refusal's message embeds a Python set, whose order varies
with the interpreter's hash seed, so that message is aliased too.

`POST /api/sessions/web-chat` is the sessions family's row (REC-SESSIONS-AGENTS, `sessions_http`).
No case here records it: a `chat_message` registers its own web chat session.

## External MCP pool family

The `mux` family records the external MCP pool over two scripted fixture servers
(`tests/contracts/fixtures/mcp/`): `mux-stdio` over stdio and `mux-http` over streamable HTTP,
plus `mux-stdio-refusing`, a stdio server scripted to exit before its handshake. Its startup
entry's `mcp_fixtures` key (`tests/contracts/recorder_v3_mcp_fixtures.py`) writes a launcher for
each stdio fixture into the run's `path-bin`, so a server row names the bare command; starts each
http fixture on a free loopback port under the run root; and registers every fixture as a global
server row whose id is fixed by its name. A case names an http fixture's URL with the send-time
token `@mcp_fixture_url:<name>@`, so no case holds a port, and the one listing that echoes the URL
masks it. The daemon start stops each http fixture in its teardown, after checking that the pid
still runs that fixture with its ready file, and before the run-process check.

Every case runs on a daemon of its own, so the lazy first connect and the circuit breaker start
from a fresh pool. `mux_status_pending` shows the fixtures unconnected and
`mux_status_after_first_connect` connected after one call each. The refusing server's first call
answers the connect failure; after a refresh has spent its connect attempts, the next call answers
the open breaker, whose remaining time is normalized inside the message by `seconds_text`.

The stdio `add_mcp_server`, `remove_mcp_server` and `import_mcp_server` tools record Python's
refusals only, for a session-bound CLI (`route_not_permitted`) and an unbound one
(`session_credential_unbound`), each tagged `known_bad_candidate`: the port admits them for an
agent with a session. The network-bound github_url and query imports are `cannot_record` rows in
`tests/contracts/family_policy/mux.json`.

The `mux_gated_*` cases record output repair on `mux-gated` instances of the openapi template
whose spec is `tests/contracts/fixtures/mcp/openapi_spec.json`: strict, repair and off, each with
the drop and empty null policies, plus an error result that repair skips. In
`mux_gated_repair_loop_falls_open` the tool's schema is a list of itself and the fixture answers
with lists nested 1842 deep. The trigger is that value depth: repair descends one level per
nested list, gives up, and the daemon answers the unrepaired text with no deviations. The exact
depth at which repair gives up is implementation-defined, so a port must fall open on a value this
deep and need not match the threshold.

## Code index

The `code_index` family records the ten `/api/code-index/` routes, each with a success and a
failure, and the BM25 startup verification on `GET /api/admin/status`. Its startup turns the code
index and the graph on (`engines`), so the daemon's FalkorDB and Qdrant are the docker test
stack's, under run-unique names where the product takes a name. The code graph's FalkorDB name is
fixed by gcode, so the family's project id is fixed too, and each daemon clears that project's
code graph before it indexes.

- `code_index_project` names the fixture project's files. Before the daemon starts, the recorder
  seeds the project (a fixed id, its checkout under the run home, a git repository with no
  commit, since gcode indexes only a git checkout). Once the daemon is up, the run's own gcode
  build, copied into the run's `native-bin`, indexes the checkout against that daemon with its
  graph and vector projections written synchronously. gcode gets its grant from the run's daemon
  through the run home and an allowlisted environment.
- The reads, the three refusals of the grant-gated POSTs and the prune refusal run on the shared
  daemon. Each mutating success (`graph/clear`, `graph/rebuild`, `invalidate`) runs on a daemon
  of its own. The grant-gated POSTs present the daemon's own runtime grant (`grant`).
  `family_policy/code_index.json` lists the reads and the status route in its own routes blocks
  and admits the four POSTs' successes for this family only.
- The global prune's success (`code_index_prune_ok`, operator credential, `force: true`) runs on
  a daemon of its own. Pruning the indexed project opens a maintenance launch, which mints a
  maintenance database role (`gobby_mnt_`), so `family_policy/code_index.json` lists that case,
  and only that case, under `role_issuers.gobby_mnt_`. The prune is scoped to the run's indexed
  project, so it touches no other collection or graph on the docker test stack.
- The file route is recorded on a one-segment file path (`main.py`). A multi-segment path depends
  on the pilot's route segment grammar, whose placeholder matches one segment.
- `code_index_bm25_startup_degraded` runs in the `bm25_degraded` group, whose startup `sql`
  replaces `pdb.verify_index` in the run database with a function that raises a sentinel error.
  The startup repair then cannot verify the indexes, so it reports `healthy: false` and marks the
  `code_index_bm25` service degraded. The indexes stay in the catalog: the front door refuses to
  start on a schema whose BM25 index is missing.
- `code_index_bm25_startup_repaired` runs in the `bm25_repaired` group. Its startup `sql` keeps
  the extension's verifier under another name and puts in its place one that answers the
  corruption SQLSTATE `XX001` while an index still has the storage it had before the start. The
  startup repair sees both indexes damaged, REINDEXes them (new storage), and the second
  verification is the extension's own answer, so the status reports `healthy: true`. Which
  indexes were rebuilt reaches only the daemon log.
- The status cases mask every host-dependent value (`status`, `degraded_services`, process,
  server, sessions, MCP servers, the run database name, `verified_at` and the rest) and keep the
  PostgreSQL extensions and the code-index BM25 block; the degraded case keeps `status`.
- The operator CLI row `gobby postgres repair-code-index` belongs to the CLI family.
- The recorder's redaction replaces a search result's `signature` value with `@secret@`, since
  it redacts every key of that name.

## Communications behaviours left unrecorded

The `comms_ext` family records, through the comms routes and the `gobby-communications` tools,
what the communications family records only as a refusal or not at all. It is not a shared
family: every case starts its own daemon from the family startup, which holds the `corpus-slack`
channel, a `corpus-telegram` channel whose `allow_from` enrolls one operator, and three synthetic
agent definitions (a plain seat, a seat with `communications_admin`, and a seat with
`operator_messaging` and the operator auto-attach capability). `communications.webhook_base_url`
keeps the Telegram channel in webhook mode, so it never polls. Record it with
`--family comms_ext`; each case's daemon runs behind its own provider edge.

- Attachment refusals: a bad filename (400), content over the 64 KiB cap (413, through
  `@large_body:65537@`), and a failed delivery (502: the Telegram channel has no default
  destination, so the adapter refuses before any provider request).
- The `communications_event` pushes `comms.message_sent` and `comms.attachment_sent`, captured
  from `POST /api/comms/send` and `POST /api/comms/attachment`.
- Tool successes: `add_channel`, `remove_channel` and `set_channel_project` by the admin seat;
  `attach_conversation` and `detach_conversation` by a seat in the project the Telegram
  channel's `operator_project_id` names (set by a `PUT` seed with the case's fixed project id);
  `link_identity` and `resolve_operator_conversation` on seeded identities; `send_attachment` of
  the case checkout's `project.json`; and `send_operator_message` and `send_operator_attachment`
  by the operator seat to the operator's recorded DM.
- `comms_ext_operator_message_recovery`: two operator DMs are seeded pending, one with the
  mailbox row Python writes for it. The `PUT` that binds the Telegram channel to the project
  reactivates it, and the activation's drain settles the first through the join with
  `inter_session_messages` and delivers the second through Python's mailbox, so both tables
  change.
- Signed Slack webhooks: `family_policy/comms_ext.json` declares the `X-Slack-Signature` and
  `X-Slack-Request-Timestamp` headers on `POST /api/comms/webhooks/{channel_name}`. Each run
  generates its own signing key, gives the daemon its half as `corpus_slack_signing_secret`, and
  signs each request's wire body as it leaves, so no case, template or log holds a signature.
  `comms_ext_webhook_url_verification` records the text/plain challenge;
  `comms_ext_webhook_message_received` records `{"status": "ok", "messages": 1}`, the stored
  inbound row, the sender's new identity and the `comms.message_received` push; and
  `comms_ext_webhook_message_redelivered` seeds the same signed delivery first, so the repeat
  answers `messages: 1` with no new row and no push. The event users differ from the bot user the
  edge's `auth.test` names, so no recorded event is the bot's own.
- `comms_ext_pipeline_compose_report` records the `compose_status_report` success, which only a
  daemon-run pipeline step may reach, through `POST /api/pipelines/run`. It is the one family
  case off the comms surfaces. The family startup defines the synthetic pipeline
  `synthetic-compose-report` (one compose step, `operator_messaging` granted), and
  `family_policy/comms_ext.json` declares that pipeline name and its compose step. The case binds
  the Telegram channel to its project and seeds the operator's DM, as the operator-tool cases do.
  The step's load threshold is set far above any host load, so the verdict is nominal and the
  report snapshot holds no load entry; a first compose has no baseline, so its mode is `full` at
  any minute. The report path (the run's checkout and a random file suffix), the step input's
  checkout path and the report digest (its text holds the clock and the host load) are masked.
  No request reaches the Telegram edge.
- `comms_ext_webhook_interaction_ping` records the Discord interaction ping: `{"type": 1}`
  answered as JSON `{"type": 1}`, with no stored row and no push. The family startup holds a
  `corpus-discord` channel with `enable_gateway: false`, so it opens no provider gateway, and the
  startup sql `seeds/comms_ext_discord_public_key.sql` points its webhook secret at
  `corpus_discord_public_key`. `family_policy/comms_ext.json` declares the `X-Signature-Ed25519`
  and `X-Signature-Timestamp` headers on the webhook route; each run generates its Ed25519 key,
  gives the daemon the raw public key in hex under that secret, and signs `{timestamp}{body}` as
  the request leaves. Both declarations share the webhook route, so every webhook request carries
  both signatures; each adapter reads only its own headers.
- `comms_ext_decision_answer_block` and `comms_ext_decision_answer_claim` record the two ends of
  a Telegram decision answer's delivery. Each seeds a session with source `comms` (only a comms
  asker's answer is delivered by the responder) and its Telegram identity, then has that session
  send a decision through the `send_message` tool with an inline keyboard. The seed's
  `capture_edge` binds the callback token the daemon put in the `sendMessage` body to
  `@decision_token@`, and the case clicks it with a `callback_query` webhook on the keyboard's
  message (the edge answers every `sendMessage` with message id 5001). The startup Telegram
  channel's webhook secret points at `corpus_telegram_webhook_secret` (startup sql
  `seeds/comms_ext_telegram_webhook_secret.sql`), and `family_policy/comms_ext.json` declares the
  `X-Telegram-Bot-Api-Secret-Token` static token on the webhook route, so every webhook request
  now carries all three signatures. Block runs on the startup config, whose responder is off:
  the answer ends `blocked`, its mailbox row is closed, and the decision shows the status. Claim
  turns the responder on for the synthetic persona `synthetic-comms-responder` with the `claude`
  provider: the answer is claimed (an epoch, masked) and its agent turn runs through the fake
  `claude` of `agents/comms_ext_claude.json`, so the family startup also sets `fake_agents` and
  turns `web_chat_sandbox.enabled` off. The turn returns no text, because a second
  `sendMessage` to the same chat would get id 5001 again and fail the stored message's unique
  platform id; the reply delivery is therefore not recorded. The claim case waits for the
  turn's end through the `llm_edge` capture's settle predicate
  (`seeds/comms_ext_decision_answer_claim_settled.sql`) with an empty script; the family is
  never pointed at that edge, so its recorded `[]` proves nothing about model calls. The claim
  case keeps no provider-edge capture, because the turn's typing action races the webhook's own
  callback answer. Every Telegram edge path carries the run's bot token, so block masks those
  paths (each call's recorded text still tells them apart), and both cases mask the mailbox
  row's content, which embeds the decision's random row id.
- `comms_ext_mcp_send_proactive_message_ok` records the `send_proactive_message` success. Teams
  keeps a conversation reference only after a verified inbound, so the case seeds a Teams channel
  (`POST /api/comms/channels`, app id `corpus-teams-app-id`) and then a Teams inbound whose
  credential is `issued:comms_ext_teams_webhook`. `family_policy/comms_ext.json` declares that
  issued token on the webhook route: the run mints an RSA key pair, the run's provider edge
  serves its public half at `https://login.botframework.com/v1/.well-known/keys` in place of the
  static key set in `../comms/edge/teams.json`, and the recorder issues the RS256 bearer (audience
  the channel's app id, the Bot Framework issuer, and the body's `serviceUrl`) just before the
  seed leaves. The key and the token stay in memory; the case holds only the credential name. The
  inbound's `serviceUrl` is `https://api.botframework.com/corpus/`, a Teams edge host. The
  daemon's proxy environment routes its provider requests to the loopback edge. The case
  captures only the activities POST, so the OAuth token request and the key-set fetch are not
  recorded evidence. The Rust self-replay sends no seed, so it reads the
  credential name only, as a known credential kind.
- The retention job runs on a 24-hour clock, so it is recorded as in-process vectors in
  `../comms/retention_vectors.json`, not as cases.

## Chat history

The `chat_history` family records `GET` and `DELETE /api/chat/{conversation_id}/messages` on a
local daemon. It is not a shared family: every case starts its own daemon. Record it with
`--family chat_history`.

- Reads: the whole conversation (`chat_history_get_full`, with tool calls, content blocks and
  metadata decoded, and another conversation's row left out), a page after a seq with a limit
  (`chat_history_get_page`, whose `max_seq` is past the page), and the 422 for `limit=0`.
- Deletes: the conversation's messages, with another conversation's row kept
  (`chat_history_delete_local`), and the attachment sweep (`chat_history_delete_attachment_sweep`):
  one attachment bound to the conversation and one bound to its message lose their rows and their
  bytes. The family startup's `files_home_files` writes those bytes under the run home's files
  root before the daemon starts, at the locator the sweep rebuilds from project id, attachment id
  and file name; the case's `files_home_write` capture records both removals.
- The Rust self-replay does not observe those removals. It returns each case's recorded captures
  unchanged (`self_side_effects`, `crates/gdaemon/tests/http_replay/mod.rs:672-678`), and no Rust
  code reads `files_home_files`, so a green self-replay of the sweep is no evidence of the file
  removals. The chat port's full-daemon replay must seed `files_home_files` before the daemon
  starts and check that both files are gone.
- The message rows' JSON columns are typed, so the read's fallback for undecodable JSON is not
  reachable from state and no case records it.
- The remote-files branch is not recorded. An isolated daemon cannot run in remote files mode
  (the bootstrap refuses a loopback hub there, and the owner forward ignores a proxy), so the
  remote read, the forward to the owner hub and the owner refusal each have a cannot-record row
  in `../family_policy/chat_history.json`, owned by the chat port, which proves them by unit test
  against a fake owner hub.
