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

- `session` is `null` for a case whose session has no row. Every identity (`external_id`,
  `terminal_id`, `run_id`, `project`) starts with `synthetic-`.
- Every `evidence` names its `event_time`: `TurnEvidence`'s default factory reads the real clock,
  which no module patch reaches.
- Seed steps (`set_session_status`, `arm_coordination_wait`, `write_queued_prompt`,
  `seed_attention_row`, `advance_clock`) record only their op.
- Each reducer or observer call records its return as `result` (or `raised` with the error type
  and message), the `attention_states` row after the call (`attention_row`), the session's
  status columns after the call (`session`), the collaborator calls it made in order (`calls`:
  attention events and notifications, session status writes and change notifications,
  coordination-wait and transcript reads) and its log lines (`logs`). Generated ids are written
  as `@uuid:<n>@` ordinals.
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
