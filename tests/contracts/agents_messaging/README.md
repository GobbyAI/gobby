# Agents messaging vectors

This directory holds the committed contract for Python's inter-session message delivery and
live wakes: the mailbox (`src/gobby/sessions/mailbox.py`, `mailbox_delivery.py`), the
`send_message` tool's delivery status, daemon notices, the wake dispatcher's session-state,
web-chat and SDK paths (`src/gobby/events/wake*.py`), the local composer gate, a node
terminal under each reported composer state, batch wakes, turn-end replay, and teams admitted
through a synthetic team pipeline (`src/gobby/agents/team_lifecycle.py`,
`src/gobby/mcp_proxy/tools/runbook_seat_tools.py`).

- `manifest.json` names the schema version, the case kinds (`delivery`, `wake`, `composer`,
  `node`, `batch`, `replay`, `team`), the step ops per kind, the collaborators a case may
  fail, the synthetic team pipeline, the families this one references instead of recording,
  what is deliberately not recorded, and the platform record.
- `cases/*.json` each hold `{"cases": [...]}`. The loader
  (`tests/contracts/agents_messaging_corpus.py`) reads every file; a missing `cases/` directory
  loads as no cases.

## Case shape

```json
{
  "id": "composer_draft_withholds_the_wake",
  "kind": "composer",
  "provenance": "synthetic",
  "session": {"external_id": "synthetic-session", "source": "codex", "status": "idle"},
  "steps": [
    {"op": "seed_terminal", "terminal_id": "synthetic-terminal"},
    {"op": "report_composer", "terminal_id": "synthetic-terminal", "state": "draft"},
    {"op": "dispatch_live_wake"}
  ],
  "expect": {"steps": ["... one recorded entry per step ..."]}
}
```

- Every identity (`external_id`, `terminal_id`, `run_id`, `project`, `machine_id`, `team_id`,
  `definition`) starts with `synthetic-`.
- Seed steps record only their op. Every other step records its return as `result` (or
  `raised` with the error type and message), the collaborator calls it made in order
  (`calls`: terminal writes, batch sender calls, web-chat registry and SDK resumer calls,
  attention reads and writes, composer retry scheduling), the table deltas it caused (`db`:
  message rows, session variables, agent run results, team rows) and its log lines (`logs`).
  Generated ids are written as `@uuid:<n>@` ordinals.
- A `node` case also records the node double's outbound frames (`frames`); a node terminal is
  never typed into, so a withheld wake sends none.
- A case's optional `failure` (`{"collaborator", "method"}`) makes that collaborator raise for
  the whole case; a step's optional `fail`, with the same shape, makes it raise during that
  step only.
- `team` cases run the synthetic team pipeline named in the manifest: its first step is the
  admit step, and its seat step is never run, so no case launches a seat. The team tools run
  under the named caller's session context over a temporary Git main checkout.
- No step op starts with `wait_for_`: coordination and completion waits are recorded once, in
  `agents_completion`.

## Doubles

Wakes write to the fake native runtime (`tests/terminals/fakes.py`), never a real terminal.
The native batch sender, web-chat registry, SDK resumer, activity probe and lease focus
registry are recording doubles passed to the dispatcher. Node terminals are answered by the
frame-recording node double (`tests/contracts/node_double.py`), and their composer reports
are case inputs. No case launches a provider CLI, uses tmux or signals a process; every case
runs under a temporary HOME on its own isolated test-hub schema with a frozen clock.

## Replay

```bash
DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run pytest tests/contracts/test_agents_messaging_corpus.py -q
```

Besides the replay, each case is replayed with its production path broken (the mailbox
persist or wake hand-off its final delivery step calls, the dispatcher's session read for
wake and composer cases, the node pane store for node cases, the native batch send for batch
cases, the replay run for replay cases, and the team tool's production call for team cases);
the outcome must change.

## Re-record

A deliberate behaviour change is re-recorded, not hand-edited:

```bash
GOBBY_CORPUS_RECORD=1 DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
  GOBBY_TEST_PROTECT=1 uv run pytest tests/contracts/test_agents_messaging_corpus.py \
  -k rerecord_committed_corpus --timeout=1800
```

One test replays every case, so the re-record outruns pytest's default 300 s per-test timeout;
`--timeout=1800` gives it room.

Review the diff before committing.
