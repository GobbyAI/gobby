# Agents completion corpus

This directory holds the committed contract for handing a run's terminal result to the
sessions waiting on it: the terminal delivery to in-memory and durable subscribers, the
completion waits on the registry and through a pipeline wait step, and `wait_for_agent`; and
for the run lifecycle transitions and stale-run, session-expiry and startup sweeps around it. Every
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
  closed-admission run; `complete_and_notify_agent_run` for a running and a missing run; a
  delivery handed over from a foreign loop to the owner loop; a cancelled caller whose owned
  delivery still settles; and a rerun after a failed subscriber-row removal.
- `cases/completion_wait.json`: a wait answered by a later or an earlier notification, a
  timeout, a result evicted before the waiter resumes, an unregistered id, a wait resolved by
  a terminal delivery, and a pipeline wait step with a valid and an invalid timeout. A waiter
  blocked on a run registered with no subscriber and no wake callback loses the delivered
  result to the delivery's cleanup and raises `CompletionResultEvictedError`; that case is
  tagged `known_bad_candidate:completion-waiter-evicted-on-delivery` and must not be ported
  as is.
- `cases/wait_for_agent.json`: a terminal run, an active run (once, twice, and bound to a live
  terminal), a run that settles while the subscription is written, an unknown run, no calling
  session, no completion registry, a failed subscription write and a headless caller; a
  consumed daemon-stop original followed to its running successor; and a parked original
  that registers a recovery-pending wait.
- `cases/coordination_wait.json`: durable coordination waits on another session (a keyed
  release, a status set, a status matched at registration, a reply owner defaulting to the
  spawning parent, a deadline, an owner end, a waiter's cancel and a repeated registration)
  and the delivery worker (an unacknowledged first wake retried, a wait settled while the
  listener was disconnected, the start-up re-arm of a lapsed wait and a waiting wait's
  scheduled deadline).
- `cases/relaunch.json`: resuming a daemon-stop parked run on the fake launcher: a finalized
  successor that takes its subscribers, a refusal before any successor, the rollback after a
  failed sandbox preparation, a provisional successor finalized at its first hook, a refused
  placement that parks the successor, and the parked retry's failure bound.
- `cases/watchdog_reprompt.json`: the idle and the provider-capacity reprompts under the
  composer gate: held by an operator draft, the drain then the prompt, the idle interrupt
  after a failed drain, the capacity path's failed sequence counted with no interrupt, and
  failed writes at the attempt bound.
- `cases/parked_verdict.json`: the idle check and the autonomous stuck check for a session
  waiting on a memory-only and on a durable-only completion subscriber.
- `cases/watchdog_transition.json`: the initialization timeout for a run with a live and with
  an exited terminal, the recovery-window reap of a parked original, the reconciliation of a
  pending fail and the cleanup chain that fails a running run.
- `cases/run_transition.json`: agent run storage transitions on a run written straight to
  storage: start from pending and from running; complete, fail, timeout and a daemon-stop
  cancel with the child session each one expires or idles and the terminal complete exits; a
  cancel that keeps a terminal the in-doubt registry holds; the refusals for a failed run, an
  open transaction and a prompt-delivery failure after the child binds; the managed
  credential revoke; and the sandbox violation count patch.
- `cases/watchdog_sweep.json`: the stale sweeps timing out a running run past its own and the
  default timeout, skipping one with a live terminal and a provisional resume successor,
  failing a pending run with and without a live terminal, delivering the run they transitioned
  and retaining the subscribers of a run a concurrent writer set running again; the session
  expiry of terminal runs and its skip of a daemon-stop parked session; and the startup
  subscriber recovery redelivering a local terminal run's rows, leaving a foreign run's rows
  and rehydrating an active run's subscribers.

Each case's `expect` block holds the call's `result` (or its `error`), the collaborator
`calls` (the logged registry's `notify`, `wake_sessions`, `cleanup` and `wait`, each wake,
each durable subscriber removal, each managed credential revoke and each sandbox reap step),
the `registry` state for the case's ids and the `rows` of `agent_runs`, `sessions`,
`terminals`, `completion_subscribers` and `inter_session_messages`, plus
`coordination_waits` for the coordination cases and `attention_states` for the reprompt and
parked verdict cases; a run's `resume_metadata_json` is decoded from the text the database
returns, with its timestamps read as `<datetime>`. The reprompt and watchdog cases also log
each terminal write as `write_coordinator.write` or `write_coordinator.run_sequence` with its
`action_key` and `steps`, and each fake terminal kill.

Re-record with:

```bash
GOBBY_CORPUS_RECORD=1 DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run --no-sync python -c \
  "from tests.contracts import agents_completion_corpus as c; c.record_corpus(c.CORPUS_DIR)"
```
