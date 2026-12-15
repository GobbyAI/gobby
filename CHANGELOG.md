<!-- markdownlint-disable MD024 -->


# Changelog

All notable changes to Gobby are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Breaking Changes

- Remove tmux support. Native gterm-hosted terminals are the only terminal kind;
  external multiplexer sessions are unmanaged. Terminal settings move under
  `terminals`; migrations 502–503 retire old terminal rows, fields, and configuration. The
  frame protocol moves to version 2 (control stays at version 1), and the web
  terminal badge reads `TERMINAL`.
- Remove the dead Ink setup wizard, the `gobby setup` command, and the
  `@gobby/setup` bundle. Use `gobby install` for first-run setup.
- Remove the service-only `gobby install --falkordb` option. Default, `--all`,
  and `--config-only` installs provision PostgreSQL, Qdrant, and FalkorDB as
  one required stack.
- Remove the `gobby-artifacts` MCP server and its `show_file` tool. The Web UI
  continues to render plans, FilesTab previews, and generated images through
  their independent UI-owned paths.
- Daemon HTTP, MCP, memory, and WebSocket surfaces now require authentication
  by default. Existing installations must re-run `gobby install` to provision
  `~/.gobby/local_cli_token` and refresh installed Git-hook curl bodies before
  restarting onto this change. Additional client machines need a `0600` copy
  of the hub token.
- Rebuild and reinstall the `ghook`, `gcode`, and `gwiki` Rust binaries before
  restarting the daemon so every daemon-facing Rust client sends the bearer
  token. Standalone direct-hub `gcode` and `gwiki` access continues to use the
  PostgreSQL DSN and KEK contract.
- `gobby auth` is now a command group. Use `gobby auth credentials [--remove]`
  for browser credentials and `gobby auth token [--show] [--rotate]` for the
  local daemon API token.
- Web UI passwords are stored as salted scrypt hashes. Daemon startup
  automatically migrates a decryptable legacy encrypted `auth.password` value
  and removes the legacy entry.
- Streamable HTTP MCP clients now connect directly to `/mcp`; the accidental
  nested `/mcp/mcp` route has been removed.

Set `auth_mode: disabled` in `bootstrap.yaml`, or run `gobby install --auth-mode
disabled`, only for an explicitly trusted isolated environment.

### Fixed

- Drop queued Grok briefing and turn-context injects on `set_handoff` compact,
  session-start, and Grok PostCompact so stale compact-pressure copy cannot deny
  the next PreToolUse after occupancy has already fallen.
- Parse Grok `updates.jsonl` unix-second and millisecond timestamps so close
  windows can exclude pre-close validation runs instead of treating every event
  as `now()`.
- Include the session's latest own task-close time in the found-work stop
  analysis cache key so a close or daemon restart cannot keep serving a stale
  red-run list.
- Include the daemon process boot time in that cache key so a restarted
  process cannot replay another process's persisted red-run list.

## [0.8.1] — gobby-core — 2026-07-14

### Added

#### gobby-core

- **Authenticated daemon clients** — shared local-token primitives let Rust
  helpers authenticate daemon HTTP requests using `~/.gobby/local_cli_token`.

### Fixed

#### gobby-core

- **Daemon and search hardening** — bound daemon request behavior, secure native
  service provisioning, and reject malformed or boolean search syntax.

## [0.7.2] — ghook — 2026-07-14

### Fixed

#### ghook

- **Daemon-down Stop-hook posture** — Codex `Stop` remains fail-closed. AGY
  `Stop`, Grok `stop`, Claude `Stop`, Droid `Stop`, and Qwen `AfterAgent` now
  fail open when the daemon is unreachable. Existing startup, session, and
  pre-compact critical hooks remain fail-closed.

## [0.4.9] - 2026-05-26

0.4.9 focuses on PostgreSQL-only runtime hardening, build/review completion
gates, smarter memory recall, agent/session reliability, and release validation
cleanup.

### Added

- Add the backgrounded `memory-recall-helper` agent, parent turn sequencing,
  stale-helper cancellation, quiet agent completion, inline memory delivery
  deduplication, and delivery freshness guards for smarter turn-start memory
  recall.
- Add completion-readiness verification evidence, manual review evidence
  recording, configurable validation detection, and robust validation wrapper
  parsing for task and stage completion gates.
- Add build-coordinator gating for `gobby build`, dispatch ticks across task
  managers, review signoff relay, build history storage, and coordinator wakeups
  after agent completions.
- Add Codex hook `updatedInput` rewrites, provider-aware Gobby skill routing,
  code-index skill updates, and validation-detection project settings UI.

### Changed

- Complete the PostgreSQL-only runtime cleanup by removing remaining SQLite
  migration/storage paths, keyring bootstrap runtime access, and legacy local
  runtime routes.
- Split workflow observers, app config leaf models, task CRUD helpers, and task
  completion gates into smaller focused modules.
- Route generated isolated `gcode` runtimes through the daemon-only PostgreSQL
  DSN broker ref and raise the managed `gcode` pin to `0.8.4`, preventing
  short-lived `gcode` helpers from opening the OS Keychain directly.
- Let bootstrap readers parse pre-database fields without resolving
  `database_url_ref`; daemon/runtime database startup paths opt into DSN
  resolution explicitly.

### Fixed

- Preserve project/session context through MCP calls, dispatch spawn, compact
  self, generated validation commands, and inter-session message delivery.
- Harden agent lifecycle handling: cancelled-session tracking, stale helper
  cancellation, live no-run dispatch leases, reused isolation metadata,
  sandbox loopback access, trusted Codex worktrees, tmux text injection, and
  pane wake diagnostics.
- Repair completion and review flow edge cases, including stalled planner
  handoffs, nested expansion locks, project-scoped close refs, approved plan
  expansion manifests, manual verification metadata, and admitted validation
  failures.
- Stabilize pre-push validation by fixing high test-quality assertion gaps,
  local install/config/handoff workflow tests, local coverage reporting, and
  generated report cleanup.
- Run the installed-wheel UI smoke test against the same local PostgreSQL
  pg_search test container as Python CI and make setup wizard coverage less
  sensitive to CI timing jitter.
- Reuse the registered branch-local CI workflow path so the release SHA can be
  verified without relying on manual workflow dispatch.
- Refresh the bundled-content manifest so packaged workflows, rules, prompts,
  and skills match the 0.4.9 source tree.
- Quiet expected validation, CodeRabbit, tmux, KG extraction, websocket, and
  terminal shutdown noise without hiding actionable failures.

### Security

- Exclude `fastapi` 0.136.3 after `pip-audit` flagged MAL-2026-4750; lock
  FastAPI to 0.136.1 until a safe newer release is available.

### Release

- Bump the package and `src/gobby/__init__.py` version to 0.4.9 and regenerate
  the workspace lockfile entry.

## [0.4.6]

A patch release focused on a tri-state activity-panel layout, a redesigned
task detail-pane, store-agnostic inline task editing, task quick-menu
mailbox delivery, `send_message` alias removal, SQLite migration baseline
flattening, a websocket-voice package split, and broad CodeRabbit/review
hardening since `0.4.5`.

The abandoned Tasks List/Board (Jira-style) / kanban experiment was built
and fully reverted within this window and is intentionally omitted — it
nets to no user-facing change.

### Added

