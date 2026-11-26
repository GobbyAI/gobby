# Turn and attention vectors

This directory holds the committed contract for Python's turn lifecycle reducer
(`src/gobby/sessions/turn_lifecycle.py`), the row lock it takes, and the terminal turn observer
(`src/gobby/sessions/terminal_turn_observer.py`), and the attention vectors: the attention
store's transitions, sweep and snapshot (`src/gobby/storage/attention.py`), the events it and
the metadata store (`src/gobby/agents/attention_metadata.py`) publish, the attention router's
roster and respond endpoints (`src/gobby/servers/routes/attention.py`,
`src/gobby/servers/routes/attention_roster.py`) and the prompt detector's pane fingerprint
(`src/gobby/agents/prompt_detector.py`).

- `manifest.json` names the schema version, the case kinds (`reducer`, `lock_order`,
  `observer`, `transition`, `event`, `roster`, `respond`, `fingerprint`), the step ops per kind,
  the collaborators a case may log or fail, what is deliberately not recorded, and the platform
  record.
- `waivers_fixture.json` is the fixture copy of the two attention roster waivers (see
  "Waiver fixture" below).
- `cases/*.json` each hold `{"cases": [...]}`. The loader
  (`tests/contracts/turn_attention_corpus.py`) reads every file; a missing `cases/` directory
  loads as no cases.

## Case shape

```json
{
  "id": "end_turn_holds_paused_session",
  "kind": "reducer",
  "provenance": "synthetic",
  "session": {"external_id": "synthetic-session", "source": "codex", "status": "active"},
  "steps": [
    {"op": "begin_turn", "evidence": {"source": "codex", "provider_turn_key": "synthetic-turn-1",
                                      "event_time": "2026-11-23T12:00:00+00:00"}},
    {"op": "set_session_status", "status": "paused"},
    {"op": "end_turn", "disposition": "completed",
     "evidence": {"source": "codex", "event_time": "2026-11-23T12:00:05+00:00"}}
  ],
  "expect": {"steps": ["... one recorded entry per step ..."]}
}
```

- `cases/reducer_turns_and_waits.json` (begin, wait, stale-evidence and resume cases) and
  `cases/reducer_ends_and_failures.json` (end, provider-failure, queued-prompt and read cases)
  hold the reducer cases, `cases/lock_order.json` the row-lock case and `cases/observer.json`
  the terminal turn observer cases. The reducer cases span two files to keep each file under
  the repository's 500 KB added-file limit.
- `session` is `null` for a reducer case whose session has no row; observer and lock-order
  cases always seed one. `session.transcript` is `"file"` (an empty transcript under the case's
  temporary HOME, which `write_queued_prompt` appends to) or `"missing"` (a transcript path with
  no file). Every identity (`external_id`, `terminal_id`, `run_id`, `project`) starts with
  `synthetic-`.
- Reducer cases use reducer and seed steps; observer cases use observer and seed steps (the
  turn is opened with `seed_attention_row`, and an observer case's `terminals` lists the
  terminal-to-session bindings and agent-run rows its terminal store double answers with); a
  lock-order case's `steps` are seed steps only.
- Every `evidence` names its `event_time`: `TurnEvidence`'s default factory reads the real clock,
  which no module patch reaches.
- Seed steps (`set_session_status`, `arm_coordination_wait`, `write_queued_prompt`,
  `seed_attention_row`, `advance_clock`) record only their op.
- Each recorded reducer or observer entry in `expect.steps` carries its `op`, and each such call
  records its return as `result` (or `raised` with the error type
  and message), the `attention_states` row after the call (`attention_row`), the session's
  status columns after the call (`session`), the collaborator calls it made in order (`calls`:
  attention events and notifications, session status writes and change notifications,
  coordination-wait and transcript reads, terminal store reads) and its log lines (`logs`). An
  observer call also records the observer's interrupt candidates after the call
  (`candidates`). Generated ids are written as `@uuid:<n>@` ordinals, or as seeded aliases
  (`@session@`, `@owner-session@`, `@machine@`, `@project@`, `@user@`); the temporary HOME is
  written as `@home@`.
- A case's optional `failure` (`{"collaborator", "method"}`) makes that collaborator raise; the
  reducer's coordination-wait read and the transcript's queued-prompt read are the two it
  swallows. An injected transcript failure, at `at_eof` or at `latest_queued_prompt`, is raised
  as the cursor's own observation error, the one the reducer reads as an unreadable transcript.
- A `lock_order` case names the generation its holder writes (`holder.generation`) and the
  contending call (`contender`). It records the four barrier points in the order they happened:
  the holder took the row with `SELECT ... FOR UPDATE` on its own connection, the contender's
  reducer call was seen waiting on the holder's transaction, the holder committed, the contender
  returned. The holder's point is written inside its transaction, just before the commit
  releases the row, so a contender that waited on the row always returns after it. The
  contender's result builds on the holder's committed row.

## Attention cases

