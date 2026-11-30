# Sessions lifecycle corpus

This directory holds the committed contract for the Python sessions lifecycle, replayed in
process: the expiry steps and the expiry cycle, its background loop and shared-row sweep, the
transcript-processing page, cycle and loop, session lineage, the Python answers of dropped
surfaces and the CLI's remote-owner refusal. Nothing here reaches a daemon, a terminal, a
provider CLI or a real process: a recorded process identity never matches a running one.

- `manifest.json` names the schema version, the layer, every case kind of the family and the
  operations each kind this corpus records may use.
- `cases/*.json` each hold `{"cases": [...]}`. A case carries `id`, `kind`, `operation`, the
  inputs its operation reads and the recorded `expect` block. A `drop` case also names the
  exact ledger `surface` it drops and the `decision` that drops it, and carries no `native`
  expectation.
- `waivers_fixture.json` is the fixture copy of the sessions waiver entries: per entry the
  hyphenated waiver `id`, its exact ledger `surface`, the sessions plan's entry
  (`plan_entry`, with the plan's own waiver spelling), Python's answer, the corrected native
  answer and the family whose case records Python's answer (`recorded_in`, tagged
  `debt:<id>`). The real waiver manifest is never changed by this corpus.

The loader (`tests/contracts/sessions_lifecycle_corpus.py`) refuses a stale `schema_version`,
another layer, operations for an undeclared kind, an unknown case kind or operation, a
duplicate case id, and a drop case that names no surface or carries a native expectation.
Cases come back sorted by file name, then in list order.

The recorder (`tests/contracts/sessions_lifecycle_recorder.py`) runs each case after the
vector harness resets process globals, under a temporary `HOME` and `GOBBY_HOME` that is also
the working directory, with this machine's id fixed to a synthetic UUID and one frozen clock
(`utc_now` in the lifecycle storage modules, `asyncio.sleep` in the lifecycle manager).
Database cases run on a migrated, empty schema of the isolated test hub; their row ages are
minutes before the database clock, with margins on every threshold. Seeded sessions, the
project and both machines are written as `@<name>@`, other UUIDs as `@uuid:<n>@`, and paths
under the case home as `<home>`. Seeding and read-back live in `sessions_lifecycle_seed.py`,
shared helpers in `sessions_lifecycle_support.py`, and the replays in
`sessions_lifecycle_replay_expiry.py`, `sessions_lifecycle_replay_processing.py` and
`sessions_lifecycle_replay_surfaces.py`.

A seeded `terminal_context.parent_pid` is a synthetic pid above any host's largest pid
(4,194,304); the seed refuses any other value, so no row names the test runner or another
real process. A case's `processes` (`pid`, `create_time`, optional `name`, `cmdline`,
`environ` and `tty`) are the live synthetic processes the recorded-process and
foreground-ownership probes and terminal binding answer for while the case runs; every other
pid answers as no such process. A row whose `parent_create_time` differs from its process's
`create_time` is a live pid with a mismatching identity. On the foreground-ownership probe
(the seat-left check and terminal binding), a declared process is the foreground group of its
own terminal, so a row whose identity matches a declared process owns its seat. The `ps`
foreground-group query that terminal binding runs answers the same way. A declared process's
optional fields default to empty, and a declared process has no parents, so terminal binding
never finds the shell among a process's ancestors: it verifies no seat, and a binding repair
can only refuse. No case records a successful bind.

`expect` is written by the recorder, never by hand: `GOBBY_CORPUS_RECORD=1` fills every case's
`expect` block from a fresh replay; a default run leaves the case files unchanged. To
re-record:

```bash
DATABASE_URL=postgresql://gobby_test:gobby_test@127.0.0.1:60892/gobby_test \
GOBBY_CORPUS_RECORD=1 GOBBY_TEST_PROTECT=1 uv run python -c \
  "from tests.contracts import sessions_lifecycle_corpus as c; c.record_corpus(c.CORPUS_DIR)"
```

Review the diff before committing; a re-record that changes an `expect` block is a behavior
change and needs its own rationale.

Operations the recorder replays:

- `expiry` store steps (`idle`, `orphaned_handoff`, `prune_workflows`, `cleanup_state`,
  `stale`, `empty_expire`, `empty_prune`): one session manager step with the case
  `arguments` over seeded `sessions`, `terminals`, `session_variables` (an `operator_hold`
  is placed a number of minutes before the frozen clock), `pending_interactions` and
  `step_instances`. `expect` holds the step's return, the status transitions it announced
  (sorted) and the state it left: each seeded session's status or `absent`, and the remaining
  rows of the other seeded tables.
