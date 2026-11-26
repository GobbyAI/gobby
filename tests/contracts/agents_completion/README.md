# Agents completion corpus

This directory holds the committed contract for handing a run's terminal result to the
sessions waiting on it: the terminal delivery to in-memory and durable subscribers, the
completion waits on the registry and through a pipeline wait step, and `wait_for_agent`. Every
case is replayed in process on the agents launch family's harness; none starts a process, a
terminal or a provider CLI, and none signals a process.

- `manifest.json` names the schema version, the case kinds, the required case ids and the
  `cannot_record` entries: each behaviour Python has no answer for, the contract that defines
  it and why no case records it.
- `cases/terminal_delivery.json`: acknowledged, unacknowledged, missing-session and
  persist-failure wakes; a run nobody subscribed to; a failed notify; the durable fallback
  after a restart and its skip of sessions the registry already woke; a failed durable read;
  the persisted content for a signoff message, a continuation prompt and a plain message; a
  repeated delivery; concurrent callers that coalesce or rerun; a stopped owner loop; the
  `deliver_existing_terminal_run` answers for a missing, a running, a failed-wake and a
  closed-admission run; and `complete_and_notify_agent_run` for a running and a missing run.
- `cases/completion_wait.json`: a wait answered by a later or an earlier notification, a
  timeout, a result evicted before the waiter resumes, an unregistered id, a wait resolved by
  a terminal delivery, and a pipeline wait step with a valid and an invalid timeout.
- `cases/wait_for_agent.json`: a terminal run, an active run (once, twice, and bound to a live
  terminal), a run that settles while the subscription is written, an unknown run, no calling
  session, no completion registry, a failed subscription write and a headless caller.

Each case's `expect` block holds the call's `result` (or its `error`), the collaborator
`calls` (the logged registry's `notify`, `wake_sessions`, `cleanup` and `wait`, each wake and
each durable subscriber removal), the `registry` state for the case's ids and the `rows` of
`agent_runs`, `sessions`, `terminals`, `completion_subscribers` and `inter_session_messages`.

Re-record with:

```bash
GOBBY_CORPUS_RECORD=1 DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run --no-sync python -c \
  "from tests.contracts import agents_completion_corpus as c; c.record_corpus(c.CORPUS_DIR)"
```