`cases/transition.json`, `cases/event.json`, `cases/roster.json`, `cases/respond.json` and
`cases/fingerprint.json` hold the attention cases (`tests/contracts/turn_attention_vectors.py`
and `tests/contracts/turn_attention_routes.py` record them).

- Their steps are `attention` ops (`transition`, `snapshot`, `set_metadata`, `clear_metadata`,
  `read_roster`, `respond`, `pane_fingerprint`) and `attention_seed` steps (`seed_row`,
  `open_prompt`, `seed_metadata`, `advance_clock`, `restart_manager`, `seed_seat`, `seed_run`,
  `seed_terminal`, `seed_task`, `set_variables`, `bind_caller`). The final step is always an
  attention op, and a seed step records only its op.
- Every case except a `fingerprint` case seeds its main session (`session`). Seeded seats, runs,
  terminals and tasks are named (`name`, starting with `synthetic-`) and referred to by name.
  An `entry` is `session` (the main session's entry), `session:<name>`, `run:<name>` or a
  literal `synthetic-` entry id.
- Each id of the main session and the named rows comes from one pool of UUIDs, sorted before
  the case runs; the n-th smallest is written `@id-<nn>@` and the sorted names take them in
  order, so the main session is `@id-00@` and every list Python sorts by id keeps its order.
  Generated attention ids are `@uuid:<n>@` ordinals; the case's machines, project and users are
  `@machine@`, `@remote-machine@`, `@unknown-machine@`, `@project@`, `@user@` and
  `@other-user@`.
- Each recorded attention op carries its `op`, its return as `result` (an HTTP refusal as
  `raised` with its `status_code` and `detail`, any other error with its type and message),
  and its collaborator calls in order (`calls`: attention events and notifications, metadata
  events, terminal write requests, pane captures, capability catalog reads and the node frames
  a remote write sends). An op on an `entry` also records that entry's row afterwards
  (`attention_row`); `transition` and `snapshot` record every `attention_states` entry id left
  (`rows`); store ops record the attention and metadata stores' log lines (`logs`).
- `seed_row` writes a row directly; its `age` is the frozen instant (default), `old` (two hours
  before it) or `future` (a fixed far-future timestamp). The database clock is real and the
  frozen instant lies before it, so only a `future` empty row outlives the empty-row sweep.
- A `transition` step with `"outer": "rollback"` runs inside an outer transaction that rolls
  back after the call returns. `"current"` as an expected identity, or as a respond step's
  `attention_id` or `fingerprint`, reads the entry's stored value first.
- A `respond` step's `pane` (or the case's) is `null` for an unresolved pane, or names the
  pane's `machine` (`local`, `remote` or `unknown`), its `target` and the texts its captures
  return in order (the last repeats; `null` is a capture that returns nothing). Its `write`
  scripts the local write's outcome: `delivered`, `indeterminate`, `suppressed`,
  `unknown_terminal` or `{"stage": "none" | "partial"}` for a write error at that stage. A
  remote pane's write goes through the hub's remote terminal path to the node double, which
  answers from the case's `node` list in order.
- A roster case's `catalog` maps provider to model to display name; without one the router has
  no capability catalog. The roster cache window follows the frozen clock.
- The prompt detector has no provider manifest, so the only prompt it detects is a numbered
  menu with a selection marker on one option.

## Waiver fixture

`waivers_fixture.json` holds `{"waivers": [...]}` with the two roster waivers,
`attention.get-roster.no-response-cache` and `attention.get-roster.publish-after-commit`. Each
entry names its ledger `surface`, the hub attention plan's debt entry (`plan_entry`), Python's
recorded answer, the corrected native answer and the `cases` whose recording shows the
difference. It is a fixture copy only: `docs/contracts/parity-waivers.json` is not changed.

## Not recorded

The observer's async wrappers order an input before later output with an asyncio lock and
worker threads. Only their outcomes are checkable, and the synchronous methods record those.
Compare-on-payload attention transitions have no Python emitter, so no case records them. The
insert's `ON CONFLICT DO NOTHING` race needs two writers on one absent row; only single-order
outcomes are recorded. The agent event the daemon publishes for each attention event is a
closure inside its orchestration wiring. The seen and metadata routes, the project-cookie
roster filter and the unavailable-service answers belong to the attention HTTP route cases.

## Replay

```bash
DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run pytest tests/contracts/test_turn_attention_corpus.py -q
```

Besides the replay, each case is replayed with its path broken (the reducer method its final
step calls, the observer method behind its final observer call, the reducer's locked apply
path for the lock-order case, or the production attribute behind an attention case's final
op); the outcome must change. The sweep case is also replayed with a sweep that does nothing.

## Re-record

A deliberate behaviour change is re-recorded, not hand-edited:

```bash
GOBBY_CORPUS_RECORD=1 DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run pytest tests/contracts/test_turn_attention_corpus.py \
  -k rerecord_committed_corpus --timeout=1800
```

Re-recording replays every case in one test, which takes longer than the default per-test
timeout of 300 s.

Review the diff before committing.