- Add a tri-state activity-panel layout keystone (chat / split / panel)
  (#14768).
- Redesign the task detail-pane information architecture and fix the
  owner-label bug (#14772).
- Add store-agnostic inline task field editing (#14771).
- Add task quick-menu mailbox delivery (#14760).
- Make discovery agents persona-capable (#14757).
- Improve attached-mode proxy UX (#14327).
- Scope chat attachment storage by project (#14779).
- Add an active session status glyph (#14812).
- Add a `gcode` skill definition and plugin configuration for AST-aware
  code navigation.

### Changed

- Remove the `send_message` target alias and legacy positional priority,
  updating all priority references (#14763, #14796, #14798).
- Split `useChat` state wiring and the websocket voice module into
  packages (#14753, #14809).
- Flatten the SQLite storage migrations to a single baseline at 260
  (#14070, #14790).
- Restrict preview-iframe sandbox permissions and clean up MessageItem
  indentation.
- Shell-quote `agent_name` via `shlex.quote` when sending tmux commands.

### Fixed

- Clean up workflow agent child sessions (#14754).
- Let native Skill calls pass through (#14755).
- Verify bundled content in packaged installs (#14759).
- Handle web restart timeouts (#14761).
- Reject ambiguous `send_message` target aliases (#14762).
- Harden task payload logging and validate optional task payload fields
  (#14766, #14781).
- Complete the queued attachment send path and harden chat attachment
  handling (#14777, #14780).
- Show honest task-state icons in the list viewer (#14769).
- Clean up SQLite worker connections (#14778).
- Derive a definitive build_state for Resume Build (#14770).
- Clean up activity task refs (#14784).
- Resolve mypy Any-return errors (#14793).
- Align web session dropdown behavior (#14795).
- Address review-finding regressions (#14794).
- Match Claim/Release button styling to sibling actions (#14797).
- Apply the sandbox attribute to the PDF iframe in MessageItem.
- Avoid legacy lifecycle stage audit matches (#14807).
- Satisfy React hook lint in the activity UI (#14810).
- Surface runtime import failures in the former embedded TTS provider (#14811).
- Handle missing hook-server state (#14813).
- Apply CodeRabbit/review cleanup across batches (#14764, #14765, #14782,
  #14788, #14789, #14791, #14799, #14800, #14802, #14803, #14804, #14815).

### Docs

- Correct the bundled-sync invariant (#14758).
- Add the one-surface UI migration plan draft (#14814).

### Release

- Open the 0.4.6 development line and bump the package version to 0.4.6
  (#14751).
- Add a CODEOWNERS file with @joshwilhelmi as the global owner (#14752).

## [0.4.5]

A patch release focused on MCP discovery timeout hardening, memory-digest
atomicity and retry, agent trust-lock contention, header/chrome polish, a
service-installer module split, and review/test hardening since `0.4.4`.

### Added

- Reorder header actions to `[Down][Project][Light/Dark]` and relocate the
  Logout control into the hamburger menu under Configuration, rendered only
  when auth is enabled, adding `role="group"` and an aria-label to the
  project selector container (#14745).

### Changed

- Split the service installer into focused `service_common` and
  `service_linux` modules, reducing large-file pressure while preserving
  install behavior under test (#14741).
- Promote the inline sidebar `LogoutIcon` into the shared `AppIcons` module
  (18px feather style) with no behavior change (#14746).

### Fixed

- Address review cleanup findings across task lifecycle routing, attachment
  handling, frontend task/chat polish, and focused regression tests (#14799).
- Time out MCP discovery calls and add a discovery time-budget check so
  discovery cannot exceed its timeout limits (#14735).
- Persist memory-digest state atomically and retry invalid memory turn
  records instead of dropping them (#14734, #14747).
- Continue the web chat compaction fallback instead of aborting when the
  primary compaction path is unavailable (#14733).
- Avoid serialized agent trust-lock acquisition so concurrent trust checks
  no longer block each other (#14732).
- Fail closed on missing tool output in the safe evaluator and normalize
  task-tree iterable inputs in workflow condition helpers (#14736, #14737).
- Restore activity task filtering in the Tasks tab (#14742).
- Show the header connection chip only when the daemon is down, using a
  single "Down" label at all viewport widths (#14744).
- Remove trailing periods from empty-state bylines in the Sessions tab and
  chat message list (#14748).
- Address release review findings across the service installer, terminal
  session, MCP discovery, and project selector, apply deferred review
  polish, and add session-persistence and theme-toggle test coverage
  (#14726, #14738, #14739, #14743).

### Release

- Open the 0.4.5 development line, bump the package version to 0.4.5, and
  regenerate the workspace lockfile entry (#14740).

## [0.4.4]

A patch release dominated by a web design-system and accessibility pass
(light-mode rework, a header theme toggle, deutan-safe status indicators,
anti-pattern cleanup), Homebrew distribution, voice/PTT and tmux session
reliability, a memory consolidation service, and broad review hardening
since `0.4.3`.

### Added

- Add a Homebrew distribution mode (#14724).
- Add a header sun/moon theme toggle (#14723).
- Add a memory "dream" service that consolidates and cleans up project
  memories with revertible snapshots.
- Auto-compact the web chat after a task is closed (#14605).
- Add a shared `<Heading>` primitive and migrate raw `<hN>` call sites
  across the web app to it (#14591, #14667).
- Add `paused`/`stopped` kinds to `ActivityRowStatusDot` (#14673).
- Add chart-series tokens, a dash helper, and a `--bg-deep` token; drop
  raw black `color-mix` in pipelines reporting (#14594, #14598).
- Enable `jsx-a11y/label-has-associated-control` and fix all 83
  violations (#14590).
- Generate atomic digest JSON titles and reject placeholder titles
  (#14666, #14670).

### Changed

- Rework the light theme: de-white the neutral ramp, replace muddy accent
  washes with a decisive two-treatment chrome palette, restore light-theme
  elevation depth, and make code syntax theme-aware while keeping dark
  chrome at its shipped look (#14714, #14718, #14722).
- Redesign the activity-panel task detail and split its meta into stats
  and ref-row groups (#14675, #14686).
- Apply an anti-pattern design pass: donut arc patterns for grayscale
  legibility, drop the `ToolCallCard` side-stripe state border, replace
  the `SavingsCard` hero metric with a sentence lede, and rework the
  `ProjectSummary` stat row (#14599, #14600, #14601, #14602).
- Tool-result blocks now sit on the bordered card instead of a second
  code-background slab (#14721).
- Bundle JetBrains Mono Variable and drop Roboto from the sans stack;
  bump Tailwind packages (#14597, #14695).
- Route daemon SQLite work through the DB executor (#14706).
- Run Gemini/Qwen model-discovery trust seeding off the event loop while
  preserving unsupported-CLI no-op behavior, and scope ACP
  model-discovery trust (#14568, #14671).
- Document automated expansion leaf categories as `code`, `config`,
  `docs`, `planning`, `refactor`, `research`, and `test`; reject generated
  `manual` leaves so they move to direct/manual task creation when human
  gates are required, aligning `stage_manifest.py` and the
  `expansion-agent-selection/SKILL.md` guidance with build validation
  (#14607, #14671).
- Replace raw dashboard metric chart-series indexes with named series
  mapping and normalize heading levels before rendering (#14671).

### Fixed

- Voice/PTT reliability: coordinate warmup dependencies, quiet duplicate
  warmup prepares, clear stuck PTT transcription state, fix the PTT record
  status UI, and tighten mic-mode label spacing (#14609, #14672, #14702,
  #14711, #14715).
- Keep live tmux sessions active and persist fresh chat and terminal
  attachment restore (#14701, #14713).
- Wait for service stop before restart (#14710).
- Harden embedding install and package smoke, validate the UI dev web dir
  and embedding dimension, and re-export the embedding install prompt
  (#14676, #14685, #14692).
- Responsive chrome: compact mobile chat and status-bar controls, collapse
  the narrow project selector, compact chat chrome at minimum width, align
  narrow chat controls, and tune the hamburger button (#14688, #14689,
  #14690, #14703, #14707, #14712).
- Accessibility and token hygiene: deutan-safe `ActivityRowStatusDot` with
  shape+lightness redundancy, convert the `RulesTab` card body to a
  keyboard-activatable `<button>`, add aria-labels to icon-only buttons,
  share `inputFocusCls` across input chrome, bump touch targets to 44px
  under `pointer:coarse`, and replace undefined-token red fallbacks,
  `bg-black/N` scrims, and `border-gray-300` with `--color-error`,
  `--surface-scrim`, and `--border` tokens (#14586, #14587, #14588,
  #14589, #14592, #14593, #14595, #14596).
- Show session digest summaries and refresh the active rule selection
  live (#14606, #14608).
- Surface selected-session metadata refresh failures in the Sessions tab
  and clear stale detail state when a selected session can no longer be
  loaded; bound voice warmup throttling cache growth by pruning expired
  entries before reuse (#14671).
- Replace a lazy `type: ignore` with `typing.cast` in `executor.py` and
  fix related markdown lint (#12746).
- Cover code-index bounded DB execution with tests (#14669).
- Regenerate transcript visual snapshots for the `tool-code-surface`
  change (#14725).
- Restore focused CI regressions (#14720).
- Apply broad CodeRabbit and follow-up review hardening across the web app
  and daemon (#14671, #14674, #14684, #14687, #14691, #14693, #14694,
  #14696, #14697, #14698, #14700, #14704, #14705, #14708, #14709, #14716,
  #14717, #14719).

### Release

- Bump the package version to `0.4.4` and add its changelog metadata
  (#14584, #14671).

## [0.4.3]

A patch release focused on build-profile delivery, build isolation controls,
voice/chat reliability, workflow UI polish, and release hardening since
`0.4.2`.

### Added

- Add editable stage and build-profile registries under Workflows, with
  DB-backed `gobby profiles`, `gobby stages`, `gobby-profiles`, `/api/profiles`,
  and `/api/stages` surfaces. `gobby build` now resolves the `default`,
  `autopilot`, `fix`, `fix-merge`, and `submit` bundled profiles before
  creating new manifests (#14140).
- Add cross-repo submit delivery support, including build-profile delivery repo
  configuration, delivery state storage, task delivery MCP tools, merge
  orchestrator handoff wiring, and docs for submit-profile operation (#14545).
- Add explicit build isolation controls across CLI, task CRUD, MCP, and HTTP
  build/task surfaces so callers can choose the intended isolation behavior
  instead of relying on implicit defaults (#14566, #14570).
- Move voice controls into the chat toolbar while preserving voice capture
  state, settings coverage, and chat input layout behavior (#14539).

### Changed

- Split the build service and stage-state storage managers into focused modules,
  reducing large-file pressure while keeping lifecycle, target-branch,
  validation, project-control, and stage-state behavior covered by tests
  (#14498, #14518).
- Remove stale workflow-template install endpoints and clean up the Workflows UI
  around reports, rules, stages, and profiles (#14541).
- Polish activity filters, session reference inputs, chat/status-bar sizing,
  workflow header buttons, icon-button accessibility labels, and unify the
  FilesTab/FilesPage toolbar buttons and tree padding, with `jsx-a11y` linting
  enabled for the web app (#14308, #14521, #14522, #14526, #14573, #14575,
  #14577, #14580).
- Remove Python suppression comments and clean actionable TODO debt across LLM,
  memory, chat, provider-model, and test surfaces (#14544, #14567).

### Fixed

- Add a session-activation reconciliation backstop and keep auto-compact
  sessions live through hook/session-end flows (#14475, #14525, #14542).
- Propagate voice project context, scope voice model warmup targets correctly,
  and harden voice/STT availability tests (#14524, #14527, #14577).
- Prevent duplicate web chat streams, keep the Watching Transcript panel
  pinned during live updates, and stabilize web chat events and scrolling
  (#14523, #14528, #14579).
- Resolve reports pytest failures and fold in follow-up CodeRabbit cleanup for
  build, delivery, profile, stage, memory, SQL, websocket, and workflow paths
  (#14540, #14542, #14546, #14571, #14572, #14574).
- Fix an unbound-WS broadcast bug, drop stale isolation messages, and restore
  `caplog` propagation in CI test runs (#14581).
- Stabilize the voice status bar layout in `ChatPage` and `VoiceStatusBar`
  (#14583).

### Security

- Bump `authlib` to 1.7.2 to address GHSA-r95x-qfjj-fjj2 (#14576).

### Documentation

- Document explicit build-isolation surfaces across CLI, dispatch, HTTP, MCP,
  orchestration, spec-writing, task-expansion, and task guides (#14570).
- Mandate `isolation=none` for plan-adversary spawn behavior and drop stale
  build-profile names from project guidance (#14538, #14565).
- Advance the Neo4j-to-FalkorDB swap plan through adversarial review rounds,
  coverage updates, and an appended M1 task manifest (#12746, #14564).

### Release

- Bump the package and `src/gobby/__init__.py` version to 0.4.3 and regenerate
  the workspace lockfile entry (#14519).

## [0.4.2]

A patch release focused on packaging correctness for installed wheels, custom
embedding endpoints, and cleanup of early 0.4.x install rough edges.

### Added

- Add `gobby install --embedding-url`, `--embedding-model`, and
  `--embedding-dim` support for custom OpenAI-compatible embedding endpoints,
  including interactive install prompts and automatic dimension probing (#9,
  #14514).

### Fixed

- Ship the built web UI inside published wheels and serve installed-wheel UI
  traffic from the daemon port at `http://localhost:60887/`, while keeping
  `:60889` documented as the frontend development server port (#10, #14512,
  #14515).
- Verify built wheels contain `gobby/ui/web/dist/index.html` and include the
  custom PEP 517 build backend in sdists so wheel-from-sdist builds cannot
  silently lose the production UI (#10, #14515).
- Honor explicit custom embedding URLs even when no local LM Studio or Ollama
  service is detected, infer Ollama-compatible endpoints on `:11434`, and skip
  bundled local setup when users provide their own endpoint or model (#9,
  #14515).
- Rename the global MCP server config from `~/.gobby/.mcp.json` to
  `~/.gobby/mcp-servers.json` with idempotent migration, avoiding collisions
  with Claude Code's project `.mcp.json` schema (#11, #14513).
- Keep main pytest jobs from pulling the heavy voice extra path while preserving
  dedicated voice validation coverage (#14511).

### Release

- Bump the package and `src/gobby/__init__.py` version to 0.4.2 and regenerate
  the workspace lockfile entry (#14510).

## [0.4.1]

A patch release on top of `0.4.0` focused on daemon stability, runner
decomposition, and a transitive postcss security bump.

### Added

- Add idle parking for build system crons so the dispatch heartbeat stops
  waking the daemon when there is no automatable work to do (#14499).

### Changed

- Decompose runner initialization into focused helpers to keep `runner.py`
  under the source-file budget and untangle startup ordering, with follow-up
  review findings folded in (#14500, #14503).
- Update the package description in `pyproject.toml` with the YC-positioned
  "babysitting" tagline that replaces the prior control-plane wording
  (#14495).

### Fixed

- Bound daemon SQLite execution so long-running queries can no longer pin
  the connection pool and stall hook ingest (#14496).
- Address proxy and storage review findings carried over from the 0.4.0
  release hardening pass (#14497).
- Isolate async test helpers so per-test event loops no longer leak fixtures
  into neighboring suites (#14502).
- Restore the `min-h-[36px]` Tailwind class on the ChatInput textarea
  alongside the `var(--control-row-height)` inline style from #14490 so the
  phase 1 sizing contract test stays green (#14505).

### Security

- Bump the transitive postcss dependency (via vite) from 8.5.6 to 8.5.14 to
  clear dependabot alert GHSA-qx2v-qp2m-jg93 / CVE-2026-41305 (#14501).

### Documentation

- Refresh the commit and task count metrics in README so the public
  numbers match the current repo state.

### Release

- Bump the package and `src/gobby/__init__.py` version to 0.4.1 and
  regenerate the workspace lockfile entry (#14494).

## [0.4.0]

This section summarizes the non-merge changes since `v0.3.8`.

### Breaking Changes

- The knowledge graph backend moved from Neo4j to FalkorDB. FalkorDB is
  Docker-only in 0.4.0; a native local-install path is planned for a follow-up
  release.
- `gobby install --neo4j-password <value>` and `gobby uninstall --neo4j` were
  removed in `0.4.0` as part of the backend move. Passing either flag now
  hard-fails with the migration message instead of acting as a compatibility
  alias.
- Existing Neo4j Docker services must be stopped manually because the removed
  `gobby uninstall --neo4j` flag no longer performs service actions:
  `docker compose -f ~/.gobby/services/docker-compose.yml --profile neo4j down -v`.
  The explicit `-f` path is required when running from outside the services
  directory.
- Use `gobby install [--falkordb-password <pw>]` for the normal install path,
  `gobby install --falkordb` for service-only setup, and
  `gobby uninstall --falkordb` when removing the graph service.
- Neo4j graph data is not migrated to FalkorDB. Rebuild memory graph data with
  the `gobby-memory` `rebuild_knowledge_graph` MCP tool and rebuild code graph
  data with `gcode index <project>` after installing FalkorDB.
- Upgrade the Rust `gobby-cli` crate to the managed `gcode 0.8.4+` floor at
  the same time as `gobby 0.4.0+`. Mismatched versions can
  degrade graph features to "graph unavailable" because old daemons still write
  Neo4j-era config keys.
- The legacy aliases are intentionally absent because accepting both old and new
  flags would obscure the backend cutover and leave users with two visible
  command surfaces for one running service. See the FalkorDB migration notes
  below for the service-level upgrade context.

### FalkorDB Migration Notes

- The knowledge graph backend changed from Neo4j to FalkorDB in `0.4.0`; graph
  features now read `databases.falkordb.requirepass` and the FalkorDB connection
  settings instead of the retired Neo4j configuration surface.
- Existing Neo4j service installs should be replaced through the FalkorDB
  installer commands listed in the upgrade notes above. The removed Neo4j flags
  fail fast so operators see the migration path before any service action runs.

### Cross-Repo Merge Order

1. Land `gobby:falkordb-migration` first after Phase 1-6 and Phase 8.1-8.2 are
   complete, then cut and publish `gobby 0.4.0-rc1`.
2. Validate `gobby-cli:falkordb-migration` against `gobby 0.4.0-rc1`, then cut
   a matching managed `gcode` release.
3. Run the joint matrix below against one live Docker FalkorDB instance before
   either branch merges to `main`.
4. Bump both repos from `-rc1` to final versions in coordinated PRs that land in
   the same release window, so users do not pull only one side of the backend
   cutover.

### FalkorDB Verification Matrix

Every row below is a release gate. It must pass before final release and before
either branch merges to `main`. Documenting the matrix is not pass evidence: the
release validation run must record the date/time, Python and Rust commit SHAs,
RC versions, isolated `GOBBY_HOME` or fixture path, exact commands, exit
statuses, and the relevant Docker output, logs, DB query result, or screenshot
for each row. If any row fails or cannot run because Docker/cross-repo access is
unavailable, fix the blocker and re-run the full matrix.

| # | Check | Pass criterion |
| --- | --- | --- |
| 1 | `gobby install` from clean `~/.gobby` | Exits 0; FalkorDB profile is healthy in `docker compose -f ~/.gobby/services/docker-compose.yml ps`; browser loads at `http://localhost:13000`; `gobby status` reports FalkorDB healthy. |
| 2 | `gobby install --falkordb` from clean `~/.gobby` | Exits 0; only the FalkorDB service starts; CLI hooks, git, embedding, and voice setup do not run. |
| 3 | Deprecated flags: `gobby install --neo4j-password foo` and `gobby uninstall --neo4j` | Both hard-fail with the migration message. |
| 4 | `GOBBY_TEST_PROTECT=1 uv run pytest tests/memory/ tests/cli/ tests/code_index/ tests/config/ tests/utils/ tests/servers/routes/ tests/mcp_proxy/ tests/test_runner_lifecycle.py tests/test_runner_shutdown.py --cov=gobby --cov-fail-under=80 --cov-report=term-missing` | Exits 0. |
| 5 | `uv run mypy src/gobby/memory/ src/gobby/code_index/ src/gobby/cli/installers/` | Exits 0. |
| 6 | `uv run ruff check src/` | Exits 0. |
| 7 | `cd web && npm run type-check && npm run test && npm run build` | All commands exit 0. |
| 8 | `gobby setup` end-to-end from clean state | Wizard completes; FalkorDB installs via Docker; `setup_state.json` contains `falkordb_*` fields. |
| 9 | `gobby setup` end-to-end with `[p]` custom password | Wizard accepts and persists the password; `docker compose -f ~/.gobby/services/docker-compose.yml exec -T falkordb redis-cli -a <pw> PING` returns `PONG`. |
| 10 | `gobby setup` migration with pre-existing `neo4j_*` state | Wizard rewrites state to `falkordb_*` without crashing. |
| 11 | `cargo test -p gobby-code && cargo build --release -p gobby-code` | Exits 0. |
| 12 | `gcode index .`, then `gcode callers <known_function>` against a fixture project | Expected callers match the saved fixture diff. |
| 13 | `gcode blast-radius <known_function>` | Expected transitive callers are returned. |
| 14 | `gcode search "<query>"` with graph boost enabled | Ranked results include the expected graph-boosted entries. |
| 15 | Browser memory page | Page loads; 3D graph renders; dashboard shows a "FalkorDB connected" pill. |
| 16 | Daemon restart with stale `databases.neo4j.*` keys in `config_store` | Startup logs the migration warning and deletes the stale keys. |
| 17 | Pre-seed `databases.falkordb.rrf_k=80` and `graph_min_score=0.7`, then run `gobby uninstall --falkordb` from outside the services directory | Bootstrap `falkordb_password`, connection/auth keys, and `secrets.name = 'requirepass'` are removed; tunables remain; FalkorDB container is stopped. |
| 18 | Seed the old Neo4j-era compose file, start the old `neo4j` profile, then run `gobby install` from outside the services directory | Compose refreshes to the FalkorDB template; old Neo4j container is stopped; no orphans remain; FalkorDB starts and `redis-cli -a <pw> PING` returns `PONG`. |
| 19 | Set `databases.falkordb.requirepass` through `/api/config/values`, `gobby-config set_config`, and `gobby-config set_config_batch`; read through HTTP and MCP surfaces | All reads mask `requirepass` as `********`; plaintext tunables round-trip; raw DB stores `$secret:requirepass` in `config_store` with encrypted secret material. |
| 20 | Residual Neo4j sweep: `rg -l 'neo4j\|Neo4j\|NEO4J' src/gobby/ web/src/ tests/` and the matching `crates/` sweep in `gobby-cli` | Only intentional migration, deprecated-flag, changelog, and test-fixture references remain. |
| 21 | Step-6 failure path: make `~/.gobby/bootstrap.yaml` read-only after staging install, then run `gobby install --falkordb` | Installer returns `success: False`, names `gobby uninstall --falkordb` as cleanup, and includes `compose_running: True`. |
| 22 | Password update and restart via `/api/config/values` and `gobby-config set_config` | New password fails before restart, succeeds after `gobby restart`, and both write responses include `requires_restart: true` plus a hint. |
| 23 | Password charset validator across CLI, setup wizard, HTTP config, and MCP config ingress | Accepted punctuation password persists and works with `redis-cli`; empty, whitespace, tab, control, and non-ASCII passwords are rejected and do not persist. |

### Added

- Add Factory Droid as a first-class CLI source across hooks, sessions, storage,
  web chat, and spawned-agent flows (#12285).
- Add the Droid hook adapter, installer, shared hook contract, and
  `SessionSource.DROID` enum so Droid hook events use the same lifecycle,
  memory, task, and workflow paths as Claude, Gemini, Qwen, and Codex (#12285).
- Add Droid transcript parsing with adjacent `.settings.json` sidecar token
  accounting, plus Droid web-chat and terminal agent spawning through
  `droid exec --input-format stream-json` (#12285).
- Normalize Droid MCP tool names that arrive in triple-underscore form, such as
  `gobby___list_mcp_servers`, into Gobby's canonical MCP server/tool fields
  (#12285).
- Add the upstream `ghook --cli=droid` route in
  [GobbyAI/gobby-cli#5](https://github.com/GobbyAI/gobby-cli/pull/5), including
  Droid diagnose support and `source="droid"` forwarding to the unified Gobby
  hook endpoint (#12285).
- Add the build automation stack: `gobby build`, HTTP and MCP entry points,
  build profiles, subtree cascade state, task-scoped controls, isolated
  integration workspaces, branch cleanup, retry recovery, and dispatch
  diagnostics (#12801, #12802, #12803, #12804, #12805, #12806, #12807, #12808,
  #14153, #14291, #14305).
- Add stage-native lifecycle dispatch with task artifacts, dispatch mutexes,
  lifecycle event storage, lifecycle manifests, PR and merge delivery artifacts,
  category-based development review routing, and explicit stage completion
  flows (#12781, #12782, #12783, #12784, #12785, #13850, #13852, #13853,
  #13854, #14248, #14312).
- Add configurable task expansion depth with a three-level default, five-level
  hard ceiling, expansion QA coverage manifests, and task coverage inventory
  checks (#13212, #13224, #13242, #13249, #13268, #13276).
- Add first-class skill loading rules, on-demand skill retrieval, brevity
  injection, verification and review skill patterns, the build and tech-writer
  skills, writing-skill authoring guidance, and hidden internal methodology
  skills (#12058, #12063, #12093, #12708, #13399, #13938, #14148, #14207,
  #14213, #14340).
- Add SkillsMP and skill-hub improvements, including authenticated hub search,
  GitHub-backed skill installs, hub auth status handling, and compact MCP skill
  discovery output (#12053, #12062, #12068, #12278, #14299).
- Add Linear integration improvements, including active forward sync, guided
  setup, project-scoped task registration, Gobby-ref reporting, and transient
  API failure tolerance (#14268, #14277, #14278, #14279, #14281, #14465).
- Add session and token observability: per-event token tracking, session persona
  switching, local model flags, local chips on sessions and agent cards, model
  breakdown views, token timelines, and context usage polish (#12000, #12020,
  #12964, #12965, #12966).
- Add memory and code graph maintenance tools, including memory graph clearing,
  asynchronous traceable knowledge-graph rebuilds, a nightly stale-memory
  auditor, embedding health reporting, and code-index refreshes (#12016,
  #12014, #14302).
- Add GitHub issue triage automation, PR delivery state tracking, branch
  protection probes, and a GitHub native binary updater (#13923, #13927,
  #14161).
- Add web UI capabilities across chat, sessions, tasks, workflows, cron, and
  projects: responsive project files, recent cron runs, session and task
  filters, attached-mode chat UX, compact 320px layouts, shared segmented
  controls, chat panel compression, and light-mode branding (#12095, #12097,
  #12098, #13320, #13321, #13322, #14316, #14317, #14326, #14344, #14359,
  #14407, #14418, #14426, #14428, #14435, #14438).

### Changed

- Move hook handling to the Claude hooks v2 parity model and normalized
  lifecycle events, with Codex MCP hook synthesis, shared session-ref
  resolution, and stricter progressive-discovery enforcement across adapters
  (#11980, #12018, #12019, #12026, #12028, #12114, #12764, #14447).
- Replace legacy task status semantics with stage-native task lifecycle state,
  stage snapshots, lifecycle boards, stage filters, and review verdict flows
  (#12796, #12798, #12918, #13175, #13195, #13291, #13292, #13849, #13859,
  #13895).
- Consolidate session management and adapter plumbing, including the
  `SessionManager`/`LocalSessionManager` merge, ACP base client extraction,
  Codex item normalization, Gemini/Qwen ACP shared paths, and deterministic
  synthetic tool-use IDs (#12092, #12102, #12103, #14158, #14235, #14236).
- Rework agent and spawned-terminal lifecycle handling around daemon-owned
  registration, tmux metadata, wake notifications, cancellation cleanup,
  restart preservation, auth environment handling, and terminal prompt
  detection (#12731, #12754, #12907, #12909, #14301, #14322, #14352, #14444).
- Flatten SQLite migrations to the 219 baseline, split storage and task
  manager modules, and harden migration transaction handling (#12084, #12646,
  #14164).
- Migrate large web surfaces toward Tailwind, shared tokens, canonical type and
  color scales, accessible dialog semantics, visible focus rings, and container
  queries (#13673, #13674, #13899, #13929, #13949, #13950, #13951, #13958,
  #14132).
- Decompose large source files across chat, workflows, agents, memory, tasks,
  storage, code index, hooks, installers, worktrees, and tests to keep module
  boundaries smaller and easier to maintain (#12087, #12096, #12126, #12213,
  #12251, #12252, #12253, #12255, #12256, #12257, #12258, #12261, #12263,
  #12265, #12286, #14139, #14144, #14165, #14166, #14167, #14175).
- Refresh CLI install behavior for Codex, Claude, Gemini, Qwen, Droid, ghook,
  and gcode, including CLI trust seeding and policy file
  installation (#12264, #14147, #14298).

### Fixed

- Harden daemon shutdown, restart, and cleanup behavior for session
  registration, MCP cleanup, streamable HTTP sessions, child workflow cleanup,
  tmux pane expiry, terminal session expiry, and stale live-session removal
  (#12031, #12035, #12036, #12067, #12127, #12614, #12637, #12649, #12717,
  #12719, #14404, #14467).
- Fix MCP proxy and session-ref edge cases, including nested refs, unresolved
  inner MCP refs, call_tool session context separation, Codex envelope
  unwrapping, variable tool refs, stdio project headers, compact discovery
  output, and targeted install embedding skips (#12032, #12034, #12650,
  #12733, #12773, #13058, #13880, #14306, #14468).
- Stabilize build, dispatch, and worktree automation around agent spawn
  heartbeats, readiness gates, branch reuse, docs index conflict resolution,
  child-stage hydration, merge recovery, stale branch cleanup, and successful
  worktree cleanup (#14138, #14143, #14217, #14305, #14332, #14341, #14366,
  #14408, #14411, #14413, #14420, #14423, #14434).
- Repair task lifecycle gates and review flows for task creation, close/reopen,
  claimed work, delegated child claims, lifecycle-only updates, holistic QA,
  docs review, stage completion, and validator feedback (#12033, #12038,
  #12745, #12770, #13048, #13897, #13990, #14244, #14265, #14431, #14462).
- Fix provider-specific runtime issues across Codex, Claude, Gemini, Qwen,
  Droid, and ACP children, including Claude statusline migration, Codex root
  cwd hook lookup, Gemini model discovery, ACP phantom sessions, local Qwen
  warmup, and spawned-agent MCP startup (#12017, #12132, #12655, #14249,
  #14339, #14345).
- Fix memory, search, embedding, and knowledge-graph correctness issues,
  including Neo4j identity cutover, embedding dimension mismatches, provider
  state reads, Qdrant startup status, invalid MCP tracking variables, and
  stale-graph requeueing (#11812, #11813, #11814, #11817, #11985, #11993,
  #11998, #14290).
- Fix web chat, activity panel, sessions, tasks, and workflow UI regressions:
  chat restore, task restore, attached mode, filters, compact controls,
  transcript refresh, session sorting, task grouping, long tool output, and
  panel toggles (#12013, #12051, #12094, #12960, #14240, #14311, #14333,
  #14335, #14337, #14338, #14419, #14425, #14439, #14440).
- Fix security and dependency issues, including vulnerable dependency updates,
  pip-audit findings, a Bandit `nosec` warning, and Claude OAuth environment
  forwarding from spawned agents (#14304, #14437, #14443).

### Removed

- Remove legacy hook dispatcher fallback code, Python statusline handling,
  Codex preflight paths, injected-skills compatibility surfaces, the
  front-half conductor surface, and retired task status flows (#11842, #12055,
  #13905, #13939, #13941).
- Remove retired terminal page surfaces and stale terminal chat plumbing after
  terminal agent behavior moved into the unified chat and agent lifecycle paths
  (#11988).
- Remove VoxCPM and Kokoro TTS providers and related stale voice configuration
  after the voice surface was simplified (#12131, #12137).
- Remove stale docs, obsolete plans, and old agent workflow definitions
  (#12814, #12815).

### Documentation

- Refresh the guide set for agents, CLI commands, code index, communications,
  configuration, dispatch, hooks, HTTP endpoints, integrations, MCP tools,
  memory, orchestration, pipelines, rules, sandboxing, search, sessions,
  skills, testing, variables, voice, webhooks, workflows, worktrees, and the
  guide index (#14183, #14185, #14342, #14354, #14355, #14356, #14357, #14358,
  #14370, #14371, #14373, #14374, #14375, #14376, #14377, #14378, #14379,
  #14380, #14381, #14382, #14383, #14384, #14385, #14386, #14387, #14388,
  #14389, #14390, #14391, #14392, #14393, #14394, #14395, #14396, #14397,
  #14398, #14399, #14400).
- Add guides for admin operations, canvas artifacts, cron scheduling,
  observability, plans and plan mode, prompts, providers and models,
  test-quality auditing, web UI behavior, GitHub issue triage, and uncovered
  feature areas (#14449).
- Document build automation diagnostics, build e2e validation, lifecycle
  dispatch, task expansion, PostgreSQL migration planning, Neo4j cleanup,
  brand standards, planning v3, and markdown monolith exemptions (#11981,
  #11984, #12716, #13172, #13870, #13926, #13984, #14405, #14409, #14410,
  #14414, #14415).
- Update repository and agent guidance to require isolated pytest daemon state,
  clarify refactor-task requirements, and standardize project descriptions
  across instruction files.

### Tooling and Tests

- Expand focused backend, frontend, e2e, ACP, lifecycle, stage, plan parser,
  worktree, build, transcript, and visual-regression coverage across the
  release range.
- Split monolithic test suites for chat, hooks, HTTP, Gemini, Codex, runner,
  spawn-agent MCP, storage, tasks, worktrees, and workflow surfaces.
- Add a test-quality audit gate and reduce heavy-mock and mock-quality findings
  across the existing test suite (#14258, #14284, #14287, #14288, #14292,
  #14293, #14296).
- Repair strict mypy, Ruff, frontend lint, pytest collection, and pre-push
  drift failures uncovered during the release hardening pass (#12006, #12618,
  #14159, #14436).

### Notice

- The legacy `gobby agents spawn` CLI command remains scheduled for removal in
  #12615. Use the `spawn_agent` MCP tool and agent workflow APIs for new
  automation.

## [0.3.8]

### Features

#### Conductor pipeline

- Add the front-half conductor pipeline so autonomous runs share the same ingest/dispatch path (#11975)
- Emit synthetic `AFTER_TOOL` events for MCP discovery and schema tools so rule matchers see them like any other tool call

#### Unified communications framework

- Implement the core unified communications framework and database schema for multi-channel message routing

#### Daemon-owned sandboxing

- Move sandbox policy to daemon-owned runtimes so every CLI launch goes through one policy path (#11868)
- Sandbox web chat and terminal runtimes (#11860)
- Configure CLI sandbox defaults and then disable them until opt-in lands (#11860)
- Add shared ghook and native binary resolution for sandboxed launches (#11860)
- Stop daemon-owned Gemini/Qwen ACP from inheriting Seatbelt launch flags (#11924)
- Add the sandbox compatibility harness and format it (#11866)

#### ghook installer and schema mirroring

- Add ghook public installer validation (#11935)
- Mirror ghook schemas into the repo so installers can verify against a pinned source (#11875)

#### Agent reasoning controls

- Add reasoning controls to spawned agents (#11960)
- Send Codex effort via `turn/start` so reasoning intensity survives the handoff (#11963)

#### Voice

- Add pluggable TTS providers and the VoxCPM provider (#11845)
- Make VoxCPM the default voice provider (#11847)
- Refine VoxCPM device fallback messaging (#11848)
- Strengthen VoxCPM reference guidance (#11855)

#### Web chat polish

- Wire web chat act/auto approvals through the permission gate (#11816)
- Restore provider act-mode approval gating (#11824)
- Render protocol tags as collapsible tool calls in web chat (#11839)
- Render `exec_command` like `bash` in web transcripts (#11818)
- Render protocol events as system messages in web chat (#11857)
- Normalize rendered protocol-only messages (#11919)
- Preserve raw Codex MCP tool outputs so transcripts stay faithful (#11918)
- Strip remaining Codex transcript protocol tags (#11826)
- Bootstrap session titles before the first digest (#11819)
- Align activity dropdown and Codex models (#11961)
- Make the default agent the web chat default (#11841)
- Detach a watched tmux session before chat swap (#11964)
- Keep resumed web chats from expiring immediately (#11861)
- Shrink the activity panel with the viewport (#11840)
- Remove nested scroll from the activity tasks tab (#11864)
- Remove activity tasks pagination (#11911)
- Finish transcript and session control polish (#11932)
- Remove the activity panel effect lint issue (#11932)

#### Tasks, plans, and config

- Per-phase LLM compile for multi-phase plan expansion (#11863)
- Accept em-dash/en-dash/hyphen in phase headings (#11856)
- Add the `delete_config` config tool (#11950)
- Enforce lifecycle-only task updates (#11917)
- Scope reopen-task blocking to claimed work (#11920)
- Relax out-of-repo task close gates (#11949)
- Clear close-task validation gates (#11947)

### Fixes

#### Sessions, tmux, and hooks

- Stabilize session and MCP regression tests (#11974)
- Normalize hook envelopes at ingress so every provider lands in the same shape (#11913)
- Dedupe session-start session id injection (#11941)
- Cover Qwen session-start dedupe (#11943)
- Suppress websocket disconnect noise in tmux list handling (#11940)
- Tighten chat session ownership and shutdown (#11939)
- Restore swapped tmux attach actions in chat (#11915)
- Drop stale paused tmux sessions from the activity panel (#11844)
- Dispatcher honors bootstrap `bind_host` (#11853)
- Inline `parse_tmux_socket_path` and drop the `gobby.*` import so hooks stay dependency-light (#11854)

#### MCP proxy and tools

- Flatten MCP tool proxy failures so errors surface with the real reason (#11928)
- Flatten redundant MCP success wrappers in tool results (#11820)
- Normalize redundant internal MCP success wrappers (#11922)
- Self-heal tool embedding dimension drift (#11944)
- Repair nightly memory cleanup cron session bootstrap and MCP schema discovery (#11959)
- Make HTTP MCP shutdown cooperative (#11955)

#### Codex and CLI versions

- Correct managed CLI version reporting (#11956)
- Restore `ruff format` and fix Codex `TomlValue` `None` (#11957)
- Parse Codex config TOML (#11872)

#### Conductor, webhooks, and embeddings

- Add aiohttp for the webhook executor (#11971)
- Avoid mypy `no-redef` in the former embedded TTS provider (#11973)
- Avoid mypy `no-redef` in the embedded TTS provider's Torch import (#11972)
- Report the configured embeddings provider in status (#11810)
- Use the uv binary for voice dependency auto-install (#11962)

#### Security and lint

#### Workflow and agent definition validation

- Tighten agent definition validation for `model`, `reasoning_effort`,
  `reasoning_required`, `fallback_agent`, `api_base`, and `api_token`
- Stop coercing loosely-typed YAML values for those fields; values must now be
  valid strings or booleans at parse time
- Migration tip: quote numeric/string-like values and convert boolean-like
  strings such as `"false"` to explicit YAML booleans such as `false`

- Remove the insecure inbox jitter RNG (#11967)
- Lazily export package symbols so import-time side effects stay bounded (#11965)
- Resolve strict mypy errors (#11969)
- Satisfy the app hook dependency lint (#11823)
- Separate gate blocks from tool failure recovery (#11821)

#### CodeRabbit triage

- Address validated CodeRabbit findings (#11945)
- Implement validated CodeRabbit findings batch (#11947)
- Implement validated CodeRabbit fixes (#11953)
- Address CodeRabbit follow-ups (#11937)

### Refactors

- Switch skill scanning to clawcare (#11968)
- Normalize bundled MCP server storage (#11942)
- Remove dead Gemini preflight session code (#11927)
- Rename the conflicting integrations test folder (#11921)
- Move design documents to the completed directory
- Apply black formatting and add explicit type casting to project route responses
- Format CLI options, clean up dependencies, and update version testing logic

### Documentation

- Add the claude-hooks-v2 parity plan (#11946)
- Add the sandbox-tolerant hooks plan and rev1 (#11846, #11851)
- Apply Rust review findings to rev1 (#11912)
- Restructure rev1 phases into `### N.N` subheadings (#11859)
- Note separator tolerance for phase headings in the plan skill (#11858)
- Update the migration flattening 0.4.0 launch plan (#11952)

### Tooling, tests, and packaging

- Use mypy incremental in `pre-push-test`
- Ruff format chat session
- Remediate vulnerable transitive deps (#11966)
- Bump `protobufjs` to 7.5.5 (GHSA-xq3m-2v4x-88gg) (#11958)
- Bump `python-multipart` to >=0.0.26 (CVE-2026-24486) (#11822)
- Make `cisco-ai-skill-scanner` gracefully optional (#11825)
- Include `install/qwen/` in package data (#11843)
- Add the `chrome-devtools` default MCP template (#11936)
- Clear validation warnings (#11969)
- Hard delete active expander surfaces (#11954)
- Remove stale litellm and google tracing references (#11970)
- Remove stale `elevenlabs_api_key` refs (#11951)
- Remove the legacy model selector from settings modal (#11823)
- Update the stale provider picker spec (#11841)

## [0.3.7]

### Features

#### First-class Qwen provider

Qwen joins Claude, Gemini, and Codex as a fully supported CLI under the unified adapter layer — installer, hook adapter, workflow rule parity, and QWEN.md project documentation all ship together.

- Add first-class Qwen provider support (#11781)
- Resolve Qwen install lint issues (#11781)
- Add QWEN.md project documentation and development guide
- Align Codex workflow rule parity so Qwen, Codex, Claude, and Gemini all hit the same gates (#11744)

#### Hook normalization v2

The hook event pipeline has been squash-merged onto a single normalized shape. Provider-specific `before_agent` / `after_agent` / `stop` transports now land in semantic workflow events (`turn_start`, `turn_end`) with identical fields across Claude, Gemini, Codex, and Qwen.

- Squash merge hook normalization v2 into the release line (#11776)
- Squash merge memory scoring update that rides on the normalized pipeline (#11775)
- Clarify hook ownership plan and session labels (#11750)

#### Impeccable skill and steering commands

- Vendor the Impeccable design skill in the shared skill set so it ships with every install (#11790)
- Vendor 17 Impeccable steering commands as references (#11792)
- Co-locate the Impeccable upgrade script alongside the vendored assets (#11793)

#### Web chat controls and tmux handoff

- Split web chat model controls into provider + model pickers for faster switching (#11795)
- Split swapped tmux watch/attach/resume into discrete actions so observed sessions can be picked up cleanly (#11798)
- Compact task list with letter codes and a session column (#11738)

### Fixes

#### Web chat

- Restore chat swap and activity panel behavior after session handoff (#11741)
- Preserve session identity when resuming a web chat (#11761)
- Restore viewed terminal sessions in web chat (#11739)
- Enable Claude reasoning in web chat (#11797)
- Stabilize web chat session state across rapid transitions (#11771)
- Resolve Drawbridge web chat session regressions (#11747)
- Clear `useChat` hook dependency warnings across web chat callbacks (#11728, #11747, #11782)
- Move mode selector above the chat input and keep chat controls inline on mobile (#11795, #11796)
- Make the Codex logo theme-aware in the web UI (#11785)
- Polish observed session UI, simplify observe bar actions, and tighten context validation (#11768, #11791)

#### Sessions, tmux, and resume

- Resume tmux sessions in place instead of recreating the pane (#11786)
- Track the tmux socket path for session liveness so dead sessions are detected (#11800)
- Preserve provider when resuming a session (#11736)
- Repair transcript recovery and session activity state after reconnect (#11735)
- Let the digest own session title synthesis so resumed sessions get stable titles (#11737)
- Kill child processes cleanly on daemon shutdown (#11778)

#### Tasks, workflows, and memory

- Defer `TasksTab` visible count sync to avoid Kanban churn (#11746)
- Sync KanbanBoard test to the "Needs Review" column label (#11773)
- Use the linked commit when closing tasks (#11742)
- Resolve HTTP task session reference mismatches (#11780)
- Soften the `context7` rule prompt from mandatory to conditional (#11779)
- Resolve mypy type errors in `memories.py` and `session_observe.py` (#11777)

#### Tooling, tests, and packaging

- Silence vitest warnings on Node 25 (#11804)
- Resolve 6 pytest failures from stale mocks and shutdown timing (#11802)
- Silence bandit B310 and `nosec` parse warnings (#11803)
- Fix ruff format drift (#11801)
- Isolate tests from `~/.gobby` so the suite no longer touches real user state (#11740)
- Cover gobby home isolation with a regression test (#11740)
- Cover session UI regressions and command bar selector styling (#11750, #11791)
- Forward ref in the `TasksTab` arborist mock and satisfy resume-handoff lint gates (#11746, #11736)
- Eliminate async webhook test warning (#11735)
- Bump pytest to 9.0.3 and vite to 6.4.2 (#11727)

### Refactors

- Reformat MCP tool name validation and SQL query string concatenation for readability
- Remove dead 0.4.0 cleanup remnants (#11734)

### Documentation

- Add the hook normalization v2 and hook immutability RTK design plans (#11745, #11748)
- Consolidate rust migration planning docs (#11784, #11787)
- Save the ollama embedding compat plan (#11789)
- Prefer `close_task` with `commit_sha` in task-flow docs (#11749)
- Land CodeRabbit triage rounds across the release branch (#11794, #11799, #11743)

## [0.3.6]

### Features

#### Multi-provider web chat

Web chat now routes to Claude (SDK), Gemini (ACP client), and Codex (CLI subprocess) through a unified `ChatSessionProtocol`, with hold-open permission gating, reconnect rebroadcast, and a shared `PendingInteractionManager`.

- Stream JSON parser and session launcher for the Claude CLI path (#11448, #11449)
- `pending_interactions` table plus `PendingInteractionManager` lifecycle (#11451, #11452, #11460)
- Slim `ChatSessionProtocol` and wire provider routing end to end (#11454, #11458, #11464)
- `CLIChatSession` for Claude, `CodexCLIChatSession`, and `GeminiCLIChatSession` on top of a new Gemini ACP client (#11453, #11463, #11461, #11462, #11473)
- Hold-open permission gate at the hook endpoint (#11456)
- Provider availability, switching, and local LLM support (Phase 4) (#11465–#11467, #11475)
- Frontend provider selection, persistence, toolbar picker, and model picker modal with confirmation (#11459, #11513–#11515)
- Daemon-backed model catalog with static fallback and startup model discovery (#11541, #11662)
- Daemon-owned web chat backends and unified session identity (#11654, #11663)
- `session_type` column and Session model field so web chats are first-class (#11435, #11436)
- Watching session semantics and new-chat parking in the Sessions tab (#11516, #11542)
- Session swap and proxy interaction for seamless handoff between web and CLI sessions (#11634)

#### Task lifecycle v2

- Project canonical task state across external interfaces and migrate the web task views onto it (#11674, #11676)
- Canonical task transitions, claimed-session persistence on agent runs, and validation-override escalation (#11672, #11673, #11704)
- Replace the legacy task expansion flow with a transactional, atomically logged pipeline (#11667, #11706, #11707)
- Allow native task tools while a Gobby task is claimed (#11626)
- Block cross-project task claiming (#11561)
- Block `gobby tasks` CLI and redirect to the `gobby-tasks` MCP server (#11648, #11652)

#### Memory system

- `memories_fts` FTS5 virtual table, `MemoryFTS5Searcher`, keyword fallback, and promotion to a parallel search path (#11490, #11491, #11557)
- YAKE keyword extraction for memory search queries (#11558)
- nomic `search_query` / `search_document` prefixes in the embedding layer (#11556, #11578)
- Below-threshold diagnostics in memory search and score provenance (`via`) on results (#11493, #11529)
- `gobby memory invalidate` CLI split into fast clear plus background rebuild with interval progress logging (#11492, #11602, #11630)
- Relevance threshold and word-count gates on memory recall injection (#11487, #11555)
- Raise `min_recall_score` default from 0.35 to 0.6 and suppress empty project-memory blocks (#11533, #11534)

#### Voice

- Replace Kokoro TTS with an embedded voice-cloning provider (#11567)
- Lazy voice model loading with idle eviction, mic gated on warmup, and preloaded voice models (#11573, #11613)
- Settings-driven STT/TTS controls in web voice UI (#11645)

#### Skills, rules, and discovery

- JIT Python skill injection on first `.py` file read and `inject-rust-skill` rule template (#11387, #11401)
- Rust best practices skill, `code-reviewer` rename, and new `pr-review-expert` / `adversarial-reviewer` skills (#11478)
- `block-and-teach-context7` rule for library doc lookup (#11565)
- `dev_mode` override and in-place refresh of bundled rule rows on YAML change (#11393, #11657)
- Unified template sync that always overwrites installed rows (#11396)
- `update_rule` MCP tool on `gobby-workflows` (#11698)
- Cross-CLI `turn_end` workflow trigger and a Codex task enforcement walkthrough skill (#11646, #11696)
- Split `gobby-tasks` MCP server into core + ops (#11385)
- `project_id` parameter on `call_tool` for cross-project operations (#11394)
- Brave Search added as a default MCP server during install (#11544)

#### Startup, CLI, and infrastructure

- Overhauled `gobby start/stop/status` output with step-by-step progress, polled startup tracker, and compact ready summary (#11631)
- Persist discovery state and harden service-managed restart waits (#11720)
- `set_config_batch` for atomic multi-key config updates (#11606)
- Local LLM provider with tier-based fallback integrated into the context injection pipeline (#11552, #11603)

### Refactors

#### Session source identity

`SessionSource` has been collapsed to bare providers (`claude`, `gemini`, `codex`, `web_chat`) and a new `session_type` column now carries the chat-mode distinction that used to be overloaded onto the source.

- Collapse `SessionSource` enum to bare providers (#11437)
- Migrate frontend, agent/skill configs, and test fixtures to bare provider sources (#11438–#11440)

#### Context injection and compression

- Unify context compression across all adapters (#11559)
- Replace startup skill auto-injection with targeted loading (#11560)
- Lean `SessionStart` path — defer instructions to the first `before_agent` (#11535)
- Remove auto-extraction of memories from the digest pipeline and reduce per-turn context injection (#11392, #11532)
- Remove dead post-tool output compression stack (#11695)
- Remove session ref injection on subsequent hooks and canvas skill auto-injection (#11482, #11483, #11486)

#### Cleanup and consolidation

- Consolidate agent spawn command builders (#11468)
- Remove USD cost tracking in favor of token-only metrics (#11564, #11664)
- Remove inline hardcoded model names and `default_model` fallbacks from LLM providers (#11522, #11537)
- Remove Codex web chat implementation, Lobster branding references, and six dead dependencies (#11384, #11434, #11610)
- Consolidate memory `source_type` to a strict `user`/`agent` enum (#11400)
- Collapse session title synthesis path and migrate legacy `session_title` config on load (#11638, #11639)
- Type the task `UNSET` sentinel, web chat session requests, and collapse web chat session setup (#11709–#11711)
- Chat mode badges replaced with session type + agent badges (#11612)
- Move lint/format from pre-commit to pre-push (#11660)

### Fixes

#### Codex hook parity

A long tail of Codex hook fixes brings the Codex adapter to parity with the Claude Code path — routing context to the correct event field, normalizing tool names, honoring `PreToolUse` responses, and avoiding no-op rewrites.

- Route Codex hook context to the correct field per event type and fix `Stop` hook to return exit 2 (#11485, #11545)
- Honor Codex `PreToolUse` hook responses and align rewrites with Codex 0.120.0 (#11690)
- Avoid `uv` no-op rewrites for Codex and normalize write paths for task gating (#11691, #11722)
- Restore Codex tmux title parity, schema unlock parity, and close remaining hook parity gaps (#11670, #11716, #11719)
- Codex `hooks.json` was silently swallowed by the wrong adapter (#11678)
- Strip per-tool approval overrides from Codex config during install (#11601)
- Rewrite the Codex transcript parser for the real envelope format and configure transcript retries (#11611, #11712)
- Map Gemini `replace` tool to canonical `Edit` and normalize Gemini tool names/inputs for consistent rule enforcement (#11679)
- Normalize Gemini `AfterAgent`, handle user-cancel turns, and fix summarizer crash on Gemini JSON transcripts (#11655, #11680)
- Surface Gemini web chat replies and rename Codex chat interrupt to `turn/interrupt` (#11641, #11656)

#### Rule engine and MCP dispatch

- Replace invalid `append_to_set` effect with `set_variable` expression (#11391)
- Dispatch `inject_result` `mcp_call`s inline in the rule engine and inject prompt context in that path (#11481, #11488)
- `partition` / `rpartition` added to the safe evaluator allowlist, fixing `block-and-teach-*` rules that were blocking all file types (#11569)
- Enforce `before_tool` rules on direct MCP calls and remove unsupported workflow rule conditions (#11693, #11694)
- `search_tools` no longer returns `unknown` for internal tool names (#11546)
- Resilient JSON coercion for `call_tool` escaped-quote arguments and stop stripping `session_id` from tool arguments in the proxy (#11518, #11526)
- JSON extraction fallback and retry improvements in `generate_json`, plus handling `ResultMessage` in the SDK query loop (#11495, #11507)
- Clarify `require-task-close` block reason and restore phase hierarchy in plan/expand skills (#11431, #11697)
- Change `inject-python` / `inject-rust-skill` rules from `after_tool` to `before_tool` (#11477)

#### Web chat and frontend

- Route session clicks to the activity panel instead of Observing mode; filter `web_chat` and current session from the Sessions tab (#11510, #11512)
- Render project selector dropdown via portal to escape stacking context (#11511)
- Restore local model selection, provider switching, and activity panel flows in web chat (#11579, #11581, #11625)
- Unify web chat model catalog and Gemini routing; harden provider verification (#11628)
- Replace `window.confirm()` with `useConfirmDialog` in Integrations and Files tabs (#11519)
- WebSocket real-time updates for the `TasksTab`, status filter fix, and Tailwind conversion (#11615, #11622–#11624)
- Attach-file button restored, batch bridge UI fixes, and restricted web chat attach routing (#11549, #11616–#11620, #11637)
- Replace provider icons with developer-icons brand logos (#11562)
- Break `useChat` infinite loop after observing a `web_chat` session and separate stored web chat session ids (#11700, #11713)
- ESLint v10 flat config, ratchet frontend lint, and enable remaining react-hooks canary rules (#11591, #11593)
- Fully qualified LM Studio embedding model identifier and auto-reload embedding model on eviction (#11580, #11592)
- Reset `_agent_context_injected` on daemon restart re-registration; preserve project context across daemon restarts (#11563, #11570)

#### Voice and TTS

- Float32 defaults and MPS conditioning audio dtype for the former embedded TTS provider (#11568)
- Preserve TTS sentence ordering and prevent audio cutoff on conversation ID re-key (#11577, #11605)
- Pass voice readiness through the chat page and reset title counter via `conversationSwitchKey` (#11575, #11609)

#### Tasks, lifecycle, and agents

- Complete task lifecycle v2 Phase 0 stabilization and recover partial claimed-owner migration (#11668, #11672)
- Null task ownership on session delete and restore task detail de-escalation status (#11705, #11714)
- Align lifecycle orchestration with claimed task semantics (#11675)
- Surface silent errors in the tmux title rename pipeline (#11682)
- `transcript_path` no longer destroyed on registration race; re-derive at read time (#11508)
- Use `app.state.server.services.database` instead of the non-existent `hook_manager._db` (#11531)
- Guard `PendingInteractionManager` init against missing DB and fetch available providers from the API instead of hardcoding (#11460, #11498)
- Route Claude to SDK and only Gemini/Codex to the CLI subprocess (#11500)

#### Types, lint, and CI

- Resolve mypy errors across memory, codex, storage, LLM providers, `chat_session`, session hooks, and pre-existing drift (#11496, #11521, #11536, #11547, #11627, #11699)
- Resolve 28 pytest + 1 vitest failures from CI reports and 2026-04-12 pytest drift (#11550, #11701)
- Disable mypy incremental cache to avoid the google namespace crash, then re-enable after removing `google-genai` (#11604, #11607)
- Bump `cryptography` to `>=46.0.7` for CVE-2026-39892
- Batch CodeRabbit review fixes across source, tests, skills, docs, memories, MCP proxy, CLI, and web (#11551, #11635, #11703)

## [0.3.5]

### Features

- **Model registry** — OpenRouter-backed model/cost data replaces LiteLLM for context windows, cost tables, and admin model discovery (#11315–#11318)
- **Codex hooks adapter** — full hooks.json lifecycle event support for Codex CLI (#11336, #11333)
- **Embedding setup wizard** — interactive embedding configuration during `gobby install` (#11324)
- **Embedding cache** — deduplicate identical embedding queries (#11360)
- **is_subagent variable** — rule guards that toggle native task tool access during subagent execution (#11311, #11309)

### Refactors

#### Remove LiteLLM

LiteLLM and llama-cpp-python have been fully removed. Embeddings now use the OpenAI SDK directly against any compatible endpoint (LM Studio, Ollama, etc). Model costs and context windows use the OpenRouter registry.

- Delete dead LiteLLM/Gemini provider code and all litellm fallbacks (#11319)
- Replace litellm embeddings with OpenAI SDK, delete local_embeddings (#11320)
- Remove litellm and llama-cpp-python from dependencies (#11321)
- Consolidate embedding config to single `embeddings.*` namespace (#11331)

#### Remove Dead Code

- Remove dead Python compression + code_index parsing code (#11325, #11326)
- Remove gobby index CLI — gcode fully replaces it (#11376)
- Rename tfidf to keyword search and remove scikit-learn (#11330)
- Drop dead table `session_message_state` and unused columns (#11365)

#### Provider Purge

- Remove all Cursor, Windsurf, Copilot, and Antigravity provider references from source, tests, and docs (#11351, #11352)

### Fixes

- Codex hook output: correct systemMessage/additionalContext fields, suppressOutput handling, session ref injection (#11337–#11341, #11345, #11348)
- Normalize empty repo_path and project_path resolution in MCP dispatcher (#11371, #11372)
- Suppress hooks for internal SDK calls to prevent session registration cascades
- Close httpx AsyncClient instances during daemon shutdown (#11343)
- Mark missing transcripts as processed to prevent re-registration spam
- Fix `_is_gobby_hook` to handle nested Codex hooks.json format (#11377)
- Fix `unregister_session` to clean render state unconditionally (#11377)
- Catch TypeError in subagent start/stop SessionVariableManager calls (#11377)
- Increase e2e process.wait timeout to match graceful shutdown (#11378)
- Resolve mypy type errors across model_registry, model_costs, setting_sources (#11342, #11373)
- Two code review batches — 41 fixes across 34 files (#11364, #11370)
- Apply CodeRabbit review fixes — remove dead CLI, fix bugs, improve consistency (#11376)
- Resolve 16 test failures across 8 root causes (#11377)

### Chores

- Remove claude-agent-sdk upper version pin (#11366)
- Remove hardcoded Ollama defaults from embedding function signatures (#11334)
- Migrate `search.tfidf_weight` config to `search.keyword_weight` (#11332)
- Config migration for embedding config rename (#11323)

## [0.3.4]

### Features

- Bootstrap static system session for pipelines and cron (#11291)
- Add block-reopen-task rule to prevent agents from unclaiming tasks (#11303)

### Refactors

#### Remove Agent Mode System

Agents now always spawn via tmux — the `mode` concept (autonomous, interactive, in_process) has been fully removed across models, interfaces, web UI, YAML templates, and the database.

- Kill AutonomousRunner and simplify spawn dispatch (#11296)
- Remove mode from data models (#11297)
- Remove mode from all interfaces (#11298)
- Remove mode from web UI (#11299)
- Drop mode column from agent_runs table with migration (#11300)
- Remove mode from YAML templates and delete deprecated definitions (#11301)

#### Remove Dead Code

- Remove executor layer — all executor files, ExecutorRegistry, dead AgentRunner methods (#11287)
- Remove in_process spawn mode (#11288)
- Remove streaming code — claude_streaming.py and stream_with_mcp_tools (#11289)
- Remove dead run_fix_attempt and validate_and_fix MCP tools (#11286)
- Remove stale validate_and_fix/run_fix_attempt from stdio tool list (#11290)
- Extract _execute_sdk_query helper for consistent SDK error diagnostics (#11283)

### Fixes

- 12 CodeRabbit findings — markdown formatting, doc accuracy, code robustness (#11285)
- Resolve mypy type errors in neo4j.py and claude.py (#11294)
- Use PRAGMA foreign_keys=OFF for agent_runs migration (#11300)
- Make migration 194 idempotent — DROP IF EXISTS before CREATE (#11300)
- Clean up remaining mode references caught by mypy/pytest (#11304)

### Chores

- Clean up stale cron/pipeline sessions and hide from UI (#11292, #11293)
- Add output-compression pipeline config and update lockfile

## [0.3.2]

### Features

#### Session & Tool Architecture
- Add SessionContext ContextVar and wire into all dispatch paths (#11161)
- Migrate own-session tools to read session_id from ContextVar (#11162)
- Remove session_id from tool schemas, add to call_tool wrapper (#11172)
- Consolidate _resolve_session_id closures, update remaining skills (#11174)
- Remove session_id from prompts, rules, skills, and agent definitions (#11163)

#### Agent System
- Extract apply_persona from spawn_agent mode=self (#11190)
- Add model: local support for agent spawning with LMStudio (#11196)
- Native Codex cross-model orchestration integration (#11192)
- Rename agent mode 'terminal' to 'interactive' (#11193)

#### Communications Platform
- Add CLI prompts for all channel types with secret separation (#10883)
- Store channel secrets in SecretStore instead of raw config (#10882)
- Rename web_chat channel type to gobby_chat (#10881)
- Add Slack Block Kit support for rich message formatting (#10946)
- Add Discord embed support for rich message formatting (#10947)
- Add Email OAuth2 XOAUTH2 SASL support (#10948)
- Add Email multipart/alternative for HTML outbound messages (#10949)
- Use GET /gateway/bot for dynamic Discord gateway URL (#10950)
- Add exponential backoff with jitter on Discord gateway reconnect (#10951)
- Add Teams proactive messaging with ConversationReference storage (#10952)
- Use config webhook URL for Twilio SMS signature verification (#10953)
- Create IntegrationsPage, ChannelCard, ChannelForm, ChannelDetail, and MessageList UI components (#10884-#10889)
- Write communications integrations user guide (#10890)

#### Code Intelligence
- Set line_start on CodeSymbol nodes in Neo4j DEFINES edges (#11197)
- Add sync worker to defer Neo4j/Qdrant writes from gcode to daemon (#11177)
- Wire code_index strategy for compress-large-reads with gcode outline dispatch (#10981)
- Restore summary column to code_symbols with freshness invalidation (#11151)
- Replace TF-IDF with FTS5 for task and skill search (#11145)
- Add temporal decay scoring to memory search ranking (#10871)
- Add local embeddings as opt-out install feature (#11156)

#### Workflows & Rules
- Simplify template/installed paradigm with hash-based drift detection (#11108)
- Add block-edits-plan-mode rule and flip all templates to enabled: true (#11159)
- Remove grep block rule, add DefinitionSource type, clean up template remnants (#11169)

#### Infrastructure
- Add Windows service support via Task Scheduler (#11134)

### Fixes

- Fix plan mode skill injection and edit blocking (#11195)
- Stop retrying transcript processing when JSONL file is missing (#11184)
- Strip null fields from stdio MCP server responses (#11153)
- Pass --project to gcode index in maintenance loop (#11157)
- Switch KG entity extraction to Haiku and capture Claude CLI stderr (#11160)
- Handle string-typed arguments in transcript analyzer (#11164)
- Remove 50-turn cap from session summary transcript extraction (#11165)
- Gemini agent sessions report 0 tokens due to JSON transcript misparse (#10986)
- Make /api/code-index/invalidate idempotent (#11139)
- Fix bundled rule delete returning 200 instead of 403 (route checked "bundled" but error says "template")
- Remove obsolete template move rejection tests (template source type no longer exists)
- Rename deliver_pending_messages parameter from session_id to target_session_id to avoid HTTP dispatch stripping
- Resolve 22 mypy errors and 2 TypeScript errors across 17 files (#11200)

### Chores

- Remove stale 'self' and 'terminal' from UI MODE_COLORS (#11194)
- Remove dead _context param from kill_agent, use ContextVar (#11176)
- Remove session_id from template tool examples (#11173)
- Remove stale session_id from expand-task pipeline and skills (#11185)
- Stop automatic session_summaries file export, make paths project-local (#11158)
- Purge MCP code index tools, summarizer; add graph_synced recovery (#11142)
- Remove TF-IDF dead code after FTS5 migration (#11152)
- Drop summary column from code_symbols (#11143)
- Exclude gcode from bash output compression rule (#11144)
- Sync bundled compose template with installed version (#11140)

### Tests

- Resolve 26 failing tests across 8 test files (mock fixes, assertion updates, stale test removal)

## [0.3.0]

### Features

#### Web UI — Projects Page Overhaul
- Restructured Projects page with 9 top-level tabs, GitHub Issues integration, and Overview dashboard (#10756-#10761)
- Replaced Overview tab with Code content (#10743)
- Added send_keys + capture_output MCP tools and session context menu (#10591)
- Prepend session ref to tmux window title (#10750)
- Use SDK set_permission_mode for mode transitions in web chat (#10751)
- Restore web chat context on page refresh via SDK auto-resume

#### Web UI — Session Viewer
- Auto-expand thinking blocks in session viewer (#10672)
- Render Gemini thought subjects as visible agent text (#10672)
- Agent sessions get meaningful titles + watching bar shows session info (#10673)

#### Agent Lifecycle
- Replace RunningAgentRegistry with DB-driven agent management (#10683)
- Add dev-orchestrator pipeline template (#10689)
- Add require-epic-tree-close stop-gate rule template (#10692)

#### Rule Engine & Skills
- 4-tier Skill tool fallback chain with hub search nudge (#10679)
- Rule template to block agents from running full test suites (#10681)
- Wrap skill summaries in `<gobby-skills>` tags to prevent Skill() misrouting (#10674)

#### Infrastructure
- Auto-inject session_id into pipeline inputs (#10648)
- Extract BASELINE_SCHEMA into baseline_schema.sql (#10702)
- Squash all migrations (v134-v171) into baseline schema (#10651)

### Fixes

#### Web UI
- Activity panel overlay positions below app header (#10755)
- Activity panel uses overlay mode on narrow viewports (#10753)
- Command bar session button — dynamic width + mobile collapse (#10747)
- Decrease gap between logo and title in header (#10746)
- Code graph node explosion — cap total nodes + lower defaults (#10735)
- Code graph shows disconnected islands — wrong file ordering + missing controls (#10734)
- Knowledge graph relationships missing at lower entity limits (#10733)
- Code graph connections missing at low limits + activity panel mobile UX (#10731)
- CodePage layout — remove double border, fix sidebar height and centering (#10730)
- Dashboard sessions — top-align pie chart + fix usage time filter (#10742)
- UI polish — thinking newlines, image placeholders, memory layout, logo, health sort (#10741)
- Thread chatSessionId to SessionsTab + auto-append Enter (#10751)
- Command bar text and chat empty state icon fixes
- Rename Full Auto → Auto + update Act description (#10749)
- Add missing terminal_context field to GobbySession interface (#10762)
- Resolve 3 TypeScript errors in web UI (#10764)

#### Backend
- Pipeline sync orphan cleanup was deleting agent definitions (#10754)
- Include machine_id and secret_salt in pack/unpack (#10745)
- Project isolation — pass projectId to hooks + add agent/cron filtering (#10740)
- Add per-conversation lock to prevent duplicate chat session creation (#10727)
- Use IMMEDIATE transaction for atomic seq_num allocation in create_task (#10729)
- Raise fd soft limit on daemon startup to prevent EMFILE crashes (#10726)
- File descriptor leaks causing EMFILE daemon crash (#10698)
- Guard enable_service_macos against bootout of healthy daemon (#10680)
- Filter empty/null thinking blocks in Claude transcript parser (#10678)
- Gemini transcript parser — tool_use_id pairing, content normalization, thoughts rendering (#10669)
- Spawn-level assignee tracking for non-open tasks (#10667)
- Heartbeat _is_session_alive treats paused agent sessions as dead (#10665)
- Consolidate check_dead_agents and check_expired_agents into check_unhealthy_agents (#10650)
- Add session_id to all set_variable examples in rule templates (#10649)
- Improve search_skills error surfacing and async safety (#10728)
- Use ParsedSkill.name attribute instead of dict .get() (#10718)
- Type ServiceContainer.mcp_manager as MCPClientManager | None (#10701)
- Windows compat for fd limit + ARIA tab roles (#10738, #10739)
- Upgrade flatted to 3.4.2 via npm override to resolve Dependabot alert (#10736)

#### Code Quality (CodeRabbit Reviews)
- CodeRabbit Phase 1 — security + bugs (#10711-#10714)
- CodeRabbit Phase 2+3 — code quality + nits (#10715, #10716)
- CodeRabbit review — 4 bugs, 7 quality fixes, 19 nits (#10720-#10723)
- CodeRabbit review — 8 bugs, exception handling, async, code quality, test nits (#10704-#10708)
- CodeRabbit review — 4 bugs + 4 nits (#10737)
- CodeRabbit code quality fixes (#10724)
- Remaining CodeRabbit code quality fixes (#10717)

#### Tests
- Resolve 16 pytest failures from test report (#10719)
- Update stale broadcasting and registry tests (#10697, #10710)
- Update 25 agent tests for DB-driven agent management (#10688)
- Resolve 479 mypy errors across runner, workflows/engine, servers, and cli/install (#10699)
- Resolve 4 mypy type errors in servers/ (#10763)
- Fix mypy no-any-return errors in transcript_reader and factory (#10693)
- Fix mypy errors from registry migration (#10691)
- Align test mocks with refactored models (#10765)

### Refactoring — Monolith Decomposition

Major decomposition effort bringing all modules under the 1,000-line limit:

- Decompose rule_engine.py into engine/ package (#10652)
- Decompose sessions.py into sessions/ package (#10696)
- Split sessions core.py into core + lifecycle (#10654)
- Extract http.py into focused modules (#10655)
- Split _session.py by event type (#10656)
- Decompose session_control.py via command pattern (#10657)
- Extract hook_manager.py dispatchers (#10658)
- Extract runner.py internals into runner_init.py and runner_lifecycle.py (#10659)
- Decompose mcp_proxy tool modules into packages (#10660-#10662)
- Split storage/skills/_manager.py into focused modules (#10663)
- Extract cli/install.py helpers into focused modules (#10664)
- Split workflows/sync.py into per-type modules (#10653)
- Extract rule sync and pipeline sync into dedicated modules (#10694, #10695)
- Standardize all logging to f-string convention (#10703)
- Rename jsonl_path to transcript_path and fix Gemini JSON transcript reading (#10668)
- Rename format_skills_with_formats to render_skills_for_context (#10675)
- Delete unused CLI agent templates (#10676) and dead rule template (#10677)

---

## [0.2.30]

### Features

#### Communications System
- Added communications models, config, and robust hydration (#10352)
- Added communications adapter ABC and registry (#10354)
- Added rate limiter with synchronous API and message router with storage layer (#10355)
- Added CommunicationsManager with daemon wiring (#10356)

#### Transcript Renderer
- Added TranscriptRenderer data models and grouping logic (#10517)
- Added typed tool classification system and result metadata extraction (#10518)
- Added TranscriptParserErrorLog wired into parsers and renderer (#10519)
- Added rendered message support to TranscriptReader (#10520)
- Swapped /messages endpoint to renderer with legacy fallback (#10521)
- Added RenderedMessage shape alignment across backend and TypeScript types (#10523)
- Wired renderer into processor for WebSocket broadcast (#10522)
- Updated ToolCallCard to consume tool_type and metadata (#10526)
- Added UnknownBlockCard component with collapsible raw JSON viewer (#10527)
- Updated useSessionDetail for upsert and rendered shape (#10524)
- Deleted transcriptAdapter, switched to inline RenderedMessage mapping (#10528)
- Removed store_messages, compute stats in processor (#10530)
- Updated session_coordinator for stats from sessions table (#10531)
- Updated MCP get_session_messages to use TranscriptReader renderer (#10532)
- Added stats columns to sessions table via migration (#10529)
- Dropped session_messages table and deleted storage module (#10533)
- Stripped protocol XML tags from rendered session messages (#10556)

#### Web UI
- Added plan approval frontend with auto-send feedback on request_changes (#10453, #10454, #10455)
- Added project ID synchronization and sendProjectChange wiring (#10457, #10458)
- Added expire session button with ConfirmDialog to activities panel (#10447, #10448)
- Added Code tab with File Editor and Code Graph Explorer (#10564, #10565)
- Added code graph visualization endpoints (#10563)
- Added git status badges to file tree and reverted to FilesPage editor (#10568)
- Added artifact panel minimize/maximize and session history (#10443)
- Restructured nav: Projects absorbs GitHub, removed GitHub nav item (#10565)
- Removed Sessions/Tasks tabs from Project UI, hid Sessions/Terminals from sidebar (#10383)
- Fixed graph edge rendering, switched graph to 3D (#10566, #10567)
- Implemented 10 web UI tasks across activity panel, chat, and sessions (#10470-#10478)
- Fixed 4 web UI issues across activity panel, chat, and sessions (#10485-#10488)
- Added retry with backoff to fetchProjects (#10456)
- Web chat session resilience after daemon restart (#10597)

#### Code Index
- Added blast_radius impact analysis tool (#10559)
- Added post-edit incremental code index hook (#10560)
- Moved tool embeddings to Qdrant-only, removed SQLite fallback (#10502, #10504)
- Shipped local embeddings as default backend (#10497)
- Added local embedding and per-agent model endpoint support (#10480-#10484)
- Added full-text content search to code index (#10450)
- Updated code-index skill with search_content documentation (#10451)
- Added block_on_success interceptor for grep-on-indexed-files rule (#10553)

#### Orchestration & Pipelines
- Added isolation mode input to orchestrator pipeline (worktree/clone) (#10546)
- Added worktree isolation to orchestrator pipeline template (#10570)
- Added isolation mode prompt to test-battery wizard (#10569)
- Added QA concurrency gate to orchestrator pipeline (#10493)
- Added expansion QA agent to expand-task pipeline (#10534)
- Added pipeline execution review to conductor heartbeat (#10535)
- Added any/all operators to pipeline expression evaluator (#10544)
- Rewrote test-battery skill as fire-and-forget with cleanup mode (#10571)

#### Agent Lifecycle
- Defaulted spawn_agent mode to 'terminal' instead of 'self' (#10625)
- Copied session stats to agent_runs in complete_run (#10624)
- Force-kill spawned agents after persistent daemon loss (#10575)
- Persisted agent timeout_seconds to DB for restart survival (#10573)
- Fixed agent lifecycle gaps: worktree_path, stats race, zombie cleanup, timeout diagnostics (#10577, #10578)

#### Rule Engine & Skills
- Added load_skill rule effect type (#10536)
- Added skill discovery rule, ClawdHub onboarding, and install_skill security scanning (#10506)
- Separated stop enforcement for interactive vs agent sessions (#10539)
- Intercepted Skill tool calls for gobby skills and removed legacy colon syntax (#10586)
- Added /gobby skill(s) subcommand routing (#10589)

#### Memory
- Added nightly memory cleanup pipeline (#10572)
- Lowered nightly memory cleanup stale threshold from 90d to 30d (#10585)
- Collapsed memory extraction pipeline — removed LLM cascade (#10548)
- Re-enabled memory extraction and removed deprecated memory configs (#10554)

#### Metrics & Observability
- Added metrics event log with per-session tool breakdown, rule/skill tracking (#10508)

#### Infrastructure
- Added variable definition CRUD to gobby-workflows and removed dead top-level tools (#10494)
- Added session liveness monitor and fixed lifecycle summary generation (#10449)
- Made SessionLivenessMonitor tmux-aware to prevent premature session expiry (#10495)
- Added live JSONL fallback and paused session re-registration (#10498)
- Linked plan files to expanded subtasks via plan_file reference (#10538)
- Nightly agents: close tasks with validation instead of orphaning in needs_review (#10537)
- Make session_id required in set_variable/get_variable schemas (#10298, #10441)

### Fixes
- Fix task_has_commits not set when commit happens via Bash (#10615)
- Fix task claim resolution and heartbeat stale task recovery (#10621, #10622)
- Fix session stats never written — inject session_manager into processor (#10623)
- Fix require-task-close stop gate intermittent bypass on default agents (#10596)
- Fix has_dirty_files blocking sessions for pre-existing dirty files (#10505, #10606)
- Fix HookSkillManager excluding project-scoped skills (#10603)
- Fix memory injection rule not injecting memories (#10436)
- Fix orchestrator pipeline expression error (replace any() with len check) (#10545)
- Fix daemon startup crash: _session_manager accessed before assignment
- Fix summary crash, skip non-human sessions in lifecycle processing (#10547)
- Fix compress CLI to handle shell redirections and flag-like args (#10587)
- Fix compress exit code propagation and session_id resolution errors (#10550, #10551)
- Fix Gemini transcript race condition and clean up compact_session_summary (#10576, #10580)
- Fix llama-cpp-python segfault from concurrent thread access (#10500)
- Fix reindex_embeddings to recreate collection on dim change (#10499)
- Fix project identification in isolated environments (#10465)
- Fix 6 bugs across rule engine, secrets, agents, pipelines (#10462-#10469)
- Fix embed_all_tools to include internal registry tools (#10503)
- Fix stripped leaked server_name/tool_name from call_tool arguments (#10511)
- Fix CodeRabbit review findings: bugs and nits across Python, frontend, tests (#10444, #10583, #10620)
- Fix syntax highlighting for bash and toml in CodeMirror editor
- Fix yaml.YAMLError in workflow import route to return 400 (#10446)
- Fix hook errors: fail closed on critical hook errors in dispatcher (#10581)
- Fix sanitize relationship types in Neo4j merge_relationship (#10558)
- Fix spawn-developer and spawn-qa pipeline templates (#10557)
- Fix web UI: plan approval, mobile, CSS, sessions (#10590-#10595, #10598)
- Fix plan mode display in web chat artifacts panel (#10442)
- Fix editor background, hooks crash, add vertical resize and pipeline filters (#10437-#10440)
- Fix nightly lint/type/security errors (#10489)
- Fix parse string tool_output to dict in MCP field normalization (#10608)
- Preserve test failure details in output compression (#10579, #10582)
- Fix CodeMirror oneDark change that broke Vite HMR (#10432)

### Refactoring
- Drop session_messages table and migrate to TranscriptRenderer pipeline (#10533)
- Remove package-install-interactive rule template (#10507)
- Widen CodeRegistryContext.db type to accept DatabaseProtocol (#10614)
- Replace specific bmad .gitignore entries with wildcard (#10540)
- Fix 45 mypy errors across 15 source files (#10611)
- Fix 24 TypeScript errors across web frontend (#10610)
- Fix vitest warnings: localStorage guard, act() wrapping, console suppression (#10609)
- Fix stale tests across multiple batches after session_messages removal (#10599-#10604, #10617-#10619)
- Add Playwright verification tests for web UI epic (#10491)

---

## [0.2.29]

### Features

#### Semantic Code Search
- Added FTS5 full-text search, Neo4j wiring, and embedding enrichment for code symbols (#10297)
- Added Symbol.to_brief() for slim search results (#10232)
- Extended code index parser to support markdown, yaml, and json (#10218)
- Added orchestrator rule to block grep/glob on indexed file types (#10218)

#### Observability & Tracing
- Added LLM call tracing via OpenLLMetry + trace viewer UI enhancements (#10248)
- Added OTel child spans to session_start hook for timing breakdown (#10244)
- Added child spans inside _evaluate_workflow_rules (#10245)
- Added rule names and mcp_call tools to OTel span attributes (#10249)
- Added token usage/cost breakdown by source and model (#10202)
- Implemented progressive discovery token savings calculation (#10220, #10221)

#### Knowledge Graph
- Bridge memory and code graphs via RELATES_TO_CODE edges (#10246)
- Added temporality to 3D knowledge graph entity ordering (#10251)
- Added live physics controls to 3D knowledge graph (#10254)

#### Dashboard & Web UI
- Made dashboard time range selectors functional on all cards (#10335)
- Added edit sidebar to CronJobsPage (#10281)
- Virtualized chat messages, lazy highlighting, collapsible tool results (#10302)
- Fixed dashboard savings card and uptime display (#10237, #10238)
- Removed font-mono from UI text, deleted MCP overview cards (#10327)
- Removed 2D memory graph from Memory UI (#10250)

#### Infrastructure & CLI
- Added `gobby service install/uninstall/status/enable/disable` commands (#10222)
- Added setup wizard Integrations step for GitHub/Linear API keys (#10325)
- Normalized Gemini single-underscore MCP tool names to canonical double-underscore format (#10326)
- Made session_id required on set_variable/get_variable MCP schema (#10298)
- Registered save_variable_template as MCP tool (#10292)
- CLI reindex-embeddings delegates to daemon HTTP API (#10311)
- Exposed reindex_embeddings via MCP tool and HTTP API (#10310)
- Slim MCP tool list/search responses with to_brief() methods

#### Automation & Skills
- Added nightly code quality fix pipeline with template files (#10258, #10259)
- Replaced build-pipeline and agents skills with unified automate skill (#10235)
- Made automate skill always-apply with full injection (#10240)
- Added frontend-design skill to bundled templates
- Support Gemini CLI in bash output compression rule template

#### Rules & Workflows
- Exclude spawned agents from output compression and interactive-only rules (#10332, #10333)
- Block mark_task_review_approved for interactive sessions (#10337)
- User template persistence: auto-export, tag-aware sync, cascade safety (#10282)
- Cascade orphan cleanup to installed copies for all definition types (#10243)

### Fixes
- Fix gobby compress crash when command arrives as single quoted string (#10332)
- Fix 22s session_start latency from redundant JSONL sync rules (#10242)
- Fix session start performance: timing instrumentation, indexer contention reduction (#10305)
- Fix launchctl bootstrap I/O error with stale service entry (#10296)
- Fix stop_daemon to use launchctl bootout under KeepAlive (#10229)
- Fix daemon detection for launchctl-managed processes (#10228)
- Fix launchctl status parsing for nested state lines (#10225)
- Fix dev mode detection for global CLI in project directory (#10224)
- Fix High severity bandit findings: B602 shell=True, B701 autoescape (#10328)
- Fix B310 bandit finding: validate URL scheme in _healthy_daemon_running (#10314)
- Fix Code Indexer not cleaning up vectors and relationships on file deletion (#10216)
- Fix agents not using code_index searches (#10203)
- Fix delete_memory to clean up Neo4j Memory nodes and MENTIONED_IN edges (#10307)
- Fix Neo4j Memory node project-ID scoping (#10306)
- Fix neo4j installer to bind-mount conf directory (#10227)
- Fix stale plan mode state surviving session clear/compact (#10295)
- Fix category/task_type taxonomy: move refactor to task_type, improve schema discoverability (#10303)
- Fix edit-write-recovery rule looping on rule-blocked edits (#10293)
- Fix 3D knowledge graph crash — defer d3ReheatSimulation until simulation exists (#10255)
- Fix nodes disappearing on limit change — separate reheat from force config (#10256)
- Fix baseline dirty files lost on daemon restart (#10239)
- Fix savings dashboard accuracy — gate to valid categories only (#10241)
- Fix missing get_service_status import in stop_daemon (#10312)
- Fix plan mode support for non-Claude CLIs (#10219)
- Fix nightly pipeline missing validation_criteria and cron scheduler race condition (#10267)
- Fix e2e sandbox escape detector for production daemon artifacts (#10231)
- Fix code-index rules blocking subagents without MCP access
- Fix nightly test failures in TestMemoryReindexCommand (#10331)
- Fix nightly lint/type/security errors (#10330)
- Model-specific context windows, .vite exclusion, TS export_statement fix (#10317, #10318, #10319)
- Fix mypy errors and MockMessage missing to_brief() (#10265, #10266)
- CodeRabbit triage: findings across hooks, config, health check, and more (#10321, #10313, #10261, #10262, #10263, #10257)
- Remove redundant set_session_variable, improve set/get_variable schemas (#10300)

### Refactoring
- Move ruff/mypy from pre-commit to pre-push stage (#10264)
- Simplify block-grep-on-indexed-files rule to block all Grep/Glob (#10230)
- Consolidate has_gobby_pyproject into utils/dev.py (#10283)
- Remove session-start auto-indexing (#10308)
- Fire-and-forget session-end/stop hooks in dispatcher (#10223)

### Docs
- Add UI design audit report and screenshots (#10294)
- Reorganize plan files into abandoned/completed subdirectories

---

## [0.2.28]

### Features

#### OpenTelemetry Full Observability Stack
Built autonomously via orchestrator pipeline — 10 subtasks across Gemini devs and Claude Opus reviewers, completed in ~3 hours with 6 infrastructure bugs discovered and fixed live. See `test-battery.md` for the full story.

- Added `src/gobby/telemetry/` module: tracing (`@traced` decorator, span context propagation), metrics (instruments for MCP calls, pipelines, tasks, hooks), logging bridge (OTel replaces custom logging), OTLP gRPC + Prometheus exporters (#9916–#9925)
- Added SQLite span storage with migrations (`src/gobby/storage/spans.py`) (#9923)
- Added trace query API (`src/gobby/servers/routes/traces.py`) (#9923)
- Added trace viewer UI: TracesPage, TraceWaterfall, TraceDetail components (#9924)
- Added TelemetryMiddleware for FastAPI request tracing (#9918)
- Consolidated config: removed LoggingSettings, migrated `config.logging.*` to `config.telemetry.*` (#9925)
- Removed 1,700+ lines of legacy logging/metrics code
- Added 2,400+ lines of tests across 12 new test files

#### Orchestration v3
- Tick-based orchestrator pipeline with cron schedule as the loop (#10039)
- Clone-based isolation — shared clone per epic, sequential dispatch (#10041)
- Provider fallback rotation — comma-separated provider lists with auto-retry on failures (#10162)
- Provider stall detection — lifecycle monitor detects provider-side stalls, triggers rotation (#10163)
- QA-Dev agent template — reviews AND fixes in one pass, cannot reopen tasks (#10134)
- Merge agent with conflict resolution via gobby-merge (#10004, #10006)
- Re-entrancy guard preventing duplicate concurrent executions
- Orchestrator pipeline v5.2 with outputs block for result propagation

#### Agent System
- Codex autonomous runner + web chat session (#10028)
- Agent idle detection + worktree code version isolation (#9931)
- Stalled buffer detection in idle detector (#10136)
- Gemini loop detection with auto-dismiss (#10140)
- Persistent agent runtime state survives daemon restarts (#9992)
- Auto-dismiss folder trust prompts for spawned agents (#10026)
- Auto-claim tasks on agent spawn (#9926, #9927)
- Agent rule_selectors for scoped rule loading (#9958)

#### Dashboard & Web UI
- Dashboard redesign: 3-column grid, time range pills, donut charts, removed MCP card (#10192, #10199)
- OTel metrics charts on dashboard (#10192)
- Active tab persistence via URL hash (#10205)
- Reports page: sorting, group-by, resizable sidebar, mobile view (#10112)
- Reports promoted to top-level sidebar tab
- Artifacts panel: show files with skill doc + Read button (#10002)
- Token cost & savings tracking system (#10059)
- Fixed hidden status bar and empty sidebar in web chat (#10178)

#### Pipeline System
- Pipeline execution list & search — MCP tools, CLI, HTTP (#9993)
- Pipeline heartbeat with cron broadcast (#9973)
- Pipeline context injection: project_id, project_path, current_branch (#10095)
- Pipeline continuation: register_pipeline_continuation for agent dispatch → resume
- Coerce Jinja2 string booleans in pipeline outputs (#10021)
- Surface child pipeline outputs in invoke_pipeline results (#10005)

#### Infrastructure
- `gobby secrets` CLI command with encrypted store (#10076)
- Wire MCP servers to secrets store, remove env var refs (#10091)
- Move clones/worktrees to `~/.gobby/` + disk verification (#10090)
- Blocking rules for destructive shell commands (#10073)
- Copilot adapter with hooks in `.github/hooks/` format (#10107)
- Codex hook parity — kebab-case fields, app-server wiring (#9984)
- Auto-healing progressive discovery rules (#9996)
- Persistent conductor with cron broadcast (#9977)
- show_file MCP tool for artifacts panel (#9945)
- Replace Playwright MCP server with CLI + skill (#10092)

### Fixes
- Rule engine: clear tool_block_pending on successful AFTER_TOOL (#10208, #9997)
- Provider resolution dead code in spawn_agent_impl (#10195)
- Savings cost always showing $0.00 (#10197)
- Cron logger reserved `name` key masking errors (#10117)
- `no-truncate-interactive` rule false positives (#10164)
- tmux send-keys literal newline bug — split into text + separate Enter key (#10169)
- Orchestrator clone resolution gate made unconditional (#10170)
- Epic changes_summary made optional for parent tasks (#10171)
- merge-clone missing parent_session_id (#10172)
- Premature step advancement on tool validation failure (#10149)
- Claude project path encoding for dot-prefixed directories (#10123)
- spawn_agent dedup check made idempotent (#10124)
- Dead-end retry counter, session lineage, parallel chains (#9937)
- Orchestrator deadlock — ghost success, stale task recovery, cron double-fire (#10103)
- N+1 queries in spans.py, push limit/offset to storage layer in traces.py (#10180)
- Sync I/O in pipeline_heartbeat and transcript_reader (#10182)
- Remove continuous JSONL sync that blocks git branch switches (#10075)
- Divergent branch handling in sync_clone and merge_clone (#10013)
- DaemonConfig extra=forbid changed to extra=ignore (#10175)
- Parallel tool failure resilience (#10139)
- Block hallucinated `--no-stat` git flag (#10137)
- Auto-coerce string arguments in call_tool MCP entry points (#10010)
- Pre-approve workspace trust for CLI agents in clone/worktree dirs (#9995)
- Prevent user tmux.conf from killing agent sessions (#10000)
- 79 mypy errors resolved across multiple sessions (#10031, #10071, #10177, #10207)
- 54 test failures aligned with source code changes (#10179)
- CodeRabbit triage: 16 fixes + 15 bug fixes + 6 bugs + 17 nits across 40+ files (#10186, #10188, #10189, #10043, #10044, #10047, #10048)
- Stale require-commit-before-close test refs updated (#10208)

### Refactoring
- Reorganize install/shared/ into workflows/ subdirectories (#9960)
- Consolidate JSONL sync rules into sync/ group (#9957)
- Move error triage from stop gate to before_tool triple-rule (#10097)
- Remove deprecated singular `effect=` from RuleDefinitionBody (#10067, #10049)
- Remove merge agent from dev-loop and orchestrator pipelines (#9961)
- Extract duplicated edit_write state clearing in rule engine (#9979)
- Encapsulate pipeline continuation access behind public API (#9979)
- Move transcript blob storage from SQLite to filesystem archive (#10058)
- Drop 14 dead columns from tasks table (#10070)
- Purge session_messages after gzip archival (#10080)
- Deferred JSONL exports to commit-time only (#10198)

### Docs
- Chronicle test battery Phase 3 completion (#10116)
- Expand review.md with all 109 CodeRabbit findings (#10191)
- Restructure orchestrator test battery for component-level testing (#9972)
- Add dev environment instructions to GEMINI.md for agent clones (#10147)
- Clarify Codex CLI hook limitations in README (#10017)
- Remove continuation references from guides (#10037)

---

## [0.2.27]

### Features
- Wired set_variable/get_variable into stdio MCP server (#9879)

---

## [0.2.26]

### Features

#### Native AST Code Indexing
- Added native AST-based code indexing via gobby-code server (#9813)
- Made gobby index standalone (no daemon required) (#9828)
- Made `gobby index` the default subcommand (#9829)
- Added post-commit git hook for incremental code indexing (#9833)
- Triggered initial code indexing on `gobby init` (#9835)
- Wired session-start auto-indexing via HTTP endpoint (#9834)
- Added staleness detection to search_symbols (#9832)
- Set code_index_available session variable on session start (#9838)
- Made agents aware of gobby-code (#9856)

#### Session Transcript Blob Storage
- Added session transcript blob storage and restore (#9845)

#### Orchestrator Enhancements
- Added orchestrator single-task support with event-driven loop (#9818)

#### Output Compression
- Added compression banner to compressed tool output (#9814)
- Expanded shell-output compression patterns (vitest, jest, npx, pnpm, bun, uv, turbo, nx, webpack, vite)

#### Variable Management
- Promoted set_variable/get_variable to top-level MCP proxy tools (#9875)

### Fixes
- Hardened stdio proxy health check: 3x retries with 5s timeout before restarting daemon
- Increased default daemon health check timeout from 2s to 5s
- Restored heavy-handed progressive discovery enforcement (#9841)
- Reverted progressive discovery rules from inject_context to block (#9824)
- Added shlex_quote Jinja2 filter to prevent shell injection in rule templates (#9826)
- Skipped commit/validation requirements for epics with all children closed (#9846)
- Expired handoff_ready sessions correctly (#9847)
- Guarded against empty compression results and empty subprocess output (#9844)
- Fixed C# and Dart language support in code_index (#9843)
- Implemented 24 accepted CodeRabbit suggestions (#9839)
- Capitalized Gobby in compression banners and prevented stale session handoff (#9817)
- Suppressed vitest canvas and forwardRef console warnings (#9854)
- Corrected tool availability claims in default-web-chat prompt (#9766)
- Set code-index skill injectionFormat to full (#9857)
- Used task_type consistently in task serialization (#9862)
- Added outputs block to orchestrator pipeline for result propagation (#9863)
- Resolved 4 post-restart daemon warnings (#9873)
- Addressed CodeRabbit report findings across 7 files (#9865)
- Reworded error-triage stop gate to prompt confirmation not re-run (#9874)
- Used task_type consistently in web UI components (#9877)
- Fixed 11 failing tests across 3 root causes (#9876)

### Refactoring
- Renamed CLI group from code-index to index (#9823)
- Moved index_folder from MCP tool to CLI command (#9821)
- Removed success keys from skills, agents, and hub return dicts (#9765, #9764, #9763)
- Replaced manual WS with useWebSocketEvent in usePipelineExecutions (#9825)

### Docs
- Added code-index and tool-compression guides (#9848)
- Added gobby index CLI examples to code-index guide (#9849)
- Warned against wait_for_completion on orchestrator pipeline (#9864)

---

## [0.2.25]

### Features

#### Web UI Test Infrastructure
- Added web UI test infrastructure with initial test coverage (#9697–#9702)
- Added localStorage mock and test utility sample tests (#9698, #9701)
- Added CodeBlock and KanbanBoard tests, reaching 352 total (#9214)
- Full web UI test suite — 13 test files, 326 tests, CI/CD integration (#9214)

#### Progressive Discovery Overhaul
- Moved progressive discovery from enforcement to transparency (#9740)

#### Workflows & Pipelines
- Added wait_for_completion MCP tool to gobby-workflows (#9722)
- Added gobby-tests MCP server with token-efficient output (#9734)
- Added register_pipeline_continuation for agent dispatch → pipeline resume (#9658)
- Added pipeline eval tool for structured data extraction (#9662)
- Added fail_pipeline guard step tool (#9661)
- Added pipeline resume from failure point (#9660)

#### Agent System
- Added tmux agent completion detection via completion_registry (#9723)
- Added pipeline-worker agent definition with scoped rules (#9659)

#### Memory & Context
- Added pre-compact context preservation rule (#9632)
- Added session-end context preservation rule (#9631)
- Added memory sync to JSONL for git-native portability (#9643)
- Consolidated memory dedup and auto-delete with semantic similarity (#9642, #9674)
- Added memory capture nudge on user prompt (#9637)
- Added memory suggest after task close (#9636)
- Added memory review stop gate (#9676)
- Added digest-on-plan-turn-end rule (#9682)

#### Rule Engine
- Added agent_scope to rules for per-agent targeting (#9656)
- Added rewrite_input effect type for rule-based command rewriting (#9648)
- Added output compression rules for Bash and MCP tool output (#9649)
- Added rule tagging and selector system for agent-scoped rule loading (#9650)
- Wired rule tags/selectors into agent definitions (#9651)
- Added reload_cache to sync bundled rules, agents, and variables (#9741)

### Fixes
- Fixed restart races with orphaned watchdog causing false 'already running' (#9739)
- Fixed run_check paths parameter replacing instead of appending (#9743)
- Wired dynamic timeout for run_check and added stale run cleanup (#9742)
- Reconciled claimed_tasks on STOP to prevent false positives (#9726, #9732)
- Detected frontend in subdirectories and updated verification on re-init (#9736)
- Fixed error triage stop gate hard-reset bug with 3x circuit breaker (#9713)
- Cleared claimed_tasks on reopen_task (#9711)
- Fixed Hub search silent failures, bad defaults, missing deps (#9718)
- Rendered wait step template expressions in StepRenderer (#9720)
- Added diagnostic logging and hardening for session variable persistence (#9719)
- Clarified error-triage rule for pre-existing failures (#9730)
- Rewrote ClawHub provider for clawhub CLI v0.7 (#9728)
- Fixed single worktree per epic with use_local clone support (#9571)
- Handled connection resets in e2e health check (#9605)

### Refactoring
- Consolidated MCP proxy servers — workflows as umbrella (#9730)
- Reorganized rule YAML into group directories (#9652–#9655)
- Split tool registration by domain into modular files (#9667–#9672)

---

## [0.2.24]

### Features
- Replaced static cost table with LiteLLM-backed DB cache (#9595)
- Added native SDK executors for Gemini and OpenAI autonomous mode (#9446)
- Added MCP integration to rule editor mcp_call effect (#9330)
- Supported multiple claimed tasks per session (#9537)
- Added shutdown source identification to daemon signal handler
- Added LLM-powered compact handoff summaries with DB enrichment (#9545)
- Consolidated session summary generation into single code path (#9541)
- Defaulted neo4j_url and neo4j_auth to match docker-compose (#9583)

### Fixes
- Applied CodeRabbit triage fixes across backend, frontend, and tests (#9568, #9570, #9579, #9585, #9589, #9594)
- Resolved mypy type errors in cli/sessions.py (#9593)
- Scoped pip-audit pre-push hook to main/dev branches only (#9581)
- Used skill_manager directly for skills count in health endpoint (#9582)
- Killed stray watchdog processes on gobby start (#9561)
- Logged signal name, PID, PPID, and stack trace on daemon shutdown (#9562)
- Added close_task and validation tools to 300s timeout list (#9560)
- Added idempotency guard to viewSession and call sites (#9548)
- Wrote session summary files to project .gobby/session_summaries/ (#9543)
- Passed use_local to WorktreeGitManager in create_worktree MCP tool (#9538)
- Removed full pytest from pre-push, fixed stale test expectations

### Chores
- Dead code cleanup from Gemini code health analysis (#9592)
- Leveled migrations.py to v133 baseline (#9591)
- Regenerated source-tree.md from actual filesystem (#9590)
- Updated ROADMAP.md, README.md, and created AUTH.md (#9588)
- Integrated orchestrator-v3 and v3-p2 into final plan (#9569)

---

## [0.2.23]

### Major Features

#### Coordinator Pipeline & Agent Trio
- Added coordinator pipeline with developer, QA, and merge agent trio for orchestrated multi-agent workflows (#9393)
- Added orchestrator pipeline with step workflow enforcement for structured pipeline execution (#9510)
- Added pipeline resume on daemon restart to recover in-flight pipelines (#9513)
- Created child sessions in pipeline executor for P2P messaging between agents (#9389)
- Wired session_manager in runner and injected parent_session_id into pipeline inputs (#9391)
- Simplified developer and QA agent workflows for Haiku reliability (#9424)
- Wired rule_definitions into rule engine with deterministic shutdown sequencing (#9407)
- Moved merge from main repo to worktree to eliminate unsafe main repo operations (#9457, #9461)
- Added fetch_after_merge, auto_link_commits, stash/pull handling, and push delegation to merge agent (#9454)
- Registered skipped steps in pipeline context for downstream condition evaluation (#9419)

#### Autonomous SDK Agent Execution
- Replaced headless/embedded spawn modes with unified autonomous mode (#9439)
- Wired autonomous SDK dispatch in spawn_executor (#9441)
- Added lifecycle monitor to detect completed/failed autonomous tasks (#9442)
- Captured SDK session ID for cross-mode resume (#9443)

#### Session Handoff & Digest Overhaul
- Added full session handoff pipeline with handoff_ready flag and context injection (#9325)
- Added cross-mode session handoff from terminal to web chat (#9482)
- Added web chat resume from terminal/autonomous sessions (#9445)
- Overhauled session digest pipeline with turn-by-turn records (#9378)
- Wired generate_session_boundary_summaries for session transitions (#9392)
- Added digest support for plan mode turns (#9481)
- Fixed digest capture of interrupted turns on next stop event (#9487)
- Fixed handoff source detection to use event source instead of rule-based variable (#9488, #9489)
- Restructured handoff prompts with real git data and proper word budgets (#9372, #9373)
- Renamed summary files to `{seq_num}-full.md` / `{seq_num}-compact.md` (#9374)
- Added max_age_minutes guard to find_parent() for handoff sessions (#9387)
- Fixed fallback to transcript when digest_markdown is empty for compact handoff (#9519)

#### Stop-Gate & Tool Error Recovery
- Promoted Tier 1 stop-gate rules to hardcoded engine plumbing (#9324)
- Added block agent stop after tool errors as built-in plumbing (#9311)
- Added consecutive tool block detection in rule engine (#9312)
- Added tool error recovery rule and wired hooks into spawned agents (#9298)
- Hardened tool error recovery from inject_context to stop block (#9301)
- Scoped consecutive block counter to same tool to prevent death spiral (#9319)
- Fixed stop-blocking after sibling tool errors with catastrophic failure bypass (#9318)
- Auto-cleared tool_block_pending on successful after_tool (#9302)
- Fixed fire stop rules for killed agent sessions (#9450)

#### Legacy Workflow System Removal
- Pruned legacy step/lifecycle workflow system (#9507)
- Removed dead WorkflowEngine and migrated observers to rule engine (#9435)
- Deleted dead workflow action modules and relocated survivors (#9504)
- Removed dead ActionHandler wrappers from workflow actions (#9499)
- Purged deprecated digest system and fixed memory-recall-on-prompt (#9402)
- Removed legacy transcript-based handoff path (#9404)

### Web UI

- Added smart tool call headers with contextual summaries (#9359)
- Added line numbers on Write blocks and unified diff on Edit blocks (#9356)
- Improved chat UI tool result rendering with better formatting (#9530)
- Fixed tool results not displaying in web UI (#9354)
- Fixed tool chain groups and tool call details expand by default (#9348, #9349)
- Fixed base64 images in tool results rendering as raw text (#9277)
- Fixed thinking blocks disappearing after streaming completes (#9282)
- Added mobile chat drawer improvements with session status dots (#9346)
- Combined MobileChatDrawer and SessionStatusBar on mobile (#9344)
- Added two-row mobile terminal toolbar layout (#9314)
- Added Shift+Tab/Shift+Enter to mobile toolbar with Ctrl+C/Ctrl+D labels (#9313)
- Added mobile terminal delete button, VIEW/EDIT badges, and ConfirmDialog (#9306)
- Fixed mobile terminal viewport height and keyboard autofill bar (#9308)
- Fixed mobile chat drawer expanding by default (#9347)
- Fixed plan approval modal flash and mode dial lag from artifact panel (#9345)
- Fixed project picker dropdown clipping on mobile — aligned right (#9205)
- Added clickable and dismissable agent sessions in sidebar (#9219)
- Added sidebar parity across Workflows page (#9309)
- Added Escape key handler to SidebarPanel (#9310)
- Added workflows UI bug fixes and improvements (#9327)
- Fixed workflows/pipeline editor crashes on dict-form invoke_pipeline (#9341)
- Aligned pipeline card buttons with agents/rules pattern (#9379)
- Replaced pipeline create dropdown with direct sidebar open (#9401)
- Replaced window.confirm with ConfirmDialog component (#9479)
- Fixed agent editor sidebar — YAML empty, extends dropped, skills not saved (#9350)
- Fixed context usage pie chart reporting inflated percentage on tool-heavy turns (#9275)
- Added DELETE endpoint for UI settings (#9238)
- Fixed template rules not visible in UI (#9264)
- Loaded agent definition as single source of truth in web chat (#9328)
- Made inject_context templates work with session data (#9331)
- Added colon-triggered inline autocomplete for slash commands (#9265)
- Fixed web UI slash command bugs (#9239)
- Fixed stale chat content persisting after session deleted (#9210)
- Fixed chat mode bleeding between sessions (#9221)
- Fixed plan/act mode desync on WebSocket connect race (#9269)
- Prevented mode reset on SDK session ID adoption in web chat (#9508)
- Fixed terminal session observation rendering raw JSON (#9248)
- Restored missing CSS from index.css monolith decomposition (#9261)
- Fixed terminal shortcut keys bar CSS — co-located styles (#9204)
- Removed mode indicator from status bar and mobile drawer (#9511)
- Filtered extends dropdown to only installed and enabled agents
- Updated session start display with cleaner layout and agent metadata (#9360)
- Showed injected skill names in session start output (#9290)

### Improvements

- Synthesized session title from first user prompt (#9501)
- Increased session title synthesis timeout from 10s to 30s (#9528)
- Added web chat / CLI hook parity: webhooks, broadcasting, inter-session messages (#9300)
- Added workflows reinstall CLI and auto-enable gobby-tagged templates (#9369)
- Removed TTS (ElevenLabs) while keeping STT (Whisper) (#9323)
- Separated TTS and STT enablement in voice config (#9303)
- Fixed STT voice flow — VAD thresholds, stuck state, error feedback (#9338)
- Moved TTS to frontend and capitalized API key config names (#9254)
- Combined discovery and discovering-tools into progressive-discovery skill (#9296)
- Added wait_for_command MCP tool and command-listener pipeline (#9245)
- Wired tool caching into MCP manager and status endpoint (#9289)
- Slimmed list_mcp_servers output and required category/validation_criteria on create_task (#9292, #9293, #9294)
- Injected default agent context into session start response (#9268)
- Enabled pipeline workflows for agent spawning and fixed pipeline-worker (#9268)
- Fixed /skills Run Skill — injected context via additionalContext (#9249)
- Scoped worker-safety rules to spawned agents only (#9383)
- Added is_spawned_agent guards to messaging rules (#9485)
- Denied ExitPlanMode when no plan file exists (#9271)
- Exempted plan mode markdown from require-task-before-edit (#9376)
- Propagated template changes to installed copies for agents and workflows (#9416)
- Added 'Rule enforced by Gobby' prefix to hardcoded auto-blocks (#9340)
- Removed redundant awaiting_tool_use rule (#9332)
- Fixed YAML folding artefact in command-mcp-tool-restriction that caused unconditional blocking (#9486)
- Graceful Neo4j/Docker handling on daemon startup (#9291)
- Fixed CLI Neo4j status sourced from daemon API instead of broken config (#9299)
- Fixed watchdog health check to use lightweight /api/admin/health endpoint (#9258)
- Route standardization, WebSocket broadcasting, and refresh button removal (#9218)
- Fixed stale CLI endpoint URLs missing /api/ prefix (#9266)
- Overrode VIRTUAL_ENV to empty in tmux -e flags (#9410)
- Prevented committing-changes skill from overriding agent close procedures (#9428)
- Made delete_worktree idempotent for pipeline cleanup resilience (#9429)
- Fixed pipeline step condition evaluation — stripped ${{ }} wrapper (#9256)
- Fixed pipeline reliability for task orchestration (#9380)
- Stopped marking every session as handoff_ready on exit (#9382)
- Persisted observer variable changes to DB and guarded create_task claim detection
- Preserved task claim variables across session compaction (#9502)
- Fixed auto-compaction context survival for autonomous and web chat (#9448)
- Fixed compact_markdown from containing summary content when LLM omits section break marker (#9490)
- Collected mcp_call effects even when override decisions apply (#9406)
- Fixed context-handoff rules not firing on /clear (#9304)
- Extended handoff parent backoff to 6m polling for /clear and /compact (#9484)
- Wired _dispatch_boundary_summaries and added backoff for /clear handoff race (#9483)
- Fixed int task_ids in task_tree_complete() stop-gate condition (#9453)
- Added BEFORE_AGENT to piggyback events and improved message formatting (#9222)
- Fixed context window percentage and removed dead conductor module (#9240)
- Fixed LiteLLM error leaking into web chat (#9297)
- Allowed developer and QA agents to create bug tasks for triaging
- Updated rollup 4.57.1 to 4.59.0 — fixed GHSA-mw96-cpmx-2vgc (#9261)

### Bug Fixes

- Fixed 47 failing tests and 3 errors across 10 root causes (#9342)
- Fixed 33 failing tests and 25 E2E errors on 0.2.23 branch (#9531)
- Resolved 15 pytest failures and 5 mypy errors (#9365)
- Added category field to all create_task calls in e2e tests (#9343)
- Resolved all mypy --strict errors in agent_spawn.py (#9322)
- Resolved 5 mypy errors across 4 files (#9491)
- Fixed missing PromptLoader._get_manager() method (#9523)
- Replaced nonexistent SessionSource.EMBEDDED with AUTONOMOUS_SDK (#9467)
- Fixed agent rule_definitions filtered by empty _active_rule_names and added IfExp to safe evaluator (#9407)
- Removed dangling ActionContext imports and stale WorkflowEngine docstrings (#9451)
- Removed stale WorkflowState references from test_tasks_coverage.py (#9518)
- Fixed prompt_text injection that silently broke session handoffs (#9357, #9362)
- Resolved mypy type errors in _handoff.py (#9384)
- Stripped trailing newlines from agent tree text fields (#9371)
- Fixed HeadlessResult/HeadlessSpawner imports in integration tests (#9459)
- Fixed CodeRabbit findings across multiple batches (#9234, #9285, #9288, #9405, #9512)
- Fixed worktree hook install to use project mode
- Added force: true to coordinator cleanup_worktree step (#9421)
- Handled dict-form invoke_pipeline in renderer and executor (#9358)
- Fixed missing pipeline validation in runner.prepare_run (#9268)

### Refactoring

- Decomposed websocket/chat.py into focused modules (#9526)
- Decomposed admin.py routes monolith into package (#9522)
- Decomposed storage/skills.py monolith into package (#9521)
- Decomposed _activate_default_agent into focused helpers (#9498)
- Moved description and task into agent tree block (#9367)

### Testing

- Raised CLI module test coverage to 80%+ across all 7 targets (#9493)

### Documentation

- Added unified SDK agent execution and session blob storage plans (#9375)
- Rewrote pipeline guide and created issues audit (#9364)
- Documented automatic context injection in send_message tool (#9243)

## [0.2.22]

### Major Features

#### CLI Session Observation & Bidirectional Messaging
- Added Phase 1 read-only session observation from CLI to Web UI (#9152)
- Added Phase 2 CLI sessions in chat sidebar with bidirectional messaging (#9161)
- Added terminal session filtering to show only active tmux panes using process liveness checks (#9194)
- Fixed terminal session observation, sidebar scroll expansion, and missing sessions (#9192, #9174, #9177)
- Hid internal cliSessions from chat sidebar Terminal Sessions list (#9226)

#### Agent System v3
- Removed SkillProfile, added variables sync, and created dedicated agents skill (#9085)
- Added web chat agent selection with scope-aware picker modal (#9187)
- Converted agent edit form to sliding sidebar panel with improved UX (#9184)
- Improved Agent Editor Form with 7 UX fixes including 60vh scrollable detail, Pydantic defaults, and variables/rules editor rendering (#9182, #9183)
- Added Launch Agent from Task Panel (#9176)
- Unified agent mode/isolation/provider/base_branch defaults to "inherit" (#9191)
- Fixed agent picker modal imports, deduplication, mobile layout, and icon sizing (#9195)
- Fixed agent rules selector and agent card UX (#9188)

#### Rule Engine Consolidation
- Supported multiple effects per rule and consolidated 36 rules into 8 (#9158)
- Consolidated variable stores: removed step_variables, used session_variables exclusively (#9233)
- Revamped rule templates: renamed auto_task_ref, deprecated stale rules, tuned stop gates
- Dropped underscore prefix from session variable names in templates (#9155)
- Moved initialize-session-defaults rule to deprecated (#9178)
- Renamed require-read-mail to notify-unread-mail, switching from block to inject_context
- Removed deprecated rule/skill templates and cleaned up stale files
- Added Jinja template support in require-server-listed-for-schema reason field (#9173)

#### Plan Mode Improvements
- Fixed plan mode stuck after ExitPlanMode timeout or UI toggle (#9143)
- Fixed plan mode detection false positive from conversation history (#9132)
- Fixed plan mode bash filter false positive on stderr redirection (#9118)
- Fixed plan file path not tracked with regex and fallback (#9120)
- Fixed ExitPlanMode fallback to fail closed instead of defaulting to approve
- Instructed agent to call ExitPlanMode when plan is complete (#9116)
- Fixed plan approval not prompting agent to proceed (#9172)

#### Canvas & Artifacts
- Fixed 6 A2UI canvas implementation bugs (#9110)
- Fixed canvas render_surface MCP proxy context threading (#9121)
- Added remaining canvas frontend files including panel, tests, skill, and hooks
- Fixed artifact panel mobile layout with full-width overlay on screens under 768px (#9162)

#### Skills System
- Completed skills template-to-installed pattern (#9100)
- Added skill filtering at serve time and updated default agent (#9085)
- Threaded database connection to recommend_skills_for_task for DB-backed skill loading (#9104)
- Fixed skill auto-injection pipeline and wired up default web agent (#9115)
- Fixed skill browser sending wrong command prefix (#9198)

### Web UI

- Decomposed index.css monolith into 16 component-scoped CSS files (#9190)
- Organized web/src/components/ into feature directories (#9230)
- Replaced flat slash command popup with modal browsers for skills and workflows (#9114)
- Sorted slash commands alphabetically in popup (#9122)
- Fixed slash command palette not scrolling on arrow key navigation (#9148)
- Added /restart slash command to web chat (#9145)
- Added tool call groupings in chat view (#9144)
- Loaded all session messages at once, removed Load More button (#9229)
- Loaded chat messages from DB on initial mount (#9150)
- Replaced RuleCreateModal with YAML editor for new rules (#9224)
- Replaced header status badge with arrow icon on mobile (#9201)
- Fixed mobile drawer on Chat and Sessions pages (#9199)
- Fixed CSS cascade and textarea height on mobile (#9199)
- Fixed terminal viewer not filling full height on mobile (#9199)
- Made mobile terminal drawer match chat UI style (#9200)
- Fixed missing 'No conversations' empty state CSS (#9202)
- Added missing agent-defs-btn base CSS styles (#9223)
- Added desktop CSS for terminal content container (#9227)
- Fixed UI bugs: z-index stacking, branch selector, chat deletion (#9165, #9166, #9167)
- Switched source filter to Installed after Install All (#9181)
- Aligned SkillsPage with workflows UI, added filter chips, removed Overview cards
- Added light theme color for templates overview card (#9105)
- Reset all chat state when deleting the active conversation (#9149)
- Prevented 3D knowledge graph crash on iOS/mobile (#9154)

### Improvements

- Consolidated handoff tools to set_handoff_context and get_handoff_context (#9112)
- Added get_inter_session_messages tool for P2P message visibility (#9108)
- Added require-read-mail rule to enforce mid-turn message awareness (#9107)
- Added multi-variable file support with Variables tab and consolidated YAML (#9175)
- Persisted chat mode to DB for session reconnection (#9131, #9146)
- Persisted selected project ID to config_store (#9134)
- Persisted user settings (font, model, theme) to config_store (#9133)
- Deprecated localStorage chat message storage in favor of DB (#9138)
- Removed localStorage cache for project selection (#9159)
- Pulled Gemini and Codex model lists from litellm (#9189)
- Used multi-step exploration heuristic in memory nudge (#9099)
- Normalized secret names to lowercase for case-insensitive upsert (#9163)
- Removed dead handoff action handlers (#9147)
- Updated agents SKILL.md with comprehensive gobby-agents tool docs (#9113)

### Bug Fixes

- Fixed block-stop-after-tool-block false positive causing API waste (#9164)
- Fixed _dispatch_mcp_calls silent drop when no event loop (#9186)
- Fixed 4 error log bugs degrading daemon functionality (#9179)
- Fixed rules YAML save, soft-delete blocking create, and workflow_type mutation (#9103)
- Fixed get_session_messages not resolving session references (#9109)
- Fixed require-read-mail review issues (#9111)
- Fixed memory-review-gate re-trigger on close_task (#9098)
- Fixed title synthesis race condition by sending db_session_id via WebSocket
- Fixed WebSocket errors and validation failures on page load (#9196)
- Fixed mypy type-arg errors in rule_engine, canvas, and chat_session_permissions (#9160)

### Code Quality

- Hardened E2E test isolation with HOME override, service paths, and leak detection (#9066)
- Set up vitest config and test script for web/ (#9151)
- Fixed stale test expectations in test_agent_definitions_v2.py (#9197)
- Fixed test_auto_task_rules.py to match non-deprecated rules (#9185)
- Fixed test failures from agent definition changes (#9123)
- Fixed uninstall tests to use fake home instead of real Path.home() (#9101)

### Documentation

- Added frontend design standard and style guide (#9153)
- Added 0.2.21 changelog with release notes (#9231)

## [0.2.21]

### Major Features

#### Declarative Rules Engine

- Build `RuleEngine` with single-pass evaluation loop (#8806)
- Add `RuleEvent`, `RuleEffect`, `RuleDefinitionBody` models (#8804)
- Add `rule_overrides` migration and rule-specific query helpers (#8805)
- Wire dual evaluation into `WorkflowHookHandler` (#8807)
- Extend bundled sync to handle rule YAML format (#8808)
- Create rule YAML files: session-defaults (#8809), worker-safety (#8810), tool-hygiene (#8811), plan-mode (#8812), progressive-discovery (#8813), task-enforcement (#8814), stop-gates (#8815), memory-lifecycle (#8817), context-handoff (#8818), auto-task (#8819)
- Create MCP rule tools: list, get, toggle, create, delete (#8820)
- Create HTTP API routes for rules (#8821)
- Add Rules tab with tabbed layout to WorkflowsPage (#8822)
- Create CLI rules commands with TDD tests (#8823)
- Wire `RuleEngine` into hook evaluation pipeline (#8946)
- Simplify Workflows tabs: Pipelines | Agents | Rules (#8947)
- Unify Workflow UI: consistent tabs with flat cards and full CRUD (#8949)
- Rules enforcement: global toggle, bundled exclusion, backend APIs (#8958)
- Template/installed/project source taxonomy (#8962, #8963)
- Use `build_condition_helpers()` in `RuleEngine._evaluate_condition` (#9007)
- Implement `observe` rule effect and migrate observations to session variables (#9014)
- Implement `is_plan_file()` for require-task-before-edit rule (#9003)
- Chat UI rules engine parity with Claude Code CLI (#9076)
- Add brief mode to `list_rules` MCP tool (#9074)

#### Agent System Overhaul

- Add `AgentDefinitionBody` model and `agent_scope` to `RuleDefinitionBody` (#8833)
- Create agent-specific rule YAML files with `agent_scope` filtering (#8834)
- Simplify `spawn_agent` with `workflow_definitions` agent lookup (#8835)
- Migrate `agent_definitions` table to `workflow_definitions` (#8836)
- Add P2P message columns and `agent_commands` table migration (#8828)
- Build `AgentCommandManager` and update `inter_session_messages` (#8829)
- Rewrite `agent_messaging.py` with P2P messaging and command tools (#8830)
- Create `messaging.yaml` push delivery rules (#8831)
- WebSocket broadcast events for agent messaging (#8832)
- Rename 'generic' agent definition to 'default' (#8974)
- Evolve `AgentDefinitionBody` schema with `AgentWorkflows` container (#8982)
- Consolidate `spawn_agent` factory and delete `_v2.py` (#9023)
- Fresh agent YAMLs, simplify sync, remove old definitions (#9023)
- Delete `AgentDefinition` model and all conversion code (#9023)
- Add agent definition CRUD tools to `gobby-agents` MCP server (#9024)
- Agent registry refactor, voice config, UI improvements, and test fixes

#### Plugin System Removal

- Remove plugin system: `plugins.py`, `PluginsConfig`, plugin routes (#8827)
- Remove `rules` table, `RuleStore`, `rule_sync.py`, `_resolve_check_rules` (#8826)
- Remove `lifecycle_evaluator.py` and simplify `WorkflowHookHandler` (#8825)
- Delete `session-lifecycle.yaml` and `auto-task.yaml` (#8824)
- Remove plugins CLI command group (#9080)
- Remove legacy `PluginsCard` from Dashboard UI (#9042)

#### Authentication

- Add basic auth system for web UI
- Fix auth password storage bug and add login UI (#9055)

### Web UI

- Unify Workflow UI: consistent tabs with flat cards and full CRUD (#8949)
- Bring Agent & Rule cards to feature parity with Pipeline cards (#8951)
- Source filter dropdown + bundled-to-template rename in frontend (#8962)
- Fix web chat showing different conversations on different devices (#8959)
- Adopt SDK `session_id` as `external_id` for web chat sessions (#8964)
- Move branch indicator to `ChatInput` toolbar and show branches (#8916)
- Make branch indicator always visible via eager API fetch (#8915)
- Match terminal top bar to chat UI top bar size and fonts (#8931)
- Clean up Memory page: remove overview cards, importance dropdown, add 24H chip (#8930)
- Code-split web UI: lazy-load pages and vendor chunk splitting (#9033)
- Fix Memory tab crash: add error boundaries and async WebGL error handling (#9032)
- Remove WHEN/EFFECT blocks from Rules cards + font consistency (#9035)
- Fix chat UI: stable buttons, markdown artifact editing, plan approval in panel (#9046)
- Fix horizontal scrollbar in chat message list (#9047)
- Fix `ExitPlanMode` timeout to fail-closed and fix `useChat` defaults (#9049)
- Fix `PlanApprovalBar` never showing due to `isStreaming` guard (#9048)
- Fix plan approval collision, artifact edit button, memory review gate, `/plan` command (#9050)
- Fix context pie chart showing 0% for missing SDK usage data (#9045)
- Add delete confirmation to Skills UI (#9041)
- Fix Drawbridge UI: agent cards, task totals, chat refresh, sidebar consistency (#9005)
- Fix redraw button CSS and add redraw functionality (#9012)
- Unified filter button with popover for Workflows page (#9078)
- Add "Hide Installed" toggle for Templates source filter (#9081)
- Fix agent card padding and enable delete for installed agents (#9096)
- Fix pipeline dropdown rendering in wrong DOM location (#9073)
- Extract tab components, add devMode Install, restore deleted templates (#8995)
- Fix rule detail/YAML/toggle for template rules (#8993)
- Fix Install button UX, watchdog restart loop, remove agent source chips (#9069, #9070)
- Bundled items as hidden templates with dev mode CRUD (#8955)
- Fix use-as-template: unique index prevented bundled+custom coexistence (#8956)

### Improvements

- Config-driven LLM provider/model selection for 4 callsites (#9044)
- Expose memory/task/session internal actions as MCP tools (#8816)
- Unify tool normalization across all CLI adapters (#9077)
- Add `skill-scanner` as required dependency and fix scanner wrapper (#9043)
- Add Whisper custom vocabulary (#9056)
- Fix session title synthesis: add `digest_and_synthesize` MCP tool + `mcp_call` dispatch (#8976)
- Fix GitHub tab to use app-level project selection (#8975)
- Prefer installed over template in rule lookups (#8993)
- Fix `install_from_template` preserving enabled state + rename from `use_as_template` (#8991)
- Fix template leaking through `get_by_name` + bare variable false positives (#8987)
- Prepend rule name to hook error messages (#8984)
- Fix bare name references in rule conditions (#8953)
- Fix rule engine variable persistence across evaluations (#8953)
- Fix stop-gate infinite loop: remove `before_agent` reset of `stop_attempts` (#8952)
- Reset `stop_attempts` on any tool call, not just native (#9075)
- Fix `require-uv` rule: extract command from `tool_input` fallback (#9004)
- Remove `plan_mode` guard from require-task-before-edit rule (#9020)
- Fix `SESSION_START` rules storing variables under `external_id` (#9001)
- Fix rule `mcp_call` effects lost in `WorkflowHookHandler.handle()` (#8994)
- Fix stop hook fails to block when agent has claimed task (#9072)
- Fix stop hook false positive when no task exists (#8978)
- Fix `close_task` failing to clear `task_claimed` session variables (#9064)
- Fix reversed dependencies in `create_task` `blocks`/`depends_on` (#8929)
- Fix `search_memories` crash on stale index references (#9038)
- Fix plan mode flow, sentence collision, task-close loop, and title length (#9037)
- Fix memory-review-gate never clears after `create_memory` (#9082)
- Fix missing type parameters for generic dict in `chat.py` (#9065)
- Fix wrong import path for `get_gobby_home` in `cli/auth.py` (#9058)
- Fix MCP tool discovery + add Whisper custom vocabulary (#9056)
- Replace bare `except: pass` with `logger.debug` across codebase
- Fix optional chaining for d3 forces, missing deps in hooks
- Fix slow daemon startup, broken playwright MCP, and RuntimeWarning spam

### Code Quality

- Decompose `spawn_agent.py` into package: 1016 lines to 5 files, max 540 lines (#8900)
- Decompose `runner.py`: extract broadcasting and maintenance modules (#8901)
- Extract `SessionControlMixin` from `chat.py`: 1153 to 774 lines (#8902)
- Decompose `install.py`: extract setup + deduplicate output: 1114 to 942 lines (#8903)
- Remove dead code: `block_tools`, `track_schema_lookup`, `track_discovery_step` (#8980)
- Remove dead code: `check_rules` and `on_error` fields (#8996)
- Restructure bundled rules/workflows into directories with deprecation support
- Workflows-V2 code review fixes (#8965)
- Add tests for MCP `call_tool` argument unwrapping in rule engine (#8985)

### Testing

- Fix 140 test failures in `tests/workflows/` (#9057)
- Fix pytest failures, errors, and warnings (#9068)
- Fix E2E tests touching production Qdrant and port mismatch (#9079)
- Fix stale E2E tests referencing removed servers and tools (#9083, #9084)
- Fix uninstall tests to use fake home instead of real `Path.home()` (#9101)
- Fix 8 mypy type errors across 5 files (#9019)
- Fix E2E test project ID leaking into production daemon (#9021)
- Triage stale tasks: close 14 already_implemented/duplicate tasks (#9008)

### Documentation

- Add `workflow-rules.md` authoring guide with variable safety section (#8981)
- Rewrite workflows and workflow-actions guides for rules model (#8838)
- Update agents, orchestration, and mcp-tools guides (#8839)
- Update docs, skills, and architecture for rules-first model (#8840)
- Document templates vs active enforcement (#9052)
- Add A2UI canvas platform plan (#8892)

## [0.2.20]

### Major Features

#### Global Hooks by Default

- Install hooks globally (`~/.gobby/hooks/`) by default instead of per-project (#8417)
- Consolidate per-CLI hook dispatchers into a single shared dispatcher
- Add project-hook cleanup to gemini, cursor, and windsurf installers (#8736)
- Prevent duplicate hook firing when installed globally and per-project (#8734)
- Add `-C/--path` option to init, install, and uninstall CLI commands (#8871)

#### Setup Wizard Rewrite

- Rewrite setup wizard in Ink (React CLI) with interactive prompts (#8749)
- Add Neo4j setup wizard step and daemon secret migration (#8765)
- Fix 5 setup wizard quality issues (#8855)

#### Session Intelligence

- Add rolling conversation digest for session intelligence (#8760)
- Add always-visible session status bar to chat UI (#8759)
- Fix terminal session title display using tmux_pane instead of parent_pid (#8865)

#### Tri-State Plan Mode

- Implement tri-state plan mode with configurable enforcement (#8743)
- Consolidate `plan_mode` boolean into `mode_level` numeric variable (#8755)
- Make chat mode selector per-conversation, default to Plan (#8867)
- Default backend chat mode to plan instead of bypass (#8868)
- Add configurable messages to enforcement actions and extract agent prompts (#8747)

#### Configuration Overhaul

- Replace `config.yaml` with `bootstrap.yaml` for runtime config (#8874)
- Extract MCP instructions into bundled prompt file (#8746)
- Move qdrant default path to `~/.gobby/services/qdrant/` (#8415)

### Features

- Add `gobby sync` CLI with git integrity verification for bundled content (#8767)
- Pipeline editor form replaces Workflow Builder (#8783)
- Move project selector to global header bar (#8766, #8768)
- Move mode selector between context pie and project selector (#8750, #8769)
- Session detail rewrite to match chat page look/feel (#8774)
- Unify sidebar and status bar backgrounds to `--bg-tertiary` (#8777)
- Remove session number suffix from Gobby label in chat messages (#8776)
- Harden A2UI canvas plan with CodeRabbit security recommendations (#8790)
- Document `-C/--path` option in README, CLI guide, and CONTRIBUTING (#8873)
- Add `GOBBY_HOOKS_DIR` env var to uninstall command (#8875)
- Convert absolute symlinks to relative for cross-machine compatibility (#8414)
- Soft-delete for agent and workflow definitions (#8793)
- Inter-agent messaging overhaul plan (#8794)
- Wrap sync `session_manager.get()` calls with `asyncio.to_thread` in async pipeline tools (#8675)
- Add 311 tests for routes and voice modules (#8859)
- Add tests for worktree/clone parity functions (#8888)

### Bug Fixes

- Fix individual uninstallers deleting shared global `hook_dispatcher.py` (#8889)
- Fix uninstall tests deleting real `~/.gobby/hooks/hook_dispatcher.py` (#8881)
- Fix wrong `hooks_dir` in windsurf global uninstall mode (#8850)
- Fix context pie chart: exclude output tokens from percentage (#8876)
- Fix `task_tree_complete()` chicken-and-egg deadlock in auto-task workflow (#8800)
- Fix 3 failing tests: cli_init output format, agents include_deleted, chat_session env (#8802)
- Fix pre-commit mypy to use `uv run` with full project env (#8869)
- Fix sentence collision in web chat after tool calls (#8785)
- Fix tool call argument and result JSON rendering (#8781)
- Syntax-highlight JSON in tool result fallback (#8780)
- Fix memory injection staleness + add Neo4j graph-augmented search (#8775)
- Fix plan/expand skills to preserve plan content during expansion (#8799)
- Fix `memories_processed` count to use `len(memories)` (#8678)
- Fix researcher `on_mcp_error` masking `send_to_parent` failure (#8677)
- Fix default limit mismatch in memory recall wrapper (#8852)
- Fix falsy-value bug in `sdk_compat.py` or-chain (#8851)
- Guard ToolTable against empty tools array (#8849)
- Remove dead `GOBBY_HOME` assignment and inline Path import (#8848)
- Fix flaky timing-dependent test in `test_pipeline_background_cleanup.py` (#8693)
- Fix invisible hover color on light themes in `chat/styles.css` (#8690)
- Fix single error state overwritten by multiple fetchers in `useSourceControl` (#8688)
- Add accessibility attributes to MobileSessionDrawer header toggle (#8687)
- Add AbortController to `useTerminal` agent fetch on unmount (#8686)
- Add AbortController unmount guard to `useDashboard` refresh (#8692)
- Add 'ready' to SegmentKey type in `TasksCard.tsx` (#8684)
- Include exception details in `worktrees.py` ValueError catch (#8683)
- Add timeout to `proc.wait()` in `_check_tmux_session_alive` (#8682)
- Track fire-and-forget health check tasks in `spawn_agent.py` (#8681)
- Add debug log for silent except in session_coordinator tmux cleanup (#8680)
- Add debug log for silently dropped audio chunks in `voice.py` (#8679)
- Pin `@playwright/mcp` to v0.0.68 in default MCP server config (#8676)
- Revert `@playwright/mcp` pin back to `@latest` (#8801)
- Increase watchdog startup health check timeout from 13s to 55s (#8798)
- Increase daemon startup health check timeout to 120s (#8732)
- Fix unawaited `VectorStore.count` coroutine in `get_stats` (#8733)
- Resolve migration 110 FK constraint and daemon health check timeout (#8413)
- Fix 27 mypy errors across 10 files (#8797)
- Fix `mode_level` comparison: wrap in `bool()` to satisfy mypy no-any-return (#8751)
- Remove duplicate session context injection from `on_session_start` (#8752)
- Sort slash commands alphabetically in chat UI (#8726)
- Derive session ref from session data as fallback (#8759)
- Fix 3 plan issues in `a2ui-canvas.md` (#8853)
- Fix test markers and tautological assertions (#8854)
- Fix 9 bugs from CodeRabbit report triage (#8842)
- Fix 6 Python code quality issues from CodeRabbit triage (#8856)
- Fix 7 frontend quality issues from CodeRabbit triage (#8857)
- Add missing `pytest.mark.asyncio` to neo4j/graph test files (#8843)
- Use `step.id` instead of array index as React key in PipelineEditor (#8844)
- Batch Neo4j per-entity MENTIONED_IN queries with UNWIND (#8845)
- Replace `execSync` with async exec in `Bootstrap.tsx` (#8847)
- Convert `findRepos()` from sync to async fs operations (#8846)

### Refactoring

- Remove gobby-orchestration, add worktree/clone parity (#8882)
- Extract SDK lifecycle into dedicated workflow (#8756)
- Decompose `chat_session.py` into helpers and permissions modules (#8788)
- Memoize MessageItem and ToolCallCards to fix input lag (#8782)
- Convert f-string logger calls to lazy `%s` formatting (#8858)
- Narrow bare excepts and add debug logging in `_resolve_and_set_project_context` (#8674)
- Bulk-load task metadata in `import_from_jsonl` to eliminate N+1 queries
- Rate limit handling, DigestConfig, and title refresh (#8787)
- Remove `.gemini/settings.json.example` (deprecated hook configurations)
- Move completed `orchestrator-refactor.md` plan to `docs/plans/completed/`

## [0.2.19]

### Major Features

#### Chat v2 Promoted to Primary Chat

Replaced the original chat UI with a fully redesigned experience built on the Claude Agent SDK.

- Promote Chat v2 to primary Chat tab, remove old Chat tab (#8440, #8456)
- Markdown rendering with `@tailwindcss/typography` and custom prose styles (#8425, #8426, #8427)
- Syntax highlighting and line numbers in tool call results (#8434)
- Streaming caret appears inline with text (#8428, #8429, #8430)
- Auto-synthesize chat title from first message (#8433)
- Inline session title rename via double-click (#8662)
- Show session ref in chat message header (#8664)
- Display Write/Edit tool call content with syntax highlighting (#8537)
- Split assistant text segments at tool call boundaries (#8595)
- Tool call cards display when `tool_status` arrives before assistant message (#8538)
- Filter system turns from title synthesis and improve auto-scroll (#8512)
- Simplify chat sidebar to stay open like sessions sidebar (#8716)
- Remove Recent CLI Sessions section from chat sidebar (#8717)

#### Chat Modes and Context Management

- Chat mode selector: Plan / Act / Full Auto (#8636, #8541)
- Convert mode selector to segmented button group (#8638)
- Act mode uses `accept_edits` behavior (#8637)
- Context usage indicator with pie chart (#8631)
- `/compact` slash command for context management (#8631)
- Fix context usage tracking — replace tokens per turn instead of accumulating (#8699, #8661)
- Cap conversation history to fit Claude's 10K `additionalContext` limit (#8634)
- Bump `additionalContext` limit from 9500 to 9950 (#8635)

#### Voice Chat Overhaul

- Replace push-to-talk with continuous listening via client-side VAD using `@ricky0123/vad-web` (#8437)
- Pause VAD while TTS is playing to prevent echo feedback loop (#8442)
- Debounce VAD resume after TTS playback (#8666)
- Decouple ElevenLabs TTS from text stream to fix sputtering (#8435)
- Switch to `eleven_flash_v2_5` model with auth headers for WebSocket streaming (#8444)
- Configurable `voice_settings` via VoiceConfig (speed, similarity, style) (#8449)
- Reduce VAD sensitivity to avoid false triggers (#8447)
- Serve VAD/ONNX assets locally, fall back to CDN for WASM (#8439, #8441)

#### Source Control / GitHub Tab

- New GitHub tab with source control UI — branches, PRs, worktrees, clones, CI/CD (#8422)
- Extract source-control CSS and fix Tailwind config (#8512)
- Source control component quality improvements (#8592, #8561, #8568)

#### Project-Agnostic Daemon

- Make daemon project-agnostic with per-session context resolution (#8601)
- Propagate `project_id` from web UI project selector to MCP context (#8488)
- Wire frontend project selector to send `set_project` WebSocket message (#8571, #8570)
- Inject GOBBY_SESSION_ID env var into web chat CLI subprocess (#8555)
- Inject session identity into web chat system prompt (#8572)
- Set cwd on web chat lifecycle HookEvent (#8557)

#### Pipeline System Improvements

- Make `session_id` required on `run_pipeline`, derive `project_id` from session (#8509)
- Pipeline-spawned agents default to headless mode (#8505)
- Thread `parent_session_id` through pipeline spawn steps (#8498, #8500)
- Forward `session_id` from `expose_as_tool` pipelines (#8500)
- Merge pipeline default inputs with caller-provided inputs (#8503)
- Pipeline error handler persists step failure to DB (#8502)
- Allow `cancel_run` for pending agents (#8507)
- Wire WebSocket events and tool proxy for lazily-created pipeline executors (#8607)
- Initialize pipeline executor and git manager at daemon startup (#8627)
- Always register `gobby-pipelines` and `gobby-clones` MCP servers at startup (#8630)

### Features

- Static model picker with Claude Opus/Sonnet/Haiku (#8655)
- Use shorthand model names and default to opus (#8551)
- Replace deprecated Claude 4.5 model IDs with 4.6 equivalents (#8534)
- Theme selector in settings — dark / light / system (#8647)
- Show 'session ended' overlay when tmux session dies (#8604)
- Terminal list trash button, PID in top bar (#8646)
- Show synthesized session title for terminals (#8654)
- Improve terminal default display names (#8653)
- Pin toggle to chats sidebar for desktop view (#8715)
- Continue CLI session in web chat UI (#8657)
- Mobile chat drawer for conversation sidebar (#8497)
- Mobile min-height for terminals and drawer navigation for sidebars (#8499)
- Move active agents below chats with terminal navigation (#8494)
- YAML editor modal and reorganize workflow card buttons (#8431)
- Configurable display limits for memory and knowledge graphs (#8485)
- `rebuild_crossrefs` and `rebuild_knowledge_graph` MCP tools (#8471)
- `rebuild-crossrefs` and `rebuild-graph` CLI commands (#8474)
- POST `/memories/graph/rebuild` for bulk KG extraction (#8470)
- Basic model-specific agent definitions (claude-cli-haiku/sonnet/opus, gemini-cli, researcher) (#8626)
- Configure VS Code terminal title during `gobby install` (#8420)
- Extract `_apply_debug_echo` helper and extend to all hook handlers (#8545)
- Migration 111 for `cfg__` secret name refactor (#8658)
- `add_total_input_tokens` to chat_session.py DoneEvent (#8701)

### Bug Fixes

- Handle unknown message types from Claude Agent SDK (`MessageParseError` on `rate_limit_event`) (#8450)
- Soft-delete chat sessions to avoid FK constraint failures (#8549)
- Add `mcp_servers={}` to internal SDK calls to prevent Canva MCP bleed (#8548)
- Block native Claude Code task/todo tools in SDK web UI sessions (#8649)
- Tool approval rejection returns `PermissionResultDeny` instead of Allow (#8530)
- Plan mode edit exemption only applies to plan files (#8633)
- Re-add TodoWrite to session-lifecycle `block_tools` (#8632)
- Wire `require_task_before_edit` into `block_tools` when clause (#8540)
- Pass `None` instead of empty dict for env in `ChatSession.start()` (#8712)
- Context usage pie chart showing 0% due to prompt caching (#8673)
- Agent result capture returns empty despite successful completion (#8629)
- Create workflow state when `claim_task` finds no existing row (#8656)
- Memory review gate self-clears to prevent infinite stop loop (#8643)
- Drop `cfg__` prefix from secret naming convention (#8641)
- TTS silent failure and config cleanup (#8640)
- Agent status display and pipeline executor wiring (#8631)
- Kill agent handles already-dead agents gracefully (#8628, #8608)
- Deliver spawn prompt to workflow templates for pipeline agents (#8694)
- Pass `session_id` to `build_cli_command` for Claude terminal agents (#8665)
- Isolation_ctx variable scoping in `spawn_agent` (#8660)
- Populate context usage tokens in web chat DoneEvent (#8639)
- `generate_text` raises on failure instead of returning error strings (#8438)
- `make_parent_session_id` optional for pipeline-spawned agents (#8506)
- Count tool calls and turns for terminal-spawned agents (#8504)
- Terminal-spawned agent lifecycle tracking (#8481)
- Create `agent_runs` DB record for terminal/embedded/headless spawns (#8457)
- Persist `agent_run_id` in terminal spawn path (#8473)
- Wire `llm_service`/`embed_fn` into MemoryManager and fix graph display (#8458)
- Migrate memory IDs from `mm-` prefix to UUID5 (#8459)
- Import synced memories before exporting on daemon startup (#8452)
- Don't pass `source_session_id` during memory import (#8454)
- Replace dagre+SVG with `react-force-graph-2d` in MemoryGraph (#8493)
- Batch `fetchall` in memory ID migration to prevent OOM (#8614)
- Restore terminal display of session ID on SessionStart (#8556)
- Hide `_global` project from UI and project selectors (#8423)
- Resolve default project for GitHub tab (#8424)
- Keep terminal sidebar pinned open on desktop (#8650)
- Restore Agent Terminals header in sidebar (#8648)
- Terminal titles in sidebar, title+ID in top bar (#8580)
- Use sans-serif font in session and nav sidebars (#8451)
- Center empty state text on sessions and terminals pages
- React hooks above early return in ArtifactSheetView (#8531)
- Rename `copyPaths` to `copyDirs` in worktree template (#8532)
- Pass `db` to WorkflowLoader in `create_workflows_registry` (#8535)
- Remove `gobby-task-sync` pre-commit hook to prevent infinite loop (#8596)
- Make `clear_secret` fully atomic in config_store (#8613)
- Add shutdown cleanup for background pipeline tasks (#8611)
- Add `-L gobby` socket flag to tmux health check (#8600)
- Update pipeline MCP tests to use `session_id` instead of `project_id` (#8610)
- Resolve 31 test failures and 16 PytestWarnings (#8668)
- Address 8 confirmed CodeRabbit findings from PR #204 (#8671)
- 6 deferred CodeRabbit findings (memory, pipeline, config, spawn, sdk_compat) (#8581)
- 9 critical CodeRabbit fixes + deferred task triage (#8579)
- 10 high-priority CodeRabbit findings (#8563)
- ~40 CodeRabbit findings across backend, frontend, config, and docs (#8472)
- Multiple frontend quality batches: accessibility, ARIA, error handling, sanitization (#8589, #8590, #8591, #8592)
- Frontend source control, React quality, chat improvements (#8558-#8562, #8567-#8568)
- Backend data integrity, exception narrowing, logging (#8559, #8558, #8624)

### Refactoring

- Delete `headless-lifecycle.yaml` and remove deprecated `discover_lifecycle_workflows` (#8574)
- Delete `detection_helpers.py` and inline into observers/engine/actions (#8468)
- Remove deprecated `require_active_task` action (#8542)
- Remove `spawn_session` dead code from pipeline system (#8511)
- Consolidate `delete_worktree` git deletion branching (#8615)
- Replace `public self.db` alias with property in SessionManager (#8612)
- Rename `chat-v2` to `chat` directory (#8456)
- Replace hardcoded colors with CSS variables (#8463)
- Remove unused `type: ignore` comment in sdk_compat.py (#8702)

### Performance

- Move tmux health check to background task (#8617)

### Documentation

- Harden a2ui-canvas.md design doc (12 CodeRabbit findings) (#8618)
- Add setup context to `mcp_call_tool` examples in Gemini workflow (#8623)
- Gemini worktree skill security warning and template path clarification (#8594)

### Tests

- Fix `test_spawn.py` mock asserts on correct method (#8582)
- Convert `@patch` decorator to context manager in test_config.py (#8616)
- Rename `discover_lifecycle_workflows` to `discover_workflows` in tests (#8651)
- Update test expectations for model assertions (#8543, #8547)
- Replace `MemorySyncConfig` with `MemoryBackupConfig` in tests (#8552)
- Remove `require_task_before_edit` and `protected_tools` from WorkflowConfig tests (#8554)
- Update `generate_text` tests to expect RuntimeError (#8553)
- Move inline uuid imports to module level in test files (#8467)

---

## [0.2.18]

### Breaking Changes

- **Database migration baseline raised to v107.** The minimum supported database version is now v107 (`_MIN_MIGRATION_VERSION = 107`). Databases created before v107 will raise `MigrationUnsupportedError` on startup. Recovery: backup `~/.gobby/gobby-hub.db`, delete it, and restart the daemon to recreate from the current baseline schema.

### Features

- **CRUD MCP tools for workflow/pipeline definitions** — `create_workflow`, `update_workflow`, `delete_workflow`, `export_workflow` tools with Pydantic validation, bundled-definition protection, and loader cache invalidation (#8402)
- **`get_pipeline` tool** with type filtering to retrieve pipeline details including steps, inputs, and outputs (#8404)
- **Pipeline CRUD wrappers** — `create_pipeline`, `update_pipeline`, `delete_pipeline`, `export_pipeline` with type-guarded routing so pipeline tools reject workflow definitions and vice versa (#8404)

### Bug Fixes

- Add type filtering to pipeline CRUD wrappers to prevent incorrect cross-type results (#8405)
- Fix chat UI issues — conversation titles, delete confirmation, `/clear` command, and config migration (#8406)
- Fix CLI workflow issues — variable commands, inspect output, manage commands, and test coverage gaps (#8407)
- Deduplicate memory entries in `.gobby/memories.jsonl` to reduce noisy recall (#8409)
- Add `httpx.RequestError` handler in workflow check command for consistent error reporting (#8409)
- Close DB connection in `_reset_state_manager_for_tests` before nulling globals (#8409)
- Standardize pipeline error returns to always include `success: false` flag (#8409)
- Narrow exception handling in workflow definition creation from broad `Exception` to `yaml.YAMLError` and `ValueError`/`TypeError` (#8409)
- Only include `session_id` in `deleteConversation` WebSocket payload when defined (#8409)

### Improvements

- Null-safe audit log rendering when `entry.result` is None
- Specific exception handlers in workflow CLI and pipeline modules
- Cache DB/state manager instances in workflow CLI helpers
- Pydantic v2 migration: `.dict()` → `.model_dump()` in workflow inspect
- Accept `.yml` extension for workflow imports
- Tighter daemon process detection in workflow reload
- Informative error message when daemon unreachable during reload
- Cache `value.lower()` in variable type parsing
- Wrap blocking DB calls with `asyncio.to_thread` in pipeline gatekeeper
- Preserve negative exit codes in pipeline exec steps
- Wrap blocking `spawn_agent` with `asyncio.to_thread` in pipeline handlers
- Expand sensitive variable filtering patterns in pipeline renderer
- Add `VoiceTranscriptionMessage` type with runtime validation in web chat

### Documentation

- Update workflow, pipeline, and Lobster migration guides to match current codebase (#8408)

### Tests

- Add 33-test suite for workflow/pipeline CRUD tools covering create, update, delete, export, type filtering, and error paths (#8402)

---

## [0.2.17] - 2026-02-15

### Features

#### Database-Backed Prompt Storage

Migrated prompt templates from filesystem to SQLite database with three-tier scope precedence (project > global > bundled).

- `prompts` table with scope-based precedence (migration 106) (#8352)
- `LocalPromptManager` with CRUD operations and bundled read-only enforcement (#8352)
- `sync_bundled_prompts()` for daemon startup sync from `.md` files (#8352)
- `PromptLoader` refactored to use database as sole runtime source (#8352)
- All 13 consumer files updated to pass `db` to `PromptLoader` (#8352)
- Configuration API routes updated for DB-backed list/detail/override/revert (#8352)
- Export/import updated to read/write from database (#8352)
- Filesystem prompt copying removed from installer (#8352)
- Shared `is_dev_mode()` utility added (#8352)

### Bug Fixes

- **pytest**: Update test expectations for database-backed prompt storage migration (#8353)
- **mypy**: Add None guards and return type annotations in prompt storage and loader (#8354)

### Documentation

- Update `__init__.py` docstring to match pyproject.toml description (#8351)

### Chores

- Bump version to 0.2.17 (#8350)

---

## [0.2.16] - 2026-02-15

### Major Features

#### Memory v5: Qdrant Vector Store + Knowledge Graph (Mem0 Removal)

Complete replacement of the Mem0 dependency with a native Qdrant-based vector store and LLM-powered knowledge graph pipeline.

- VectorStore class wrapping qdrant-client, replacing mem0ai dependency (#8240, #8241)
- Qdrant config fields in MemoryConfig, legacy mem0 fields removed (#8242, #8266)
- MemoryManager rewritten to use VectorStore with renamed methods matching MCP tools (#8244-#8246)
- VectorStore initialized in runner.py (#8247)
- Migration 103 to drop memory_embeddings table (#8248)
- Migration 104 to drop mem0_id column from memories (#8267)
- Removed decay_memories, dropped mem0_client from get_stats, added vector_count (#8249)
- Deleted legacy memory search files and cleaned up imports (#8250)
- generate_json() added to LLM providers for structured output (#8251)
- LLM prompt templates: fact extraction, dedup decision, entity extraction, relationship extraction, delete relations (#8252, #8253, #8257, #8258, #8259)
- Feature configs for memory LLM calls (#8254)
- DedupService for LLM-based memory deduplication, wired as fire-and-forget (#8255, #8256)
- KnowledgeGraphService with entity/relationship extraction (#8261)
- KnowledgeGraphService wired into MemoryManager (#8262)
- Write convenience methods added to Neo4jClient (#8260)
- search_knowledge_graph MCP tool replaces export_memory_graph (#8263)
- Standalone docker-compose.neo4j.yml and installer (#8264)
- CLI: --mem0 replaced with --neo4j (#8265)
- Removed importance field from memory extraction and cleaned up memory-v5 vestiges (#8243, #8284)
- Cleaned up all legacy mem0 imports, comments, and tests (#8268, #8301)

#### Visual Workflow Builder (Web UI)

New drag-and-drop workflow editor built with @xyflow/react.

- workflow_definitions table + bundled YAML import (migration 102) (#8188)
- LocalWorkflowDefinitionManager storage manager (#8189)
- DB-first lookup in WorkflowLoader + Runner wiring (#8190)
- HTTP API routes for workflow definitions CRUD (#8191)
- useWorkflows React data hook (#8192)
- WorkflowsPage list view component + CSS, wired into App.tsx workflows tab (#8193, #8194)
- DB query for list_workflows with filesystem fallback (#8195)
- Workflow templates API for New button (#8196)
- WorkflowBuilder canvas scaffold with toolbar and palette sidebar (#8199)
- Dagre auto-layout and definitionToFlow/flowToDefinition serialization (#8200)
- Shared node types registry and StepNode component (#8201)
- WorkflowPropertyPanel with dynamic form routing (#8205)
- CodeMirror ExpressionEditor for workflow expressions (#8208)
- Edge styling, workflow settings modal, variables/rules/exit condition editors (#8209)
- Save/load cycle for visual workflow builder (#8209)
- Distinct visual node components for workflow builder (#8283)

### Improvements

- background:true workflow action dispatch + transcript title re-synthesis (#8300)
- regex_search Jinja2 filter for MCP output extraction (#8293)
- Mobile chat drawer replacing sidebar on mobile (#8278)
- Click-outside-to-close for ConversationPicker sidebar (#8278)
- Rate limit backoff for embeddings service (#8299)
- License updated to Apache-2.0 in pyproject.toml (#8346)

### Bug Fixes

- Configure D3 force simulation to prevent KG node clumping (#8303)
- Fall back to neo4j_client for graph reads when kg_service unavailable (#8302)
- Add set-titles-string to user session tmux rename (#8297)
- Update tests for async memory manager migration (#8294)
- Web chat title synthesis + add delete chat (#8289)
- Use get_default_provider().generate_text() in pipeline prompt steps (#8290)
- Serialize CallToolResult in pipeline MCP steps (#8288)
- Wire template_engine and tool_proxy_getter into PipelineExecutor (#8287)
- Auto-task workflow ends when session_task is complete (#8280)
- Load session messages from API when switching conversations (#8281)
- Show resume placeholder when switching to sessions without local messages (#8279)
- Update MemoryConfig tests for removed legacy attributes (#8277)
- Keep conversation picker toggle visible on mobile (#8276)
- Use db_session_id in web chat lifecycle events (#8274)
- Drain stale SDK response events after chat interrupt (#8273)
- Lazy-load KnowledgeGraph to prevent crash over HTTP (#8271)
- Allow all hosts in Vite when bound to 0.0.0.0 (#8270)
- Make Vite dev server host configurable for Tailscale access (#8269)
- Reduce flakiness in background action error test (#8342)

### Documentation

- Database-backed prompt storage plan (#8304)

---

## [0.2.15] - 2026-02-15

### Major Features

#### Unified Workflow Engine

- Observer engine with YAML-declared observers and behavior registry (#8000-#8003)
- Built-in behaviors: task_claim_tracking, detect_plan_mode, mcp_call_tracking (#8001, #8002)
- Plugin support for custom observer behaviors (#8005)
- Unified evaluator: single evaluation loop replacing fragmented evaluators (#8084, #8085)
- Named rule definitions with RuleStore (three-tier CRUD, bundled sync, import loading) (#7992-#7995)
- Multi-workflow support: WorkflowInstanceManager, concurrent instances per session (#8078-#8080)
- Session variables: shared state visible across all workflow instances (#8081)
- Scoped variable MCP tools (get/set) (#8088)
- tool_rules field on WorkflowDefinition with lifecycle evaluation (#7998)
- Unified workflow format: lifecycle + step YAMLs migrated to single format (#8092, #8093)
- enabled/priority fields replace type field for workflow distinction (#8082, #8093)
- exit_when shorthand and expression-based exit conditions (#8006, #8007)
- SafeExpressionEvaluator replacing eval() in ConditionEvaluator (#7989, #7990)
- check_rules resolution logic in workflow engine (#7996)
- build_condition_helpers for SafeExpressionEvaluator (#7989)

#### Artifact System Removal

- Complete removal of artifact references from workflows, sessions, LLM, config, web UI, tests, and docs (#8046-#8054)
- Migration to drop artifact tables and update baseline schema (#8052)
- Remove ArtifactHandoffConfig (#8048)
- Remove artifact registration and wiring (#8047)

#### Strangler Fig Decomposition (Wave 3)

- workflow/loader.py → loader_cache.py, loader_discovery.py, loader_validation.py, loader_sync.py (#8155-#8158)
- workflow/engine.py → engine_models.py, engine_context.py, engine_transitions.py, engine_activation.py (#8163-#8166)
- memory/manager.py → services/embeddings.py, services/mem0_sync.py, services/graph.py, services/maintenance.py (#8159-#8162)
- cli/installers/shared.py → installers/mcp_config.py, skill_install.py, ide_config.py (#8167-#8169)
- runner.py → runner_models.py, runner_tracking.py, runner_queries.py (#8170-#8172)
- Remove re-exports from loader.py, engine.py, shared.py, runner.py — canonical imports only (#8175-#8179)

#### Config System

- DB-first config resolution — store config in SQLite instead of YAML (#8098)
- $secret:NAME config pattern for secrets-store-only resolution (#8071)
- Secrets store priority: secrets store first, env vars as fallback (#8070)
- Config write isolation + lightweight health endpoint (#8072)
- gobby-config MCP server for agent config access (#8141)

#### Terminal + Tmux

- Consolidated terminal spawners to tmux-only (#8063)
- Tmux window rename after title synthesis (#8114)
- TmuxPaneMonitor for detecting dead panes (#8062)
- Permanent set-titles-string and IDE terminal title auto-config (#8122)
- Show terminal title instead of tmux pane ID (#8149)
- Terminal rename via double-click (#8027)

### Improvements

- Async Mem0 queueing with background sync (#8145)
- Configurable mem0 client timeout, increased default to 90s (#8105, #8107)
- Skill usage tracking in get_skill() MCP handler (#8121)
- Skills-used tracking in session stats (#7982)
- Provider-dependent model selection in agent definitions (#7973)
- Running agents tracking on agents page (#7971)
- spawn_session and activate_workflow pipeline step types (#8091)
- result_variable and failure handling for run_pipeline action (#8090)
- Task status approved → review_approved + Gantt scheduling fields (#8135)
- Web UI accessible over Tailscale (#8212)
- Auto-start Vite dev server on daemon startup (#8133)
- File editor: save/cancel with confirmation, undo/redo (#8025)
- Agent definition editing from UI (#8028)
- Needs Review + In Review overview cards for tasks and memory (#8029, #8060)
- Standardized sidebar widths via CSS variable (#8020)
- Consolidate hook integration call sites (#8086)
- Standardize args → arguments in MCP layer (#8056)
- Remove hardcoded model aliases and resolve_model_id (#8185)
- Remove redundant context injection (progressive discovery + blind memory inject) (#8123)
- Replace skill list injection with discovery guide skill (#8118)
- Multi-workflow MCP activate/end workflow support (#8087)
- Workflow status query updated for multi-workflow (#8089)
- Session variables override priority in lifecycle evaluator (#8217)
- Merge session_variables into lifecycle evaluator context (#8214)
- Recently Done filter applies 24h cutoff (#8019)
- Remove approved from Recently Done — not a completed status (#8059)
- Improve scope toggle contrast and readability (#8021)
- Knowledge graph idle animation with manual camera rotation (#7976)

### Bug Fixes

- Baseline schema out of sync with BASELINE_VERSION + migration guard rejects valid DBs (#8137)
- Phase 2 config reload drops YAML settings + e2e test env leak (#8136)
- Port isolation for e2e tests + daemon startup cleanup (#8125)
- Revert _clear_port() — kills production daemon during e2e tests (#8131)
- Mypy arg-type errors in runner.py + suppress bandit B105 (#8138)
- Pre-push scripts missing -c pyproject.toml for bandit (#8139)
- Stale model default in TaskValidationConfig (#8144)
- Mem0 Docker setup — correct image, env vars, and secret injection (#8095, #8096)
- Resolve API keys from config before os.environ fallback (#8075)
- YAML observer type coercion, cache BehaviorRegistry, stale comments (#8065)
- Voice UI availability gating + config save persistence (#8064)
- AST evaluator compatibility for lifecycle YAML expressions (#7991)
- Guard against push-to-talk EOF error on short recordings (#8148)
- Show mem0 status in gobby start/restart output (#8130)
- Enable set-titles so tmux window rename propagates to terminal emulator (#8117)
- Replace curl healthcheck with python urllib in mem0 docker-compose (#8116)
- Reduce daemon log noise from five recurring error/warning sources (#8109)
- Memory page 2D graph flash and animation label disappearance (#8097)
- Prevent animation toggle from rebuilding graph nodes (#8099)
- Support space syntax for /gobby skill routing (#8069)
- Worktree test patches and memory session_id FK constraint (#8058, #8061)
- Eliminate all type: ignore comments across codebase (#8237)
- Align 37 failing tests with workflow enabled/type refactor (#8234)
- Use Protocol to properly type loader_sync.py mixin (#8236)
- Remove bad opus model alias and strip CLAUDECODE env var (#8183)
- Resolve 8 mypy errors across 4 files (#8129)
- Multiple rounds of CodeRabbit review fixes (#8101, #8104, #8110, #8112, #8113, #8215, #8216, #8220, #8221, #8225)

### Security

- Ignore CVE-2025-69872 in pip-audit (diskcache, no fix available) (#8181)

### Documentation

- Memory v5 plan (#8219)
- Strangler fig decomposition wave 2 plan (#8152)
- Workflow UI plan review and update (#8154)
- Party system v2 design + plan cleanup (#8150)
- Unified workflow architecture plan with implementation phases (#8066, #8067)
- Remove artifact references from documentation (#8054)
- Remove meeseeks reference from workflows skill (#8057)

---

## [0.2.14] - 2026-02-11

### Major Features

#### Web UI — Tasks Page

- Kanban board with 6-column status mapping, drag-and-drop between columns, swimlanes, priority board (#7548, #7551, #7573, #7572, #7574, #7553, #7552)
- Task tree view with react-arborist, search filtering, expand/collapse controls, drag-and-drop re-parenting (#7555, #7557, #7558, #7593)
- Dependency graph visualization using SVG and dagre layout (#7595)
- Gantt chart view with timeline, dependency arrows, drag-to-reschedule (#7575, #7576)
- Task detail slide-in panel with metadata, status actions, dependencies, validation (#7541-#7544)
- Task creation form with context-aware defaults, quick capture via Cmd+K (#7545, #7547, #7546)
- Assignee management with picker and joint ownership (#7589)
- Threaded comments with @mentions (#7590)
- Task handoff flow between humans and agents (#7592)
- Per-task cost/token tracking, result area, linked memories (#7577, #7580, #7581)
- Oversight mode selector, escalation/de-escalation views (#7568-#7571)
- Reasoning timeline, action feed, raw trace view, session transcript viewer (#7564-#7567)
- Activity pulse indicator, risk badges, capability scope, audit log (#7563, #7585, #7586, #7587)
- Overview cards, status strip, WebSocket event subscription (#7560-#7562)
- Role-based default views, per-task permission overrides (#7591, #7588)
- Task clone capability (#7583)
- Shared TaskBadges components (#7540)

#### Web UI — Memory Page

- Memory page with table, filters, form, detail components (#7481-#7486)
- Knowledge graph visualization — Neo4j 3D force-directed graph (#7952, #7955)
- Memory correction UI with inline edit and pin toggle (#7582)
- Learning-from-feedback confirmation preview (#7584)
- Graph view redesign with grid layout for disconnected nodes (#7680, #7682)
- Reorder memory views — knowledge first, list last (#7954)

#### Web UI — Sessions & Chat

- Session lineage tree view (#7457)
- On-demand AI summary generation (#7456)
- Rich session transcript component (#7455)
- Claude SDK web chat backend (#7304, #7305)
- Thinking indicator and slash commands (#7313)
- Mid-conversation model switching + dynamic model list (#7315)
- AskUserQuestion interactive UI with selection/submit (#7331, #7332, #7366-#7372)
- Bidirectional voice chat (#7961)
- Chat page split from sessions (#7493)
- Session list sidebar (#7440)

#### Web UI — Other Pages

- Cron Jobs page with two-panel layout (#7634-#7638)
- Configuration page with secrets, prompts, raw YAML (#7985)
- Skills page with CRUD, hub browsing, safety scanning (#7984)
- Unified Projects page replacing Files + Coming Soon (#7983)
- DB-backed agent registry + configuration catalog UI (#7959)
- Dashboard menu item, sidebar navigation, hamburger menu (#7406, #7408, #7437, #7500-#7502)
- File browser/viewer/editor (#7415)
- Tmux terminal session management with PTY relay (#7357)

#### Mem0 Integration

- Async Mem0 REST client (#7468)
- Docker-compose bundle for mem0 services (#7470)
- CLI install/uninstall --mem0 commands (#7471)
- Mem0 lifecycle utilities (#7473)
- Dual-mode MemoryManager operation (#7474)
- --mem0 flag for daemon commands (#7475)
- Remove old Mem0Backend, OpenMemory backend, SQLite backend in favor of StorageAdapter (#7476-#7478)

#### Memory Enhancements

- Memory embedding persistence layer and table migration (#7462, #7464)
- Hook embedding generation into CRUD lifecycle (#7466)
- Wire UnifiedSearcher into SearchCoordinator (#7465)
- Configurable search_backend options (#7463)
- Embedding reindex CLI command (#7467)
- Automated memory capture & retrieval in lifecycle workflows (#7962)

#### Cron Scheduler

- Storage foundation and config (#7618-#7624)
- Scheduler engine with executor and runner integration (#7625-#7627)
- CLI, HTTP, and MCP interfaces (#7628-#7633)

#### Coordinator Pipeline & Orchestration

- Coordinator pipeline + developer/QA step workflows (#7412)
- Dry-run parameter for orchestrate_ready_tasks (#7393, #7394)
- Sequential and parallel orchestrator integration tests (#7390, #7391)
- Failure scenario tests (#7392)
- Atomic slot reservation and list updates (#7382, #7383)
- Cleanup_environment for partial failure recovery (#7380)
- Restore original branch on merge failure (#7379)
- Configurable stuck_timeout workflow variable (#7387)
- Pre-register agent in RunningAgentRegistry before spawn (#7386)

#### Agent & Workflow Enhancements

- DB-backed agent registry with prompt fields and YAML export (#7959, #8008)
- Automatic interactive/autonomous mode via tmux focus (#7685)
- Auto terminal detection prefers tmux when installed (#7353)
- Tmux promoted to first-class agent spawning module (#7350)
- Skill slash command system rework (#7318)
- Generic command_pattern matching in block_tools + require_uv enforcement (#7314)
- Agent-type-aware skill discovery and injection (#7613-#7616)
- Headless lifecycle for web UI chat agent (#7507)
- Gobby-plugins internal MCP server (#7454)
- Personal workspace fallbacks + project filter for tasks (#7445)
- Skill profile replaced with typed SkillProfileConfig model (#7701)

#### Artifact System Enhancements (deprecated in 0.2.15)

- ArtifactsPage with sidebar and detail layout (#7610)
- Artifact type icons and badge styling (#7611)
- useArtifacts React hook (#7609)
- REST API router for artifacts (#7608)
- Write MCP tools, tag CRUD, title/task_id columns (#7597-#7605)
- Enhanced auto-capture with task inference and title generation (#7605)
- Export artifact CLI command (#7607)
- Diff and plan artifact types in classifier (#7604)

#### Code Decomposition (Strangler Fig Round 2)

- websocket.py to websocket/ package (auth, chat, handlers, broadcast) (#7100-#7104)
- claude.py to claude_models.py, claude_cli.py, claude_streaming.py (#7096-#7099)
- skills.py to metadata.py, scaffold.py, formatting.py (#7091-#7093)
- sessions.py to session_models.py, session_resolution.py, session_lifecycle.py (#7094-#7096)
- hook_manager.py to factory.py, session_lookup.py, event_enrichment.py (#7105-#7107)
- Orchestration tools extracted to standalone gobby-orchestration server (#7354)
- Standardize server to server_name across MCP proxy layer (#7355)

### Improvements

- Session activity stats: commits, tasks, memories, artifacts (#7661)
- Improve compact & session-end summary prompts (#7987)
- Coerce string booleans in set_variable (#7965)
- Plan mode detection moved from engine to YAML workflow actions (#7347)
- Replace memory extraction gate with soft suggestion (#7438, #7439)
- Lazy-loaded MCP servers show as pending instead of disconnected (#7302, #7303)
- Skip context injection on /resume (#7310)
- Use project root as cwd for ChatSession in dev mode (#7309)
- Simplify task statuses from 8 to 6 (#7674)
- Reset had_edits after close_task with linked commit (#7907)
- Remove old discovering-tools skill (#7654)
- Add orphan cleanup to spawn_ui_server (#7652)
- Use relative URLs in web UI for Tailscale remote access (#7651)
- Kanban column renames: Done to Approved, Closed consolidation (#7645-#7649)
- Remove dead GitHub/Linear MCP tool wrappers (#7352)
- Add GitHub/Linear/playwright as default proxied MCP servers (#7410)
- SDK-first fallback for session summaries (#7957)
- Paginated embeddings and migration transactions (#7770-#7773)
- Animate knowledge graph when idle (#7976)

### Bug Fixes

- Resolve 60+ pytest failures and 90+ static analysis issues (ruff, mypy, bandit, tsc) across multiple stabilization passes (#7656, #7658, #7679, #8010, #8011)
- Graph animation toggle placement and label preservation (#8023)
- Data bugs and UI polish from Drawbridge review (#8037)
- RegistryContext.resolve_project_filter references self.db instead of self.task_manager.db (#7988)
- Pass source_session_id in MCP create_memory tool (#7981)
- Resolve invalid model ID claude-haiku-4-5 for Anthropic API (#7684)
- MCP tool args not coerced to declared schema types (#7430)
- InternalToolRegistry schema generation broken by `from __future__ import annotations` (#7418)
- Prevent save_config from writing test paths to production config (#7505)
- Handle string tool_input in block_tools (#7345)
- Make migration 83 idempotent for deleted_at column (#7446)
- Keep BASELINE_VERSION at 81 for existing databases (#7442)
- Replace crypto.randomUUID() with fallback for non-secure contexts (#7307)
- 100+ web UI fixes: ARIA attributes, AbortController cleanup, keyboard navigation, error states, defensive JSON parsing, accessibility improvements

### Security

- Pin cryptography>=46.0.5 for CVE-2026-26007 (#7676)
- Nosec B104 for false-positive bandit findings (#7675)
- Resolve bandit security scan findings (#7655)
- Replace assert with runtime guards for bandit B101 (#7348)

### Documentation

- Drawbridge import enhancement plan (#8038)
- CLI auto-detection and model discovery plan (#8012)
- Workflow-engine-rules.md task mapping updates (#8009)
- Artifact system removal plan (#7960)
- Task workflows migration plan (#7416)
- Orchestration guide, replace meeseeks references (#7399, #7400)
- Guiding principles (GUIDING_PRINCIPLES.md) integrated into CLAUDE.md (#7342, #7343)
- Orchestrator production hardening plan (#7339)
- AskUserQuestion web chat plan (#7338, #7344)
- Web-chat-lifecycle plan (#7433)
- Mem0 integration guide, memory guide updates (#7488-#7491)
- Update artifacts guide (#7612)

### Testing

- Rewrite 21 test files for real coverage (78.67% to 82%) (#8040)
- Playwright E2E tests for file editor (#7429)
- Orchestration integration tests: sequential, parallel, failure scenarios (#7389-#7392)
- Extensive test fixture improvements and async mock fixes

### Internal

- Ruff format applied to 15 files
- Remove memu-py integration, switch memory backend to sqlite (#7426)
- Multiple code decomposition refactors (see Major Features)
- Task metadata syncs, dependency updates, deprecation cleanups

## [0.2.13] - 2026-02-08

### Major Features

#### Codex Adapter Enhancements

- Add approval handler to CodexAppServerClient (#6882)
- Add handle_approval_request to CodexAdapter (#6883)
- Add app-server mode routing for Codex hooks (#6885)
- Add context_prefix parameter to start_turn() (#6887)
- Extend translate_from_hook_response with context injection for Codex (#6888)

#### Web UI

- Scaffold web chat UI with React + Vite (#6776)
- Add MCP tool support to web chat + reorganize frontend (#6781)
- Add terminal panel with xterm.js (#6782)
- Add syntax highlighting for code blocks (#6783)
- Persist chat history to localStorage (#6784)
- Add settings panel with font size slider (#6779, #6780)
- Add chat interrupt and send-while-streaming (#7081)
- Add Escape key to stop streaming in chat input (#7113)
- Auto-start web UI with daemon (#7075)
- Fix SPA catch-all to exclude bare path segments (#7127)

#### Pipeline System

- Create PipelineExecutor with exec, prompt, and invoke step types (#6742, #6743, #6744, #6745)
- Add approval gate handling with approve/reject methods (#6746, #6747)
- Add pipeline CLI commands: list, show, run, status, approve, reject, history (#6754-#6758)
- Add pipeline MCP tools: run_pipeline, approve/reject, get_status (#6749-#6752)
- Add pipeline HTTP API endpoints (#6760-#6763)
- Add condition evaluation and template rendering (#6748, #6796)
- Create Lobster format importer with CLI import command (#6768-#6773)
- Support run_pipeline in workflow on_enter/on_exit and lifecycle triggers (#6766, #6767)
- Add WebSocket streaming for pipeline execution (#6798)
- Register gobby-pipelines MCP server in daemon (#6797)
- Add dynamic tool generation for expose_as_tool pipelines (#6716)
- Replace eval() with SafeExpressionEvaluator in pipeline conditions (#6795)

#### Async WorkflowLoader

- Make WorkflowLoader async with aiofiles (#7196)
- Add mtime-based cache invalidation to WorkflowLoader (#7122)

#### Shell Action for Workflows

- Add shell/run action to workflow system (#7020)
- Rename bash action to shell for cross-platform accuracy (#7041)
- Enrich shell action render context with session & project (#7166)

#### Inject Context Action

- Add multi-source inject_context action: skills, task_context, memories (#6642-#6645)
- Support array syntax for multi-source injection (#6646)

#### Handoff Improvements

- Feed structured HandoffContext into LLM summary path (#7171)
- Add get_git_diff_summary for actual code change context (#7170)
- Remove SummaryFileGenerator and add write_file support to generate_handoff (#7184)
- Enhance compact handoff with detailed activity and fixed paths (#6787)

#### Prompt Loader

- Migrate prompts from config.yaml to file-based PromptLoader (#6972)

#### Meeseeks-Box Workflow Redesign

- Redesign meeseeks-box workflow: unify merge/cleanup, remove wait_for_workers (#7269)
- Replace squash merge with regular merge to preserve worker commits (#7275)
- Restore merge_strategy variable with default 'merge' (#7276)

#### Workflow Engine Enhancements

- Add `when` conditional support to `on_enter` actions (#7261)
- Add `status_message` to WorkflowStep for user-visible transition output (#7284)
- Route workflow `call_mcp_tool` through ToolProxyService (#7279)
- Add `resume=True` to `activate_workflow` for step workflows (#6908)
- Add `internal` flag to WorkflowSpec for spawn_agent enforcement (#6908)

#### Agent/Workflow Dry-Run Evaluator

- Add dry-run evaluator for agents and workflows (#7280)

#### Transcript Capture for Non-Claude CLIs

- Add hook-based transcript assembly for Windsurf & Copilot (#7251)
- Fix session transcript capture for non-Claude CLIs (#7248)

#### Progressive Discovery Enforcement

- Enforce progressive discovery flow for MCP tool discovery (#7255)
- Merge discovering-tools skill into MCP instructions (#7254)

### Improvements

- Add pre-existing error triage enforcement to session lifecycle (#7235)
- Add CodeRabbit review report to pre-push-test.sh (#7231)
- Rename agents CLI `start` command to `spawn` (#7217)
- Add resolution_id to merge logger (#7215)
- Make meeseeks-box.yaml isolation-aware (clone, worktree, current) (#7183)
- Make Codex installer project-aware (#7182)
- Make validation max_retries configurable via config.yaml (#7180)
- Add bundled fallbacks, dev-mode symlinks, and resource export/import CLI (#7179)
- Pass model parameter through agent spawn chain (#7051)
- Add --model flag to Codex and Gemini in build_cli_command (#7163, #7067)
- Strip parent terminal env vars from spawned agent processes (#7050)
- Add orchestrator workflow enforcement to spawn_agent (#7041)
- Add project context to workflow engine for dynamic commit tags (#7045)
- Handle server_name='gobby' in tool proxy with auto-resolution (#7155)
- Deterministic auto-execution for step workflow on_enter actions (#7144)
- Increase turn limit to 100 and output token budget to 8000 (#7173)
- Update wait_for_task default timeout to 600s, poll_interval to 30s (#6917)
- Add WezTerm env vars to spawner cleanup list (#7064, #7139)
- Strengthen hook errors to be more directive and prevent LLM from stopping (#7119, #7125)
- Block AskUserQuestion when stop hook gives actionable directive (#7118)
- Add named-agent shorthand pattern to agents skill (#7124)
- Add TemplateRenderer protocol for template_engine type safety (#7157)
- Agent definition terminal supersedes caller/workflow terminal (#7065)
- Unify kill_agent for self and child termination (#6979-#6982)
- Add port validator to UIConfig (#7135)
- Verify UI server process is alive before writing PID file (#7128)
- Agent-driven proactive memory capture (#6661)
- Improve memory extraction prompt to reduce low-quality captures (#6655)
- Clean up dead memory code and enhance proactive memory (#7186)
- Add out_of_repo reason for closing tasks without commits (#6634)
- Block close_task skip_validation when commit is attached (#7062)
- Wipe closed metadata when task is reopened via update_task (#7053)
- Block update_task from closing/claiming tasks (#6825)
- Add activation gate step to work-task-gemini workflow (#6804)
- Skip memory/tool reset on Gemini auto-compress (#6730)
- Dev-mode symlinks for hook dispatcher files (#7190)
- Restore gobby agent context variables in hook dispatchers (#7188)
- Add skill hub registry integration (#6631)
- Add LLM-synthesized descriptions for GitHub collection skills (#6663)
- Remove hook-based skill injection in favor of inject_context (#6649)
- Require `changes_summary` on `close_task` for better change tracking (#7258)
- Allow `reopen_task` to work on any non-open status (#7260)
- Fix always-apply skill injection to include full content (#7245)
- Standardize MCP endpoint response format to 200 + success envelope (#7259)
- Return proper HTTP error codes (400/404/503) from MCP error responses (#7293)
- Add evaluate subcommands to agents and workflows skills (#7282)
- Generalize agent docs to reference any supported coding CLI (#7263, #7264, #7265)

### Bug Fixes

- Fix Cursor parser test to expect newline-joined content blocks (#7296)
- Fix skill_manager not wired to ActionContext in engine and lifecycle evaluator (#7238)
- Fix pre-existing test failures and lint warnings (#7233)
- Fix stale skill cache: sync_bundled_skills now updates changed skills (#7227)
- Fix agent name resolution and remove hardcoded meeseeks refs (#7225)
- Fix mypy type errors in loader.py and lifecycle_evaluator.py (#7224)
- Fix log errors in block_tools templates, artifact IDs, deprecated args, metrics (#7214)
- Fix multi-file issues: concurrency, async safety, type annotations (#7229)
- Fix ruff E402 and bandit B101 errors (#7213)
- Fix CVE-2026-0994 protobuf vulnerability (#7048)
- Fix lifecycle evaluator state race condition with atomic merge_variables (#7162)
- Fix _render_arguments to recursively render dict items in lists (#7160)
- Fix `_handle_self_mode` to allow lifecycle workflow coexistence (#7129)
- Block stop deterministically after tool block (#7131)
- Fix stop hook enforcement fail-open bugs (#7176)
- Fix lifecycle workflow appearing as step workflow in display (#7151)
- Fix streaming caret appearing on extra line break (#7120)
- Fix schema-check error to suggest correct server from unlocked_tools (#7117)
- Await cancelled chat task in disconnect cleanup (#7116)
- Fix file handle leak in spawn_ui_server (#7115)
- Guard deep attribute chain in _compose_session_response (#7083)
- Fix workflow lifecycle and task status handling (#7054, #7056, #7058, #7059)
- Fix kill_agent hook failure by adding get_tool_schema step (#7061)
- Fix out_of_repo bypassing session edit check in close_task (#7057)
- Fix spawn_agent orchestrator check reading from wrong source (#7049)
- Fix premature stop enforcement in workflow engine (#7043)
- Fix mode resolution for default workflow in spawn_agent (#7042)
- Fix on_mcp_success handlers not being processed (#6970)
- Fix workflow engine to deliver on_enter messages during step transitions (#6963)
- Fix Gemini adapter to extract inner MCP server/tool from gobby proxy calls (#6966)
- Fix clone isolation to auto-detect parent's current branch (#6959)
- Fix workflow evaluator to expose variables at top level (#6952)
- Fix workflow auto-transitions not firing after variable detection (#6951, #6936)
- Fix extra_read_paths PosixPath bug in spawn_agent (#6950)
- Fix meeseeks-box mcp_result_is_null transition bug (#6939)
- Fix session summary template rendering - use Jinja2 instead of str.format (#6947)
- Fix close_terminal not closing Gemini sessions (#6940)
- Fix sandbox to allow git operations in worktrees (#6935)
- Fix spawn_agent mode=self to set session_task variable (#6932, #6931, #6928)
- Fix assigned_task_id not persisting after workflow activation (#6808, #6810)
- Fix git_branch not passed to session when spawning workers in worktrees (#6820)
- Fix task ID comparison bugs - refs vs UUIDs (#6792)
- Fix workflow condition evaluation for YAML booleans (#6659)
- Fix PreToolUseInput validation error for before_tool_selection events (#6660)
- Fix memory deduplication bypass by removing project_id from ID generation (#6638)
- Fix memory backup export limit bug (#6635)
- Fix unlocked_tools not persisting when step workflow is active (#6829)
- Fix 7 issues: UI PID persistence, workflow YAML, CancelledError, tests (#7203)
- Fix async blocking, error handling, type hints across 7 files (#7202)
- Fix 10 test failures from async WorkflowLoader conversion (#7200)
- Fix 17 mypy type errors across 12 files (#7199)
- Fix 6 pre-existing test failures (#7197)
- Fix 12 issues across multiple files (#7177)
- Fix 6 of 8 remaining issues across multiple files (#7178)
- Fix meeseeks-box workflow engine bugs (#7240, #7241, #7242)
- Fix Gemini transcript parser crashes with 'list' object has no attribute 'get' (#7285)
- Fix on_transition placement and remove misplaced workflow refs (#7270)
- Fix default_workflow key mismatch in meeseeks agent YAMLs (#7277)
- Fix trailing newline in hook_dispatcher block reason output (#7257)
- Fix wait_for_workers to use blocking wait_for_task (#7266, #7268)
- Fix caplog propagation in state_actions warning test (#7237)
- Address 15 CodeRabbit review issues across 9 files (#7288)
- Resolve 5 mypy errors across engine.py, _session.py, and others (#7289, #7290, #7291, #7292)

### Security

- Fix 3 bandit B110 findings in dry_run.py (#7297)
- Fix CVE-2026-0994 protobuf vulnerability (#7048)
- Validate term_program before pgrep subprocess calls (#7154)
- Validate terminal context values before subprocess calls (#7153)
- Replace eval() with SafeExpressionEvaluator in pipeline conditions (#6795)
- Fix 2 bandit findings (B101, B110) (#7201)
- Add port validator to UIConfig (#7135)
- Replace hardcoded `/tmp` paths with `tempfile.gettempdir()` (#7287)

### Documentation

- Fix inconsistent agent name in meeseeks-e2e-testing.md (#7228)
- Add strangler-fig-decomposition plan for 5 oversized files (#7077)
- Update gobby-agents skill with current tools and patterns (#7046)
- Add pipeline guides and Lobster migration guide (#6772, #6773)
- Document name/variable precedence and add conflict warning (#7161)
- Update meeseeks agents and E2E testing docs (#6914-#6925)
- Fix commit prefix format in GEMINI.md and committing-changes skill (#7286)
- Update CONTRIBUTING.md to match current project state (#7278)
- Document `when` conditional actions and leaf task handling (#7262)
- Update agents skill to document internal workflow enforcement (#7281)

### Internal

- Fix CodeRabbit review suggestions across 7 batches (#7232)
- Set CodeRabbit review profile to assertive (#7230)
- Remove redundant workflow_loader guard in `_handle_self_mode` (#7226)
- Fix 41 code quality nitpicks across source, tests, and config (#7220)
- Remove deprecated parameters, legacy shims, and stale references (#7219)
- Fix stale use_semantic assertion in memory recall test (#7218)
- Fix 8 code quality issues across configs, workflows, and tests (#7216)
- Convert all hook dispatchers from blocking I/O to async (#7185, #7132, #7133)
- Code quality fixes across 14+ files (#7207)
- Add type hints, structured logging, and fix sync wrappers (#7206)
- Refactor session workflow conditional for readability (#7208)
- Multiple extraction/decomposition refactors (#7142, #7143, #7152)
- Shared mock_daemon_config fixture (#7139)
- Remove dead TodoWrite references from summary pipeline (#7168)
- Narrow except clauses in workflow parsing (#7148, #7149)
- Replace confusing self-assignment no-ops with pass (#7137, #7082)
- Clean up stale nosec bandit comments (#7073)
- Delete claiming-tasks skill and merge into MCP instructions (#7252, #7253)
- Add missing progressive discovery tools to all allowed_tools lists (#7273)
- Remove redundant blocked_tools/blocked_mcp_tools from worker workflows (#7271)
- Move spawn_agent/activate_workflow to blocked_mcp_tools (#7272)
- Remove invalid gobby-agents:get_tool_schema from shutdown allowed_mcp_tools (#7274)
- Unblock progressive discovery tools in wait_for_workers step (#7267)
- Add missing mock attributes to test_engine_extended fixture (#7256)
- Session-lifecycle cleanup and test_viz.py (#7239)

## [0.2.12] - 2025-02-05

### Major Features

#### Daemon Watchdog

- Add daemon watchdog for automatic restart on failure (#7034)

### Improvements

- Add success field to all MCP tool responses for consistent API (#7036, #7032, #7024, #7018)
- Add terminal field to AgentDefinition for per-agent terminal override (#7019)
- Configure meeseeks-claude.yaml for Claude+tmux testing (#7021)
- Clear VIRTUAL_ENV in all spawners to avoid uv warnings (#7015)

### Bug Fixes

- Fix Claude terminal spawn to use prepare_terminal_spawn (#7033)
- Fix end_workflow NOT NULL constraint - use __ended__ placeholder (#7031)
- Fix end_workflow preserving lifecycle variables (#7013)
- Fix test_search_skills_no_matches test isolation (#7026)
- Fix meeseeks E2E issues: transcript capture and VIRTUAL_ENV warning (#7012)
- Bump litellm to 1.81.7 to fix async cleanup warning

### Documentation

- Add production-ready workflows plan documentation (#7035)
- Update meeseeks-e2e-testing.md for both Gemini and Claude agents (#7023)
- Fix meeseeks.yaml docstring: worktree → clone (#7016)

### Internal

- Multiple meeseeks E2E test run merges (#7008, #7010)

## [0.2.11] - 2025-02-04

### Improvements

- Add `mode: self` to `spawn_agent` for in-session workflow activation (#6909)
- Make commit task ID format dynamic based on project name (#6904)
- Change task ID format from `[#N]` to `gobby#N` then to `gobby-#N` (#6898, #6902)

### Bug Fixes

- Fix 54 failing tests (#6912)
- Fix mypy no-any-return errors (#6910)
- Fix worktree tools: orphaned records and MCP type coercion (#6905)
- Fix transcript parsing crash when JSON line is not an object (#1)

### Documentation

- Document gobby-projects-v2 plan (#6907)
- Create gobby-plugins internal MCP server plan (#6903)

### Internal

- Improve task lifecycle tool enforcement (#6876, #6877)
- Remove `init_project` from stdio MCP server (#6897)
- Block workflow-restricted tools in MCP `call_tool` (#6896)
- Block 'review' status in `update_task` (#6875)
- Decouple gobby-skills and gobby-artifacts from task_manager (#6873)
- Exclude deprecated workflows from `gobby install` (#6911)

## [0.2.10] - 2025-02-01

### Major Features

#### Multi-CLI Adapter Support

- Add Cursor, Windsurf, and Copilot session support (#6140)
- Implement proper Copilot, Windsurf, and Cursor adapters (#6857-#6860)
- Add auto-installation for Cursor, Windsurf, Copilot (#6867)
- Add hook dispatchers for Cursor, Windsurf, Copilot
- Centralize `machine_id` in base adapter (#6842)

#### Pipeline System

- Add WebSocket streaming for pipeline execution (#6798)
- Register gobby-pipelines MCP server in daemon (#6797)
- Implement template rendering in pipeline `_render_step` (#6796)

#### Agent Improvements

- Add unified agent file with named workflows (#6847)
- Auto-detect current branch as `base_branch` (#6852)
- Load and persist inline workflows from agent definitions (#6849, #6850)
- Handle None name in inline workflow registration (#6848)
- Use `close_terminal` MCP tool for agent shutdown (#6839)
- Validate workflow exists before spawning (#6834)
- Use effective_workflow from agent definition (#6837)

### Bug Fixes

- Fix 76 mypy type errors and pytest collection issue (#6861)
- Fix 27 code quality issues from CodeRabbit review (#6856)
- Add missing `step_variables` column to test mock schema (#6854)
- Fix machine_id test mock paths and E2E workflow setup
- Resolve bandit and pip-audit security issues (#6862)
- Replace CursorAdapter stub with proper hooks implementation (#6863)
- Fix sandbox to pass `GOBBY_MACHINE_ID` env var (#6841)
- Include `~/.gobby/` in sandbox read paths for machine_id access (#6840)
- Allow Tailscale IP access in Vite config (#6843)

### Documentation

- Add Cursor, Windsurf, Copilot to CLI guides (#6868)
- Fix README CLI config to use `gobby install` (#6866)
- Update README with native CLI adapter details (#6865)
- Mark CLI adapters plan as complete (#6864)

### Internal

- Multiple test fixes for production code changes (#6869, #6871)
- Align test suite with production code changes

## [0.2.9] - 2025-01-30

### Improvements

- Skip CI on dev branch pushes - only run full CI on main and PRs (#6615)
- Add `debug_echo_context` toggle to echo additionalContext to terminal (#6606, #6607)
- Add artifact stats to `gobby status` display (#6585)
- Wire up artifact capture in hook manager (#6581)
- Wire up `gobby-artifacts` in internal registry (#1)
- Add `api_key` auth mode to `ClaudeLLMProvider` (#6568)
- Allow task management MCP calls in plan mode (#6592)
- Add trigger-based filtering to Gemini `on_pre_compact` (#6588)
- Add centralized `paths.py` utility for stable path resolution (#6598)

### Bug Fixes

- Fix hook validation order - schema check before commit check (#6614)
- Fix daemon stop/restart timeout by implementing proper shutdown (#6609)
- Fix mypy errors and test failures (#6613, #6605)
- Fix TYPE_CHECKING import and remove test_output.txt (#6610)
- Fix progressive discovery enforcement for `call_tool` (#6576)
- Fix response consistency in `get_tool_schema` (#6586)
- Fix `session_id` resolution, schema nesting, and worker model (#6578)
- Fix return value and exception handling in `_artifacts.py` (#6577)
- Fix TypeBox syntax, add security section, and fix SDK image content (#6575)
- Fix model consistency, error handling, and encoding issues (#6571)
- Fix workflow lifecycle safety and test async generator (#6570)
- Fix context accumulation, db lifecycle, and force parameter issues (#6566)
- Fix security and consistency issues in event handlers and workflow tools (#6556)
- Preserve lifecycle variables when activating step workflows (#6591)
- Fix test for `suggest_next_task` leaf task support (#6590)
- Fix type annotation inconsistency in `resolve_session_task_value` (#6595)
- Fix bandit B110 try-except-pass in `_tool.py` (#6593)
- Fix colon syntax in progressive discovery error message (#6579)
- Remove `os.environ` mutation from `_setup_litellm` (#6584)
- Fix bundled template test paths (#6616)

### Documentation

- Document lifecycle workflow blocking and hook data (#6589)
- Update artifacts docs to use `gobby-artifacts` server (#6580)

### Internal

- Remove service unpacking in HTTPServer, use ServiceContainer (#6611)
- Add `_mcp_db_manager` property and fix hook test (#6612)
- Legacy cleanup, Memory decomposition, and Runner DI
- Remove redundant context from compact handoff (#6608)
- Rename `_types.py` to `_resolution.py` in workflows (#6604)
- Add debug logging for invalid workflow files (#6603)
- Extract pre-created session and response composition helpers (#6602)
- Extract `_prepare_image_data` helper in `claude.py` (#6600)
- Extract `_format_summary_context` helper in `claude.py` (#6599)
- Refactor `end_workflow` to accept loader parameter (#6596)
- Update db docstring to match DatabaseProtocol type annotation (#6594)
- Remove `worker_model` from `auto-task-claude` workflow (#6582)
- Export `EDIT_TOOLS` from `event_handlers` package (#6569)
- Decompose `workflows.py` and `event_handlers.py` packages

## [0.2.8] - 2025-01-29

### Improvements

- Refactored Gemini spawn to use preflight+resume pattern (#6532)
- Applied sandbox config in Gemini terminal spawn (#6534)
- Added `session_ref` to `additionalContext` for hooks (#6546, #6547, #6548)
- Optimized hook metadata token usage with first-hook tracking (#6549)
- Disabled PreCompress hook handling for Gemini (#6533)
- Added database fallback to `kill_agent` for session lookup (#6455)
- `work-task-gemini` workflow now supports tasks without file edits (#6529)
- Excluded `.gobby/` files from `had_edits` tracking (#6541)
- Excluded `.gobby/` files from CI/CD and pre-commit triggers (#6543)
- Standardized `session_id` to accept `#N` format across all MCP tools (#6459)
- Refactored messaging tools to database-primary architecture (#6456)
- Added database fallback to `send_to_parent` for Gemini agents (#6451)
- CLI hooks now copied to worktrees and clones during isolation setup (#6448)
- Added `workflow_name` and `agent_depth` to session metadata cache (#6443)
- Extracted workflow activation into `_auto_activate_workflow` helper (#6441)
- Namespaced `gobby_context` key to avoid silent overwrites (#6438)
- Pass `parent_task_id` to `suggest_next_task` in find_work step (#6444)
- Updated meeseeks model to `gemini-3-pro-preview`

### Bug Fixes

- Fixed memory duplicates, NULL project_id, and JSONL export (#6553)
- Return graceful responses for hook errors instead of HTTP 500 (#6539)
- Fixed session ID vs external ID clarification in context injection (#6536)
- Fixed workflow instructions for Gemini tool calling (#6535)
- Fixed spawn_agent opening two terminal windows on macOS (#6531)
- Fixed template, error handling, and documentation issues (#6544)
- Fixed failing tests in test_cli.py and test_skill_sync.py (#6542)
- Fixed newline corruption in get_current_session references
- Fixed syntax error in session messages coverage test
- Fixed async lock, template conditionals, and workflow transitions (#6450)
- Fixed documentation drift, caching issues, and workflow config errors (#6460)
- Fixed async/blocking issues and code quality problems (#6458)
- Fixed 8 failing tests (#6464)
- Fixed session ID documentation and cleaned up legacy skills (#6478)
- Fixed Gemini spawn test env assertions for explicit validation (#6442)
- Fixed syntax errors in session CRUD tools

### Documentation

- Documented agent lifecycle and shutdown mechanisms (#6540)
- Added Codex app-server hook parity plan (#6552)
- Added personal workspace plan for project-optional tasks (#6545)
- Added remote access implementation plan (#6461)
- Added missing param docs to `register_session` docstring (#6440)

### Internal

- Multiple code quality fixes across files (#6462, #6463, #6465, #6466, #6469, #6470)
- Added pytest markers and test return type hints (#6524)
- Normalized timestamps to include timezone offsets (#6471)
- Replaced f-string logs with structured logging in hook dispatcher and workflow activation (#6439, #6447)
- Added `@pytest.mark.unit` decorator to `TestToolNameNormalization` (#6449)

## [0.2.7] - 2025-01-28

### Major Features

#### Unified Spawn Agent API

- New unified `spawn_agent` MCP tool replacing legacy spawn tools
- `IsolationHandler` abstraction with `CurrentIsolationHandler`, `WorktreeIsolationHandler`, and `CloneIsolationHandler`
- `SpawnExecutor` for unified spawn dispatch across all isolation modes
- `generic.yaml` agent and workflow definitions as reference implementations
- Deprecation warnings added to `spawn_agent_in_worktree`, `spawn_agent_in_clone`, and `start_agent`

#### Agent Sandboxing

- `SandboxConfig` models for agent spawning with network and filesystem controls
- Sandbox resolvers for CLI-specific configuration (Claude, Gemini, Codex)
- Sandbox params in `spawn_agent` MCP tool and `build_cli_command`
- `sandboxed.yaml` example agent demonstrating sandbox configuration
- Integration and unit tests for sandbox functionality

#### Project-Scoped Session References

- Database schema for project-scoped session sequential numbers
- CLI integration for displaying `#N` style session refs
- MCP tools and display updates for session refs
- Migration 77 for session seq_num backfill

#### Database Migration V2 Baseline

- Flattened baseline schema (BASELINE_SCHEMA_V2) for fresh installs
- `use_flattened_baseline` config option (defaults to True)
- `schema_dump.sql` for schema documentation
- Migration documentation updates

### Architecture Refactoring

#### Memory Module Decomposition

- New `ingestion/` package for memory ingestion pipeline
- New `services/` package with `CrossrefService`
- New `search/` package with `SearchCoordinator`
- `MemoryManager` updated as facade for extracted components

#### Session Tools Decomposition

- New `sessions/` package under `mcp_proxy/tools/`
- Extracted `_messages.py`, `_handoff.py`, `_crud.py`, `_commits.py` modules
- Created `_factory.py` for tool registry construction
- Deleted monolithic `session_messages.py`

#### Task Enforcement Decomposition

- New `enforcement/` package under `workflows/`
- Extracted `blocking.py`, `commit_policy.py`, `task_policy.py`, `handlers.py`
- Removed facade pattern in favor of direct imports

#### Codex Adapter Decomposition

- New `codex_impl/` package under `adapters/`
- Extracted `adapter.py`, `client.py`, `types.py`, `protocol.py`
- Removed `codex.py` facade

#### Other Refactoring

- Endpoints decomposition for `tools.py` (discovery, server, execution, registry)
- `ActionExecutor.register_defaults` refactored to use external handlers
- `safe_evaluator.py` module for workflow evaluation
- Extended `git_utils.py` with additional helpers
- Config module cleanup: removed deprecated prompt fields, added prompt_path pattern

### Bug Fixes

- Fixed `delete_task` recursion bug when parent task depends on children (#6366)
- Fixed config tests for `prompt_path` refactor (#6367)
- Fixed `mock_memory_manager.get_related` to use `AsyncMock` (#6368)
- Fixed mypy type errors in 4 files (#6365)
- Fixed pytest failures from config refactor and async/sync mismatches (#6362)
- Fixed task lifecycle tools returning `success: true` on errors (#6197)
- Fixed stop hook to use task ref and single newline (#6165)
- Fixed race conditions, error handling in various modules (#6326)
- Fixed import errors after enforcement refactor (#6347)

### Documentation

- Added `search.md` guide for unified search functionality (#6364)
- Added `configuration.md` guide for daemon configuration (#6363)
- Comprehensive documentation guide updates (#6350-#6361)
- Updated doctor skill with Phase 5 Security Audit section
- Created `usage` skill for token and cost reporting
- Added unified `spawn_agent` API design document
- Added sandboxing documentation
- Added migration documentation updates

### Improvements

- `/gobby` router skill and `/g` alias for quick skill access
- Skill category support (`core`, etc.) with `alwaysApply` frontmatter
- Model extraction from Claude and Gemini transcript messages
- Session message format updated to show Ref before ID
- Meeseeks-box spawn instructions include workflow activation prompt

### Internal

- Multiple code quality fixes across 50+ files
- Removed backward compatibility shims from config and spawn modules
- Cleaned up unused re-exports and deprecated parameters
- Added nosec B110 annotations for intentional exception silencing
- Reorganized plans directory and cleaned deprecated files

## [0.2.6] - 2025-01-26

### Major Features

#### Skills System (Complete Overhaul)

- New `gobby-skills` MCP server with full CRUD operations (`list_skills`, `get_skill`, `search_skills`, `install_skill`, `remove_skill`, `update_skill`)
- `SkillLoader` supporting filesystem, GitHub repos, and ZIP archive imports
- `SkillManager` coordinator with change notification pattern
- `SkillSearch` with TF-IDF backend and hybrid search (TF-IDF + embeddings)
- `EmbeddingProvider` abstraction for semantic search
- Full CLI command group (`gobby skills list/show/install/remove/update/new/validate/doc`)
- YAML frontmatter parser for SKILL.md files per [Agent Skills specification](https://agentskills.io)
- Skill directory structure support (scripts/, references/, assets/)
- Auto-sync bundled skills to database on daemon start
- Core skill injection into session-start hook
- Skill hints in hook error messages

#### Clone-Based Parallel Orchestration

- New `gobby-clones` MCP server for isolated parallel development
- `CloneGitManager` for git clone operations
- `spawn_agent_in_clone` tool for running agents in isolated clones
- `merge_clone` tool with conflict detection
- Clone storage layer with database migration
- Clone CLI commands (`gobby clones list/create/delete`)
- Updated `parallel-orchestrator` and `sequential-orchestrator` workflows

#### Conductor System (Autonomous Orchestration)

- `ConductorLoop` main daemon for autonomous task orchestration
- `TaskMonitor` for stale/blocked task detection
- `AgentWatcher` for stuck agent detection
- `AlertDispatcher` with logging and optional callme integration
- `ConductorConfig` for token budget management
- `SessionTokenTracker` with model column in sessions
- Conductor CLI commands (`gobby conductor start/stop/status`)
- Token metrics in `gobby-metrics` MCP server
- `TokenTracker` using LiteLLM pricing utilities

#### Inter-Agent Communication

- Inter-agent messaging MCP tools
- Blocking wait tools for task completion (`wait_for_task`, `wait_for_tasks`)
- `approve_and_cleanup` orchestration tool
- Handoff payload extended with `active_skills` field
- Session memory extraction workflow action

#### Task System Improvements

- Skill-based task expansion via `/gobby-expand` skill
- New expansion MCP tools replacing legacy `expand_task`
- `expansion_status` field in Task model
- `depends_on` parameter in `create_task`
- Dependency checking in `delete_task`
- Auto-claim task when creating with `session_id`
- Edit history tracking for task enforcement
- Configurable task lifecycle policies via workflow variables
- Lazy evaluation for `session_has_dirty_files` and `task_has_commits`

#### Unified Search

- Unified search abstraction with TF-IDF fallback
- Hybrid search combining TF-IDF and embeddings
- Semantic tool search via `search_tools`
- Automatic re-indexing on skill changes

### Breaking Changes

- __Default ports changed__ from 8765/8766 to 60887/60888 (GOBBY leetspeak)
- __Removed `no_commit_needed`__ escape hatch from `close_task` - commits are now required for tracked file changes
- __Legacy task expansion system removed__ - use skill-based expansion via `/gobby-expand`
- __Deprecated parameters removed__ from `SkillSearch`

### Improvements

- Progressive disclosure via MCP server instructions (`build_gobby_instructions()`)
- Standardized `HTTPException.detail` to dict format
- Auto-enrich MCP execution errors with tool schema
- Improved hook error message formatting for readability
- Block tools action to prevent Claude Code task ID collision
- Plan mode detection from UI-based activation
- Workflow shadowing visibility and error handling
- Priority display in active workflows
- Workflow activation prompt in meeseeks-box spawn instructions
- Agent spawning fixes (task_id resolution and terminal mode)
- Session ID injection into agent context
- Timestamps normalization in tasks.jsonl to RFC 3339 format
- Skill backup logic for existing installations
- CLI status output now shows Skills
- `/gobby` router skill and `/g` alias for quick access
- Top-level `alwaysApply` and `category` support in skill parser and storage

### Bug Fixes

- Fixed task_claimed state not cleared after close_task
- Fixed task_claimed incorrectly cleared on failed close_task
- Fixed premature task claim clearing
- Fixed orphaned tool_results in transcript handling
- Fixed async loop errors in skills and cleanup tests
- Fixed mypy type errors in skills module
- Fixed pytest markers, exit code assertions
- Fixed HTTP error handling, cache pricing, timeouts, and clone deletion
- Fixed MCP errors now properly signaled with isError flag
- Fixed os.close mock in test_spawn_handles_fork_error
- Fixed hook-specific output to only use valid hookEventName values
- Fixed session_id documentation in starting-sessions skill
- Fixed claim_task usage instead of update_task for claiming tasks
- Fixed indexing blocking in index_skills sync wrapper
- Fixed coroutine construction deferred to executor thread in sync search wrapper
- Fixed timezone handling and null safety in conductor monitors
- Fixed uncommitted changes check before requiring justification
- Fixed multiple caplog tests with enable_log_propagation fixture

### Documentation

- Updated ROADMAP.md with current status and planned work
- Added orchestration-v2.md with clone-based parallel agents
- Added comprehensive skills guide
- Added gobby-skills to Internal MCP Servers table
- Added Autonomous Task Orchestration section to CLAUDE.md
- Added Worktree Agent Mode section to GEMINI.md
- Created gobby-clones skill documentation
- Created gobby-merge skill documentation
- Added spawned agent protocol documentation
- Slimmed GEMINI.md and AGENTS.md to match CLAUDE.md structure
- Added skills reference folder for GitHub users
- Added PyPI installation instructions
- Updated error messages to recommend `close_task(commit_sha=...)`

### Testing

- Added E2E tests for autonomous mode and worktree merge
- Added E2E test for token budget throttling
- Added E2E test for parallel clone orchestration
- Added E2E test for sequential review loop
- Added E2E test for inter-agent messaging
- Comprehensive tests for skills install and remove commands
- Fixed 36+ failing tests across the test suite

### Internal

- Removed redundant imports and unused code
- Consolidated LLM calls through `LiteLLMExecutor`
- Changed migration log level from INFO to DEBUG
- Skip CI for docs-only changes
- Added nosec comments to suppress bandit warnings
- Multiple code quality fixes across 50+ files

## [0.2.5] - Previous Release

See git history for changes prior to 0.2.6.
