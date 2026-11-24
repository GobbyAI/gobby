# Turn and attention vectors

This directory holds the committed contract for Python's turn lifecycle reducer
(`src/gobby/sessions/turn_lifecycle.py`), the row lock it takes, and the terminal turn observer
(`src/gobby/sessions/terminal_turn_observer.py`). The attention store, event, roster, respond
and pane-fingerprint vectors join this family in later slices.

- `manifest.json` names the schema version, the case kinds (`reducer`, `lock_order`,
  `observer`), the step ops per kind, the collaborators a case may fail, what is deliberately
  not recorded, and the platform record.
- `cases/*.json` each hold `{"cases": [...]}`. The loader (`tests/contracts/turn_attention_corpus.py`)
  reads every file; a missing `cases/` directory loads as no cases.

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
  swallows.
- A `lock_order` case names the generation its holder writes (`holder.generation`) and the
  contending call (`contender`). It records the four barrier points in the order they happened:
  the holder took the row with `SELECT ... FOR UPDATE` on its own connection, the contender's
  reducer call was seen waiting on the holder's transaction, the holder committed, the contender
  returned. The contender's result builds on the holder's committed row.

## Not recorded

The observer's async wrappers order an input before later output with an asyncio lock and
worker threads. Only their outcomes are checkable, and the synchronous methods record those.
Compare-on-payload attention transitions have no Python emitter, so no case records them.

## Replay

```bash
DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run pytest tests/contracts/test_turn_attention_corpus.py -q
```

Besides the replay, each case is replayed with its path broken (the reducer method its final
step calls, the observer method behind its final observer call, or the reducer's locked apply
path for the lock-order case); the outcome must change.

## Re-record

A deliberate behaviour change is re-recorded, not hand-edited:

```bash
GOBBY_CORPUS_RECORD=1 DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run pytest tests/contracts/test_turn_attention_corpus.py -k rerecord_committed_corpus
```

Review the diff before committing.
