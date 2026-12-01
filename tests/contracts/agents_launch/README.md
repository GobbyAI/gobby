# Agents launch corpus

This directory holds the committed contract for launching an agent run and for ending and
watching it: a local spawn through `execute_spawn`, a remote spawn through
`spawn_remote_agent`, a call of the `spawn_agent` tool for either machine, a remote cancel
through `remote_cancel.cancel`, local cancel and stop, the capture barrier, a remote stop and a
node's terminate post, live output, agent capture and result payloads, `wait_for_output`, the
remote and local idle verdicts, reported pane state and the health pass. Every case is
replayed in process; none starts a process, a terminal or a provider CLI, and none signals a
process.

- `manifest.json` names the schema version, the case kinds, the required case ids and the
  `cannot_record` entries: each code Python never emits, the contract that defines it and why
  no case records it.
- `cases/local_spawn.json`: one launch per provider, a provider missing from `PATH`, an unknown
  provider, an unsupported sandbox request, a provider-native sandboxed launch, typed and
  untyped runtime prepare failures, and a commit whose outcome is in doubt.
- `cases/local_spawn_tool.json`: placed launches (a reserved tab, a placement that names no
  workspace, a tab reservation and a pane bind the workspace refuses as busy) and
  `resume_session_id` (an ended seat resumed unplaced, a live seat refused, a seat whose
  recorded tab is empty, a seat that recorded no workspace).
- `cases/remote_spawn.json`: one routed `agent.spawn` frame, a loopback generation endpoint,
  the machine agent cap, deliveries in doubt, a refusal before delivery, an invalid model, a
  failed prepare, the sandbox requirement, the runner's refusal, and a terminal row or lease
  that cannot be written.
- `cases/remote_spawn_tool.json`: the project agent cap, resume targets (another project's, a
  live one, a short reference, a retype granted by the definition) and closed-task refusal
  and override.
- `cases/remote_cancel.json`: a cancel the node reports as stopped, not stopped or not found,
  a cancel that closes the terminal, and a reply the hub cannot read.
- `cases/local_terminate.json`: a parent-side cancel, `stop_agent_run`, and a stop interrupted
  inside its kill and retried, each with one terminal transition and one parent delivery. The
  call log records each capture write (`persist`) and shows it before every kill.
- `cases/capture_barrier.json`: termination refused before the kill by a failed intent write,
  a failed capture slot write, a competing terminator's capture and a held capture lock.
- `cases/kill_capture_refusal.json`: `kill_agent` closing the run's terminal when each of those
  capture refusals stops the close. Python drops the refusal and answers `no_target_pid`, the
  answer its callers treat as a stopped run; each case is tagged
  `known_bad_candidate:kill-agent-drops-capture-refusal` and must not be ported as is.
- `cases/remote_stop.json`: TERM, one grace sleep and KILL through the node, with and without
  the run stopping.
- `cases/remote_terminate.json`: a node's terminate post for a provider stall and a bootstrap
  stall, and for a settled run, a run under recovery and a hub without terminal services.
- `cases/live_output.json`: bounded local output, unavailable services, a failed capture, an
  exited terminal and a remote run's reported tail.
- `cases/agent_capture.json`: a local and a remote run's persisted capture page.
- `cases/wait_for_output.json`: a match, timeout, an ended run, a lost pane, failed captures,
  a pattern over its time budget, an unknown run, a run with no terminal, an invalid pattern
  and a missing runtime registry.
- `cases/remote_idle.json`: a reprompt through the node, exhausted reprompts, a full context
  and a held draft.
- `cases/health_pass.json`: one health pass calling the remote run reconciler.
- The edge cases, beside the files above:
  - `cases/remote_cancel_edges.json`: a cancel refused as `no_terminal` or `machine_not_owned`
    before any node command, and one whose node is offline.
  - `cases/remote_stop_edges.json`: stops of a node terminal bound to no run, or naming a run
    that is gone, which send the node nothing.
  - `cases/remote_terminate_edges.json`: a post for a run bound to a closed task, and a doom
    loop post.
  - `cases/capture_barrier_edges.json`: the synchronous capture-before-kill losing its slot to
    a competing terminator.
  - `cases/live_output_edges.json`: a running run's result advertising live output without a
    terminal snapshot.
  - `cases/agent_capture_edges.json`: the page limits, Unicode and out-of-range offsets, a
    missing start or end marker, embedded and legacy bare end markers, and a health-fail
    capture read whole.
  - `cases/agent_result.json`: the result payload's capture rules: a truncated tail excerpt, a
    stored report, an agent-end handoff, a capture surfaced as the result, and sandbox
    diagnostics.
  - `cases/wait_for_output_edges.json`: a non-numeric argument, a match on an ended run, a
    third failed read on the deadline, and a wait cancelled during a pane read.
  - `cases/remote_idle_edges.json`: a reported quota hint that reprompts and never fails.
  - `cases/local_idle.json`: a local run reprompted from its own pane.
  - `cases/reported_pane.json`: a stale revision, tails stored before an accepted report, a
    stopped pane, an injection clearing attention, and an unknown attention kind that does
    not block the pane after it.

`expect` holds the call's result, the node frames sent, the collaborator call log, each fake
runtime's launch record (argv, working directory, environment keys, title) and the rows of
`agent_runs`, `sessions`, `terminals`, `tasks` and `task_dispatch_mutex` after the call. UUIDs
are written as ordinals or as the seeded role they name, the case root and the repository as
`<case>` and `<repo>`, times as `<datetime>`; environment values are never recorded.

Each replay runs inside the reusable fake launcher (`tests/contracts/agents_launcher.py`): the
no-subprocess guard, a fake runtime bound to every spawn request, the sandbox preflight as a
logged no-op and a scripted `shutil.which`. The node double answers node commands and records
their frames, the clock is frozen, and the isolated test-hub schema is reset before each case
seeds its synthetic world under a temporary `HOME` and `GOBBY_HOME`. Host collaborators (the
trust-profile write, version probes, the managed sandbox install and launch, process start
times) are doubled and logged.

## Synthetic only

Every agent, workflow, definition, pipeline, rule or team name a case carries starts with
`synthetic-`; the loader refuses any other name except the `default` system agent. No case
names, loads or asserts a bundled definition.

## Replay

```bash
DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run pytest tests/contracts/test_agents_launch_corpus.py -q
```

Besides the replay, each case is replayed with its production seam broken (the outcome must
change) and with its seam starting a process (the launcher guard must refuse it before any
launch entry point is reached).

## Re-record

A deliberate launch change is re-recorded, not hand-edited. With `GOBBY_CORPUS_RECORD=1`,
`record_corpus` writes the observed blocks back into the case files:

```bash
GOBBY_CORPUS_RECORD=1 DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run python -c \
  "from tests.contracts import agents_launch_corpus as c; c.record_corpus(c.CORPUS_DIR)"
```

Review the diff before committing. A re-record that changes an expect block is a behavior
change and needs its own rationale.