- `expiry`/`cycle`: the lifecycle manager's expiry cycle over seeded rows, the foreign steps'
  `startup_marks` and `thread_hosts` included, with the case `config`.
- `expiry`/`cycle_order`: the same cycle over a session manager double and doubled foreign
  steps; `step_results` scripts each return and `expect.calls` records every step in order
  with its thresholds.
- `expiry`/`loop`: the expire loop for `iterations` passes with the sweep and the prompt-file
  cleanup doubled, optionally `machine_local_only`; `expect` holds the calls and the sleeps.
- `expiry`/`sweep`: the shared-row sweep with its steps doubled and `failing_steps` raising.
- `processing`/`pending`: pending-transcript pages over seeded rows per `queries` entry.
- `processing`/`cycle`: one processing cycle over a session manager double; `pages` and each
  `sessions` entry script the collaborators, and `expect` holds the processed count, the calls
  and the cursor the cycle leaves.
- `processing`/`loop`: the processing loop for `iterations` passes, `failing_iterations`
  raising.
- `lineage`/`is_ancestor`: each `queries` entry over a seeded parent chain, cycles included.
- `drop`/`cli`: the dropped verb through the `gobby sessions` click group on a seeded database
  (`@project@` stands for the seeded project's id), with its exit codes, output and the
  `observe` columns afterwards. `drop`/`http` and `drop`/`mcp` record the sessions router's and
  the sessions registry's answer for the dropped route and tool.
- `remote_owner`/`cli_summarize`: `gobby sessions summarize` for a session another machine
  owns (`@session:<name>@` stands for the seeded session's id).

The handoff kinds (`set_handoff`, `compact_delivery`, `web_chat`, `expire`, `fresh_session`)
run over `sessions_lifecycle_handoff_support.handoff_world`: the seeded rows plus the case's
`transcripts` (files under the case home), `agent_runs`, claimed `tasks` and session columns.
Their clock also freezes `utc_now` in the handoff modules, `asyncio.sleep` in the compaction
ladder, the pane submit ladder, the continuation sender and the delivery hook, `time.monotonic`
in the ladder's settle wait, and `datetime.now` in the continuation markers. Every process
launch is refused and every live pane is served by a recording runtime (`panes` scripts it):
`expect.terminal_calls` lists its writes in order, a run of keys as `keys` blocks with a
`repeat` count, and a pane plays the provider. An `on_interrupt` key or a submitted command
(`on_submit`) can append transcript records and change the screen, a submitted prompt starts
a turn as the CLI's prompt hook would, and a `dead` pane refuses snapshots and writes. Live
panes start with an empty composer on the bound composer ledger. Attempt ids are written as
`@hex:<n>@`, this daemon's dispatch owner as `@dispatch-owner@`. The replays live in
`sessions_lifecycle_replay_handoff.py`, `sessions_lifecycle_replay_delivery.py` and
`sessions_lifecycle_replay_boundary.py`, whose docstrings name each operation's inputs:

- `set_handoff` (`gate`, `reuse`, `stage`, `claim`, `restore`): the registered tool called in
  the caller's MCP context; `expect.tool_result` is its result.
- `compact_delivery` (`classify`, `post_tool`, `deliver`, `ladder`, `failure`, `restart`,
  `stop`): one staged attempt, then its classification, post-tool scheduling, direct delivery,
  failure compensation, start-up recovery or Stop recovery. `confirm_seconds` shortens the
  compact boundary watch, which production holds open for ten minutes.
- `web_chat` (`registry_unavailable`, `compact`, `queued_drain`): the tool over a live
  web-chat registry and a scripted chat session, a running turn held where `active_turn`.
- `expire` (`route`, `tracked`, `untracked`): the expire route over a server double.
- `fresh_session` (`successor`, `spawned_clear`, `operator_clear`, `retire_legacy`): the
  native clear successor binding, a spawned seat's clear teardown, the identity reset and the
  legacy clear retirement.

In the `expire` and `fresh_session` cases `os.kill` and `os.killpg` are recorded and never
delivered (`expect.signals`, `expect.probes`), and every seeded process id is above any
host's largest pid.
