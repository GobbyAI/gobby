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
- `comms_ext_mcp_send_proactive_message_ok` records the `send_proactive_message` success. Teams
  keeps a conversation reference only after a verified inbound, so the case seeds a Teams channel
  (`POST /api/comms/channels`, app id `corpus-teams-app-id`) and then a Teams inbound whose
  credential is `issued:comms_ext_teams_webhook`. `family_policy/comms_ext.json` declares that
  issued token on the webhook route: the run mints an RSA key pair, the run's provider edge
  serves its public half at `https://login.botframework.com/v1/.well-known/keys` in place of the
  static key set in `../comms/edge/teams.json`, and the recorder issues the RS256 bearer (audience
  the channel's app id, the Bot Framework issuer, and the body's `serviceUrl`) just before the
  seed leaves. The key and the token stay in memory; the case holds only the credential name. The
  inbound's `serviceUrl` is `https://api.botframework.com/corpus/`, a Teams edge host, so the
  OAuth token request, the key-set fetch and the activities POST all reach the loopback edge; the
  case records the activities POST. The Rust self-replay sends no seed, so it reads the
  credential name only, as a known credential kind.
- Owed to a later commit, with no case and no cannot-record row: the Discord interaction ping (an
  Ed25519-signed request) and the decision-answer claim and block (a decision click carries a
  callback token the daemon mints).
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
