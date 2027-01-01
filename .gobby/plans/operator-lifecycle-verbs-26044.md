Plan artifact: `.gobby/plans/operator-lifecycle-verbs-26044.md`

# Native operator verbs: daemon lifecycle, datastores and pin authority

**Plan ID:** operator-lifecycle-verbs-26044

## C1 Goal and state
`kind: framing`

Task #26044 (chunk V1A). Source read at `6918deeb66` to `010dc1fe4f`. The task's brief and `docs/port/map-v2.md` (V1A) stay authoritative; this plan splits the rest of the brief into leaves that several seats can build at once.

Goal: every `gobby` command that starts, stops, promotes, backs up or restores the hub runs from Rust, with the Python commands' output, exit codes and refusals. All of it lands dormant. The operator switch is CP-PREDELETE-CUT's commit A.

Already landed under #26044 (24 closed children) and reused as it is:

- the version pins in `crates/gcore/src/version_pins.rs`;
- the promotion core in `crates/gcore/src/installed_set/promotion/`: preflight, staging, signing, swap, stamps, trust checks, generations, and the restore run up to its caller seams;
- `gobby rollback` list, pin, pin extend, unpin, hold set, hold extend, hold status and burn in `crates/gclient/src/command/rollback.rs`.

Missing: `rollback restore` and `rollback hold clear` (both answer "not ported"), and every other verb of the brief. `crates/gdaemon/src/main.rs` has `serve`, `schema` and `transcripts` only.

## C2 Decisions
`kind: framing`

- **D1 Where code runs.** gclient holds no datastore connection (D69). Work that needs the hub or a hub secret runs in a one-shot `gdaemon` subcommand that gclient starts with inherited stdio. gclient never receives a datastore password, with one exception: `hub-backup restore --database-url` takes a URL from the operator, and gclient passes it to gdaemon through the child's environment only, never in its arguments (6.6). Compose's environment is built from hub configuration and secrets (`src/gobby/cli/installers/compose_env.py`), so managed-service start and stop run in gdaemon too.
- **D2 One new library crate.** `crates/gmaint` (`gobby-maintenance`, workspace-private, linked by gdaemon only) holds managed services, PostgreSQL backup, hub backup, pack and datastore changes, about 7K lines of Python in scope. It follows D36's library-crate rule and keeps parallel seats out of gdaemon's own files. Rejected: the same code inside gdaemon, because every leaf would rebuild and share that crate; gobby-core, because it is published and must not gain these dependencies. gmaint reuses gobby-core's promotion and release-identity code and holds no second copy of any policy. The lead approved this crate on 2026-12-25.
- **D3 Slots first.** Leaf 1.1 registers every module, subcommand and crate dependency once. Later leaves fill their own files and touch no shared registry, so they can run in parallel.
- **D4 Dormancy.** gclient reads the operator verbs only when it runs under the program name `gobby`. No install writes that name before S3-NAME and CP-PREDELETE-CUT. Under the name `gclient` its behavior does not change, and the workspace verbs keep their names. The new gdaemon subcommands have no other caller. The program name selects a presentation and keeps the deployment dormant; it is never an authority. A person or a seat can start a gdaemon subcommand directly, so each one enforces its own admission (D11). The lead approved this on 2026-12-25.
- **D5 Existing HTTP helper.** The verbs use `OperatorClient` in `crates/gclient/src/command/operator.rs`, which landed after the brief was written. No second helper `api.rs` is built. Leaf 1.1 adds `OperatorClient::probe` in `operator/probe.rs` for the verbs that ask about the daemon's own state: it tells a refused connection from every other failure, and keeps the bounded JSON of a 503. Its error output already escapes terminal text and hides 5xx bodies.
- **D6 hub-backup is ported as it is.** The map rejects plan #20997's `gbackup` (`docs/port/map-v2.md`, line 3038). Restore covers PostgreSQL and files_home only, and the rehearsal profile target stays.
- **D7 Protected runs.** The check refuses on every answer from a running daemon except a 200 that lists no run, as the brief says. A connection refused by the operating system means that no daemon runs. `--force` interrupts the runs of a valid list. Decision of Josh on 2026-12-29, 7:53 PM Central: `--force` also passes every unknown answer, as in Python, and says that it could not tell whether a protected run is active. Without `--force`, also with `--wait`, every unknown answer refuses and says that the daemon was not stopped and why. This replaces the ruling of the lead on 2026-12-26 and holds for stop and restart. Python's readable 503 (state `unbound` or `sealed`, `opened_worker_live` exactly false) counts as an unknown answer. The source audit of 1.3 found that this answer does not attest the absence of native protected runs; the lead and the security reader confirmed the refusal. The admin-stop fallback of 3.2 is separate and keeps its own handoff guard.
- **D8 Archives.** `tar` is exact-pinned in `crates/gmaint` only (D125), at the newest release that is two weeks old when leaf 1.1 starts. `crates/gcore/src/tar.rs` only reads and stays as it is.
- **D9 Accepted differences.** A difference from a REC-CLI golden is replayed against a fixture copy that names its reason (D84). The parity entries go into the activation commit, never into a leaf. D11's wider admission is one such difference, and a deliberate one.
- **D10 Test safety.** No leaf touches the real `~/.gobby`, a real launchd or systemd unit, production containers or the live hub. Tests use a temporary home, a fake `docker`, `launchctl`, `systemctl` or `tailscale` on PATH, and the isolated test hub.
- **D11 Admission inside gdaemon.** The activation refusal lives once, in `crates/gcore/src/activation.rs`, and both binaries call it. Every one-shot that changes something asks it itself, after it has parsed its arguments and before it opens the hub or docker: `start-proof`, `postgres-admin`, `managed-services`, `postgres-backup`, `datastores`, `hub-backup`, `pack`, `unpack` and `stop-signal`. It refuses a marked seat, and an unmarked caller without the operator credential. `handoff-guard` and `status-read` change nothing and do not ask. Python asks only for start, stop, restart, cutover, rollback restore and hold clear, so for the other commands this is a deliberate tightening (D9). A golden whose home lacks the credential takes a fixture copy.
- **D12 The daemon stays down.** A one-shot that needs a stopped daemon takes the maintenance claim of the shared PID record (1.2) itself and holds it until its last write, so no daemon can start in between. gclient starts the daemon only after that process has ended.
- **D13 Error text of a one-shot.** An error is printed as a fixed class with a fixed text. The text of a pool, driver or PostgreSQL error is not passed on: it can hold the hub address or row values.

## C3 Parallel lanes
`kind: framing`

| Lane | Leaves | Can start after |
| --- | --- | --- |
| Shared ground | 1.1, then 1.2, 1.3, 1.4, 1.5 in parallel | nothing |
| gdaemon one-shots | 2.1, 2.2, 2.3, 2.4, 2.5 | 1.1; 2.2 and 2.4 after 1.3 |
| Lifecycle verbs | 3.1 to 3.6 | 1.2, 1.3, 2.1, 2.2, 4.1 |
| Managed services and datastores | 4.1 to 4.4 | 1.3 |
| Promotion | 5.1, 5.2, 5.3 | 1.3, 3.2, 3.3 |
| Hub backup and pack | 6.1 to 6.8 | 1.1, 1.2 |
| New verbs, docs, gate | 7.1 to 7.4 | 1.1; the gate last |

After 1.1, nine leaves can start at once: 1.2, 1.3, 1.4, 1.5, 2.1, 2.5, 3.1, 6.1 and 7.1. 1.3 then opens 2.2, 2.4 and 4.1, so it goes first. Leaf 2.5 can be built then, but lands only on a cut that the coordinator names. Longest chain: 1.1, 1.3, 4.1, 4.3, 6.2, 6.5, 6.6, 7.4. The column "Can start after" names the first dependencies of a lane; each leaf's heading has its exact list.

## C4 Conditions that the activation inherits
`kind: framing`

Attestation `fb1e8684` and the brief's last section name conditions. Their owners:

- Swap warnings collected before a failed restore reach the caller: 5.2.
- Stored `task_id` and `expires_at` are escaped in refusal texts: 5.2.
- Trusted release identity and both same-version cases, through the operator path: 5.3.
- The `gobby` alias left on a burned gclient after a gclient restore: S3-NAME, outside this plan. 5.2 reports it.
- The trusted bin directory is created before the first native promotion: the installer, V1B (#26045). 5.3 refuses a missing one.
- Owner-only protection on Windows: #27153.
- 2.5 has landed on its named cut before CP-PREDELETE-CUT's commit A, because service starts reach gdaemon directly from then on.
- #27452 has landed before `stop` (3.2) or any verb that calls it goes live: it proves which daemon answers before a signal is sent.

## P1: Shared ground
`kind: framing`

### 1.1 Register the verb, subcommand and crate slots
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `Cargo.toml`
- `Cargo.lock`
- `crates/gmaint/Cargo.toml`
- `crates/gmaint/src/lib.rs`
- `crates/gdaemon/Cargo.toml`
- `crates/gdaemon/src/main.rs::*` — scope-reason: one hidden subcommand variant per one-shot, each calling its own module
- `crates/gdaemon/src/lib.rs::*` — scope-reason: one module line
- `crates/gdaemon/src/oneshot/mod.rs`
- `crates/gdaemon/tests/oneshot_contract.rs`
- `crates/gclient/src/command.rs::*` — scope-reason: module lines and the program-name switch to the operator dispatcher
- `crates/gclient/src/command/operator_dispatch.rs`
- `crates/gclient/src/command/gdaemon_exec.rs`
- `crates/gclient/src/startup.rs::*` — scope-reason: the program name reaches the dispatcher
- `crates/gclient/tests/operator_dispatch.rs`
- `crates/gcore/src/lib.rs::*` — scope-reason: five module lines, for the slots of 1.2, 1.3, 1.4 and 5.1
- `crates/gcore/src/activation.rs`
- `crates/gcore/src/pid_file.rs`
- `crates/gcore/src/dependencies.rs`
- `crates/gcore/src/distribution.rs`
- `crates/gcore/src/landing_freeze.rs`
- `crates/gmaint/src/services.rs`
- `crates/gmaint/src/postgres_backup.rs`
- `crates/gmaint/src/expose.rs`
- `crates/gmaint/src/rotation.rs`
- `crates/gmaint/src/hub_backup.rs`
- `crates/gmaint/src/files_archive.rs`
- `crates/gmaint/src/pack.rs`
- `crates/gdaemon/src/oneshot/handoff_guard.rs`
- `crates/gdaemon/src/oneshot/start_proof.rs`
- `crates/gdaemon/src/oneshot/status_read.rs`
- `crates/gdaemon/src/oneshot/postgres_admin.rs`
- `crates/gdaemon/src/oneshot/managed_services.rs`
- `crates/gdaemon/src/oneshot/postgres_backup.rs`
- `crates/gdaemon/src/oneshot/datastores.rs`
- `crates/gdaemon/src/oneshot/hub_backup.rs`
- `crates/gdaemon/src/oneshot/pack.rs`
- `crates/gclient/src/command/protected_runs.rs`
- `crates/gclient/src/command/postgres_admin.rs`
- `crates/gclient/src/command/schema.rs`
- `crates/gclient/src/command/health.rs`
- `crates/gclient/src/command/daemon_probe.rs`
- `crates/gclient/src/command/stop.rs`
- `crates/gclient/src/command/start.rs`
- `crates/gclient/src/command/restart.rs`
- `crates/gclient/src/command/service.rs`
- `crates/gclient/src/command/status.rs`
- `crates/gclient/src/command/install_assets.rs`
- `crates/gclient/src/command/postgres.rs`
- `crates/gclient/src/command/qdrant.rs`
- `crates/gclient/src/command/postgres_backup.rs`
- `crates/gclient/src/command/datastores.rs`
- `crates/gclient/src/command/cutover.rs`
- `crates/gclient/src/command/hub_backup.rs`
- `crates/gclient/src/command/pack.rs`
- `crates/gclient/src/command/config.rs`
- `crates/gclient/src/command/lease.rs`
- `crates/gclient/src/command/operator.rs::*` — scope-reason: the transport split that the probe needs
- `crates/gclient/src/command/operator/probe.rs`
- `crates/gclient/src/command/rollback.rs::*` — scope-reason: the visibility of one function that the dispatcher shares
- `crates/gcore/Cargo.toml::*` — scope-reason: `num-bigint`, for the PID record of 1.2
- `crates/gclient/tests/suite.rs::*` — scope-reason: registers the test files of all leaves
- `crates/gdaemon/tests/suite.rs::*` — scope-reason: registers the test files of all leaves
- `crates/gcore/tests/suite.rs::*` — scope-reason: registers the test files of all leaves
- `crates/gmaint/tests/suite.rs`

Every later leaf's own test file is created here with one comment line and registered in its suite. That leaf still owns the file.

**Granularity:** every slot file holds only its module comment and, where a dispatcher calls it, one function that refuses. They land together because each belongs to one of four registries, and one owner for the registries is what lets the later leaves run in parallel.

**Research context:**

- `crates/gclient/src/command.rs::dispatch` sends every first argument without a leading dash to the workspace verbs. `rollback`, `rules`, `cron` and the other ported operator verbs are declared as modules and have no caller outside tests. Record entry at `docs/port/record.md` line 9390 says that V1A's dispatcher has yet to land; this leaf lands it.
- New `operator_dispatch.rs`: a table from the first word to a verb function that returns `OperatorOutput`. It holds this chunk's verbs and also the operator verbs already in the tree, and prints Click's unknown-command error for any other word. It runs only when the program's file name is `gobby` (D4). An unfilled slot answers exit 1 with "not ported", as `rollback.rs::not_ported` does.
- New `gdaemon_exec.rs`: resolves gdaemon from the managed binary directory of the promotions (`GOBBY_NATIVE_BIN_DIR`, else `~/.gobby/bin`) and then PATH, whose relative entries it skips (`src/gobby/utils/native_bin.py`, lines 54 to 60), runs it with inherited stdio, and maps a missing binary to exit 3. The child gets no secret in its arguments.
- gdaemon subcommands registered here, hidden from help: `handoff-guard`, `start-proof`, `status-read`, `postgres-admin`, `managed-services`, `postgres-backup`, `datastores`, `hub-backup`, `pack`, `unpack`, and `stop-signal` from #27452. `main` strips `INHERITED_IDENTITY` before any subcommand runs; keep that order. That list holds the agent API token, which is one of the four spawn markers, so `main` records first whether the token was present, as a boolean and never as its value, and passes it to the subcommand's admission (D11).
- `crates/gmaint` is workspace-private like `crates/gprojects/Cargo.toml` (`publish = false`, inherited version). Add `tar` here at its exact pin (D8).
- Checks: `cargo nextest run -p gobby-client operator_dispatch`, `cargo nextest run -p gobby-daemon --test oneshot_contract`, Clippy, formatting, the Windows compile legs.

**Acceptance:**

- 1.1.1 - Under the name `gclient`, every word behaves as before, `status` included. test: `crates/gclient/tests/operator_dispatch.rs::the_client_name_keeps_the_workspace_verbs`.
- 1.1.2 - Under the name `gobby`, a ported verb runs and an unknown word prints Click's usage error with exit 2. test: `crates/gclient/tests/operator_dispatch.rs::the_gobby_name_reads_operator_verbs`.
- 1.1.3 - gdaemon resolves from the managed binary directory first and then PATH, and a missing one exits 3. test: `crates/gclient/tests/operator_dispatch.rs::a_missing_gdaemon_exits_three`.
- 1.1.4 - Each new subcommand is absent from help, opens no database while unfilled, and exits nonzero. test: `crates/gdaemon/tests/oneshot_contract.rs::unfilled_subcommands_refuse_without_a_hub`.
- 1.1.5 - A caller that carries only the agent token still reaches a subcommand as a spawned caller, and the token's value is in no output and no child. test: `crates/gdaemon/tests/oneshot_contract.rs::the_agent_token_marks_a_spawned_caller`.

### 1.2 Share the PID record and the service start reservation (depends: 1.1)
`kind: deliverable`

Category: refactor. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/lifecycle/pid_file.rs::*` — scope-reason: the file becomes a re-export of the moved module
- `crates/gdaemon/src/lifecycle/pid_file/inheritance.rs::*` — scope-reason: moved to gobby-core
- `crates/gdaemon/src/lifecycle/pid_file/platform.rs::*` — scope-reason: moved to gobby-core
- `crates/gcore/src/pid_file.rs`
- `crates/gcore/src/pid_file/inheritance.rs`
- `crates/gcore/src/pid_file/platform.rs`
- `crates/gcore/src/pid_file/record.rs`
- `crates/gcore/tests/pid_file_record.rs`

**Research context:**

- `crates/gdaemon/src/lifecycle/pid_file.rs` (887 lines) holds `probe_daemon_lock`, `reserve_service_start`, `cancel_service_reservation`, `require_maintenance_claim` and `claim_pid_file`. gclient's start, stop and service verbs and `crates/gmaint`'s archive claim need the same record, and neither may depend on gdaemon.
- Move the module unchanged to `crates/gcore/src/pid_file.rs`, and split the record types into `crates/gcore/src/pid_file/record.rs` so that both files stay under the ceiling. gdaemon re-exports the old path, so its callers and tests stay as they are.
- `gobby-core` is published: the moved code embeds nothing outside its own directory.
- The record is shared with live Python. Its bytes, lock order and the 30 second reservation do not change.
- Checks: the existing `pid_file` tests of gdaemon, `backend_supervisor_fixture` and `pid_claim_fixture`, `cargo nextest run -p gobby-core pid_file`, Clippy, the Windows compile legs.

**Acceptance:**

- 1.2.1 - The moved module writes and reads the same record bytes as before. test: `crates/gcore/tests/pid_file_record.rs::record_bytes_are_unchanged`.
- 1.2.2 - A live reservation refuses a second one, and cancelling it admits the next. test: `crates/gcore/tests/pid_file_record.rs::a_live_reservation_refuses_a_second_start`.
- 1.2.3 - gdaemon's callers compile through the old path. file: `crates/gdaemon/src/lifecycle/pid_file.rs`.

### 1.3 Caller admission for daemon-wide operations (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gcore/src/activation.rs`
- `crates/gcore/src/activation/tests.rs`
- `crates/gclient/src/command/protected_runs.rs`
- `crates/gclient/src/command/protected_runs/tests.rs`

**Research context:**

- `src/gobby/releases/activation.py`: `agent_activation_refusal` refuses stop, start, restart, cutover, hold clear and restore for a spawned seat, and for an unmarked caller with no readable operator credential. `spawned_restart_refusal` lets the daemon route decide a seat's restart. No native counterpart exists. The credential path comes from the account's passwd home, not from HOME; `crates/gcore/src/files_home.rs::named_account_home` shows that read.
- `src/gobby/cli/_daemon_protected_runs.py`: `clear_protected_runs` with `--force` and `--wait` (600 seconds at most), `describe_protected_run`, the 3 second request limit, and the one readable 503 of a generation that never opened. D7 is stricter than Python only on that 503: without `--force` it refuses. `--force` with an unknown answer proceeds as in Python.
- `src/gobby/cli/utils_shutdown.py::stop_daemon` never asks the activation refusal, so with a service installed a seat could stop the daemon through `hub-backup`, `pack` or `unpack` (open debt at `docs/port/record.md`, line 7529). Every native caller that stops the daemon calls this admission first.
- Python tests to replay: `tests/releases/test_activation_guard.py`, `tests/releases/test_activation_cleared_environment.py`, `tests/cli/test_daemon_protected_runs.py`. Security read required.

**Acceptance:**

- 1.3.1 - Each operation gives Python's refusal text for a marked seat, and for an unmarked caller without the credential. test: `crates/gcore/src/activation/tests.rs::refusals_match_python`.
- 1.3.2 - A cleared environment does not pass a seat as the operator. test: `crates/gcore/src/activation/tests.rs::a_cleared_environment_still_refuses`.
- 1.3.3 - Without `--force`, a 401, a 500, a malformed 200, a 503 and a timeout from a running daemon refuse the stop; no listener passes. test: `crates/gclient/src/command/protected_runs/tests.rs::only_an_empty_list_admits_a_running_daemon`.
- 1.3.4 - `--wait` admits when the run ends and refuses at its limit, and `--force` names the interrupted runs. test: `crates/gclient/src/command/protected_runs/tests.rs::wait_and_force_match_python`.
- 1.3.5 - With `--force`, the unknown answers of 1.3.3 pass after one message that it could not tell whether a protected run is active. test: `crates/gclient/src/command/protected_runs/tests.rs::force_passes_an_unreadable_list_and_says_so`.
- 1.3.6 - With `--wait`, the unknown answers of 1.3.3 refuse. test: `crates/gclient/src/command/protected_runs/tests.rs::wait_refuses_an_unreadable_list`.
- 1.3.7 - A list that becomes unreadable while `--wait` waits refuses. test: `crates/gclient/src/command/protected_runs/tests.rs::wait_refuses_a_list_that_becomes_unreadable`.

### 1.4 Dependency contracts and the distribution read (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gcore/src/dependencies.rs`
- `crates/gcore/src/dependencies/node_tools.rs`
- `crates/gcore/src/dependencies/ocr.rs`
- `crates/gcore/src/dependencies/impeccable.rs`
- `crates/gcore/src/distribution.rs`
- `crates/gcore/tests/dependency_contracts.rs`

**Research context:**

- Port `src/gobby/utils/dependency_requirements.py`: `collect_dependency_report`, `required_dependency_errors`, git, Node.js, docker compose, SRT, OCR and Impeccable. The Impeccable inspection is in `src/gobby/cli/install_setup_impeccable.py`, lines 385 to 398. V1B's install preflight and provisioning reuse this module.
- The pins already sit in `crates/gcore/src/version_pins.rs` (`IMPECCABLE_RELEASE`, `IMPECCABLE_NODE_MIN_VERSION`, `OCR_PACKAGE`, `OCR_VERSION`, the OCR digests).
- `include_ocr` is set by status only, and start passes `include_srt` false. The OCR check compares package, version and file digests and never runs the tool.
- SRT: the only verifier stays in gdaemon (`crates/gdaemon/src/nodes/agents/sandbox/verify.rs`). The report takes its result from the caller as an optional typed status; none leaves the row out. `status-read` (2.3) supplies it and status renders it.
- Python's own runtime row and refusal are not ported. Native Windows keeps the unsupported text.
- `is_homebrew_distribution` (`src/gobby/install/distribution.py`, line 44) goes into `crates/gcore/src/distribution.rs`.
- Python tests to replay: `tests/utils/test_dependency_requirements.py`, `tests/utils/test_ocr_dependency_status.py`.

**Acceptance:**

- 1.4.1 - Each required dependency missing, too old or not running gives Python's text. test: `crates/gcore/tests/dependency_contracts.rs::required_errors_match_python`.
- 1.4.2 - Impeccable off its pin is refused. test: `crates/gcore/tests/dependency_contracts.rs::impeccable_off_its_pin_is_invalid`.
- 1.4.3 - A changed OCR launcher or binary is reported, and no OCR process starts. test: `crates/gcore/tests/dependency_contracts.rs::ocr_is_checked_without_running_it`.
- 1.4.4 - A probe that hangs is reported as timed out inside its limit. test: `crates/gcore/tests/dependency_contracts.rs::a_hung_probe_times_out`.

### 1.5 Tailscale serve routes and exposure reconcile (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gcore/src/tailscale.rs::*` — scope-reason: one submodule line and shared command helpers become visible to it
- `crates/gcore/src/tailscale/serve.rs`
- `crates/gcore/tests/tailscale_serve.rs`

**Research context:**

- `crates/gcore/src/tailscale.rs` reads the node name only. Port the route half of `src/gobby/ui_exposure.py`: `reconcile_exposures`, `_probe_serve_state`, `_apply_route`, `_remove_route`, `_assert_port_usable`, `_mutation_args` and the best-effort restore. V1B's `ui` verbs reuse it.
- A failure is a value that the caller prints as a warning; it blocks neither the other exposure nor the start.
- The module takes the recorded exposures as input. It reads no configuration.
- Python tests to replay: `tests/test_tailscale_exposure.py`, `tests/test_ui_exposure.py`, with a fake `tailscale` on PATH.

**Acceptance:**

- 1.5.1 - A recorded tailnet UI exposure issues Python's serve command, and an applied route issues none. test: `crates/gcore/tests/tailscale_serve.rs::reconcile_applies_only_missing_routes`.
- 1.5.2 - A port that serves something else is left alone and reported. test: `crates/gcore/tests/tailscale_serve.rs::a_foreign_route_is_never_replaced`.
- 1.5.3 - One failing exposure does not stop the other. test: `crates/gcore/tests/tailscale_serve.rs::a_failed_route_does_not_block_the_next`.

## P2: gdaemon one-shot subcommands
`kind: framing`

### 2.1 gdaemon handoff-guard (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/oneshot/handoff_guard.rs`
- `crates/gdaemon/tests/oneshot_handoff_guard.rs`

**Research context:**

- Reuse `crates/gdaemon/src/admin_lifecycle/handoff_guard.rs::PgHandoffGuard.try_hold` and its release. It holds the lock, reads `set_handoff_pending` markers and ignores one older than 30 minutes.
- Output contract: exit 0 when clear, nonzero with Python's message when blocked (`src/gobby/cli/_daemon_handoffs.py::protect_pending_handoffs`). `--wait` retries once a second up to the 30 minute limit. A failed hub read refuses.
- Callers: cutover, hub-backup, pack, unpack, and stop and restart when the route answers the typed 503, from #27452 on.
- Python tests to replay: `tests/cli/test_daemon_handoffs.py`. Security read required: it decides whether a daemon stop may lose a handoff.

**Acceptance:**

- 2.1.1 - Clear, blocked and expired markers give exit 0, a refusal naming the session, and exit 0. test: `crates/gdaemon/tests/oneshot_handoff_guard.rs::markers_decide_the_exit`.
- 2.1.2 - `--wait` returns once the marker clears. test: `crates/gdaemon/tests/oneshot_handoff_guard.rs::wait_returns_when_the_marker_clears`.
- 2.1.3 - An unreachable hub refuses, and the lock is free after every exit. test: `crates/gdaemon/tests/oneshot_handoff_guard.rs::a_failed_read_refuses_and_frees_the_lock`.

### 2.2 gdaemon start-proof (depends: 1.3)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/lifecycle/start_proof.rs::*` — scope-reason: candidate mode, the checkout pin check and the runner restage join the existing proof
- `crates/gdaemon/src/lifecycle/start_proof/candidate.rs`
- `crates/gdaemon/src/lifecycle/start_proof/restage.rs`
- `crates/gdaemon/src/oneshot/start_proof.rs`
- `crates/gdaemon/tests/oneshot_start_proof.rs`

**Research context:**

- `RustStartProof::prove` already checks the node refusal, the installed set, the schema plan and the SRT runner. Its route caller keeps that behavior exactly; the additions run only when the subcommand asks for them.
- Candidate mode proves a named gdaemon against an expected identity (`src/gobby/cli/daemon_preflight.py::_candidate_identity_refusal` and lines 95 to 143). Cutover and restore use it.
- Pin check: gclient passes the git top level of its working directory. The subcommand compares `src/gobby/storage/schema_expected_identity.json` there with the installed identity (`src/gobby/storage/schema_divergence.py`, lines 251 to 265). With no such file it skips the check.
- Worktree refusal: keep Python's `worktree_daemon_refusal` for start, restart and cutover, with its override variable.
- Restage: port `src/gobby/cli/install_setup_srt.py`, lines 149 to 204, over the bytes that `crates/gdaemon/src/nodes/agents/sandbox/verify.rs` embeds. It runs before the verify and changes only a drifted runner.
- Flags: `--checkout <DIR>`, `--candidate <PATH>` and `--expected-identity <JSON>`, all optional. Exit 0 prints nothing; a refusal prints its text on stderr and exits 1. The unhealthy-service check stays with `managed-services refusal` (4.1).
- The sandbox flags come from the native configuration service over the bootstrap's database URL. A failed read refuses.
- Python also refuses a checkout with uncommitted bundled content, because its startup sync publishes that content. gdaemon publishes only what it embeds, so this proof does not refuse; a test covers that dirty checkout files allow the start. A caller that can publish checkout templates keeps the refusal (lead's ruling, 2026-12-25).
- Python tests to replay: `tests/cli/test_daemon_preflight.py`, `tests/cli/test_restart_build_root_preflight.py`, `tests/cli/test_daemon_set_coherence.py`. Security read required.

**Acceptance:**

- 2.2.1 - A clear proof exits 0, and each refusal exits nonzero with Python's message. test: `crates/gdaemon/tests/oneshot_start_proof.rs::refusals_match_python`.
- 2.2.2 - A candidate whose identity differs from the expected one is refused. test: `crates/gdaemon/tests/oneshot_start_proof.rs::a_candidate_must_match_its_identity`.
- 2.2.3 - A checkout pin that differs refuses, and a directory with no pin file passes that check. test: `crates/gdaemon/tests/oneshot_start_proof.rs::the_checkout_pin_is_compared_when_present`.
- 2.2.4 - A runner-only drift is restaged and then passes. test: `crates/gdaemon/tests/oneshot_start_proof.rs::a_drifted_runner_is_restaged_first`.
- 2.2.5 - The admin restart route's proof neither restages nor reads a checkout. test: `crates/gdaemon/tests/oneshot_start_proof.rs::the_route_proof_is_unchanged`.
- 2.2.6 - A seat, and an unmarked caller without the operator credential, are refused before a restage. test: `crates/gdaemon/tests/oneshot_start_proof.rs::callers_are_admitted_first`.

### 2.3 gdaemon status-read (depends: 1.1, 1.4)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/oneshot/status_read.rs`
- `crates/gdaemon/src/oneshot/status_read/datastores.rs`
- `crates/gdaemon/src/oneshot/status_read/git_hooks.rs`
- `crates/gdaemon/tests/oneshot_status_read.rs`
- `crates/gdaemon/src/nodes/agents/sandbox/verify.rs::*` — scope-reason: one read-only status entry point; the launch verifier stays as it is

**Research context:**

- Read-only. It prints one JSON object with a section per read, and each section carries its own error, so that one failure does not hide the rest: schema heads, git hook drift (`src/gobby/utils/deps.py::get_git_hook_drift`), configured embedding provider and configuration mismatches (`get_configured_embedding_provider`, `check_config_mismatches`), PostgreSQL status (`src/gobby/cli/installers/postgres.py::_postgres_status_from_database`), Qdrant and FalkorDB status (`src/gobby/cli/services.py`), and the recorded UI and MCP exposures for start.
- One more section holds the SRT status, from `verify_srt_installation`, as the typed dependency status of 1.4. It holds no credential and is filled without a hub. The launch verifier creates its lock file and waits for it, so the section uses a read-only entry point beside it: that one opens only an existing lock, does not wait, creates nothing, and prints a fixed class without a path (D13).
- The object's sections are `schema`, `git_hooks`, `embedding_provider`, `config_mismatches`, `postgres`, `qdrant`, `falkordb`, `exposures` and `srt`. A failed one other than `srt` is `{"error": {"class", "message"}}`. The exit code is 0 whenever the object is printed.
- It prints no DSN, password or key. The PostgreSQL section carries host and database only. A section's error is a fixed class (D13). Security read required.
- Callers: status, `postgres status`, `qdrant status`, start's exposure step.
- Python tests to replay: `tests/cli/test_services.py`, `tests/cli/test_falkordb_services.py`, `tests/cli/test_postgres_cli.py`.

**Acceptance:**

- 2.3.1 - Every section matches Python's values on a seeded hub. test: `crates/gdaemon/tests/oneshot_status_read.rs::sections_match_python`.
- 2.3.2 - One failing store leaves the other sections filled. test: `crates/gdaemon/tests/oneshot_status_read.rs::one_failure_keeps_the_other_sections`.
- 2.3.3 - The output holds no credential from the bootstrap or the secret store. test: `crates/gdaemon/tests/oneshot_status_read.rs::no_credential_is_printed`.
- 2.3.4 - The run writes nothing to the hub. test: `crates/gdaemon/tests/oneshot_status_read.rs::the_read_changes_no_row`.
- 2.3.5 - A failed pool and a PostgreSQL error with a DETAIL line each print their class only. test: `crates/gdaemon/tests/oneshot_status_read.rs::errors_are_fixed_classes`.
- 2.3.6 - With an unreachable hub, the SRT section is still filled. test: `crates/gdaemon/tests/oneshot_status_read.rs::srt_needs_no_hub`.

### 2.4 PostgreSQL administration: repair, scoped roles, force-revoke and schema apply (depends: 1.3)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/oneshot/postgres_admin.rs`
- `crates/gdaemon/tests/oneshot_postgres_admin.rs`
- `crates/gclient/src/command/postgres_admin.rs`
- `crates/gclient/src/command/schema.rs`
- `crates/gclient/src/command/postgres_admin/tests.rs`

**Research context:**

- Python: `src/gobby/cli/postgres.py`, `repair_code_index_cmd`, `scoped_roles_cmd`, `force_revoke_run_cmd`, and `src/gobby/cli/schema.py::apply_schema`.
- Reuse `crates/gcode/src/bm25_health/repair.rs::repair`, which is dormant and takes a write fence and an advisory lock, and `crates/gruntime/src/managed/credential.rs` for roles and revocation. `schema apply` runs the existing `gdaemon schema apply`. That existing subcommand has no admission of its own, so only gclient's `schema` verb asks. Whether it should ask too is a separate decision, because tests and the cutover call it directly.
- `force-revoke-run` keeps its confirmation, `--release` and `--yes`.
- Goldens: every `cli_v1a_postgres_repair_code_index`, `cli_v1a_postgres_scoped_roles`, `cli_v1a_postgres_force_revoke_run` and `cli_v1a_schema` case. Harness: `crates/gclient/tests/support/cli_golden.rs`.
- Security read required for the role commands.

**Acceptance:**

- 2.4.1 - The named goldens replay. test: `crates/gclient/src/command/postgres_admin/tests.rs::goldens_replay`.
- 2.4.2 - Repair runs once under its lock and reports the indexes it rebuilt. test: `crates/gdaemon/tests/oneshot_postgres_admin.rs::repair_holds_one_lock`.
- 2.4.3 - Force-revoke ends only the named execution's credential. test: `crates/gdaemon/tests/oneshot_postgres_admin.rs::force_revoke_touches_one_execution`.
- 2.4.4 - A seat, and an unmarked caller without the operator credential, are refused before the hub is opened. test: `crates/gdaemon/tests/oneshot_postgres_admin.rs::callers_are_admitted_first`.
- 2.4.5 - gclient's `schema` verb refuses a seat, and an unmarked caller without the operator credential, before it starts gdaemon. test: `crates/gclient/src/command/postgres_admin/tests.rs::schema_refuses_before_dispatch`.

### 2.5 gdaemon serve refuses an open bootstrap file (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/serve.rs::*` — scope-reason: one module line, and `load_enabled_bootstrap` reads through the checked open
- `crates/gdaemon/src/serve/tests.rs::*` — scope-reason: its bootstrap file gets mode 0600
- `crates/gdaemon/tests/common/gw2_harness.rs::*` — scope-reason: the home that it loads gets a 0600 bootstrap
- `crates/gdaemon/src/serve/bootstrap_mode.rs`
- `crates/gdaemon/tests/bootstrap_mode.rs`
- `crates/gdaemon/tests/cli_contract.rs::*` — scope-reason: its own bootstrap file gets mode 0600
- `crates/gdaemon/tests/front_door.rs::*` — scope-reason: its own bootstrap files get mode 0600
- `crates/gdaemon/tests/node_agents.rs::*` — scope-reason: its own bootstrap file gets mode 0600
- `crates/gdaemon/tests/nodes.rs::*` — scope-reason: its own bootstrap file gets mode 0600
- `crates/gdaemon/tests/run_modes.rs::*` — scope-reason: its own bootstrap files get mode 0600
- `crates/gdaemon/tests/node_support/report_tests.rs::*` — scope-reason: its own bootstrap file gets mode 0600

**Research context:**

- The shared test home in `crates/gtest-support/src/full_daemon/mod.rs` already writes 0600, and so does `tests/e2e/conftest.py`. The six test files above start `gdaemon serve` over a bootstrap that they write themselves. Before landing, search again for such tests, `tests/packaging/test_installed_wheel_ui_smoke.py` included.
- The mode is read from the file that is parsed: `bootstrap_mode.rs` opens the file once, takes the mode from that open handle, reads the text from the same handle and gives it to `parse_hub_database_bootstrap`. No second open by path. A missing file keeps today's defaults.
- Python refuses a `bootstrap.yaml` whose mode is not 0600, off Windows (`src/gobby/config/bootstrap.py`, lines 182 to 183 and 622 to 629). A service start reaches gdaemon directly from commit A on, so gdaemon needs the same refusal and text.
- The shared reader in `crates/gcore/src/bootstrap.rs` stays as it is, so ghook and gcode read as today.
- This leaf changes live behavior as soon as gdaemon is promoted, so it lands only on a cut that the coordinator names (lead's ruling, 2026-12-25).
- The check is for Unix. Owner-only protection on Windows belongs to #27153, and this leaf changes nothing there.
- Evidence before that cut: every supported start (direct, launchd, systemd, restart and node) passes over a bootstrap that the installer wrote, and a read-only look at the live bootstrap's mode is in the receipt, without its content.
- Python tests to replay: `tests/config/test_bootstrap_postgres.py`, lines 404 to 411. Security read required.

**Acceptance:**

- 2.5.1 - A 0644 bootstrap refuses before any socket opens, with Python's text. test: `crates/gdaemon/tests/bootstrap_mode.rs::an_open_bootstrap_refuses_before_the_bind`.
- 2.5.2 - A 0600 bootstrap serves. test: `crates/gdaemon/tests/bootstrap_mode.rs::a_private_bootstrap_serves`.
- 2.5.3 - A file that is swapped at the path after the open changes neither the checked mode nor the parsed text. test: `crates/gdaemon/tests/bootstrap_mode.rs::the_checked_file_is_the_parsed_file`.
- 2.5.4 - Each supported start passes over an installer-written bootstrap. test: `crates/gdaemon/tests/bootstrap_mode.rs::supported_starts_pass`.

## P3: Lifecycle verbs
`kind: framing`

### 3.1 health and the daemon probes (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/health.rs`
- `crates/gclient/src/command/daemon_probe.rs`
- `crates/gclient/src/command/health/tests.rs`

**Research context:**

- Python: `src/gobby/cli/daemon_health.py` (`report_managed_health`, `admission_status_line`, `_echo_degraded_services`) and the polls in `src/gobby/cli/daemon_lifecycle.py` (`_wait_for_daemon_health`, `_wait_for_daemon_unhealthy`) and `src/gobby/cli/daemon_start.py` (`_poll_startup_progress`, `_note_backend_state`, `_native_backend_refusal`).
- `daemon_probe.rs` owns the polls that start, stop and restart share. It prints one waiting line for each backend state that the typed 503 of `crates/gdaemon/src/front_door/health.rs` names, with its target and wait reason, and names the last state on a timeout.
- `gobby start` fails fast on `standby` today, although the lease is Standby for a moment after every bind (`docs/port/record.md`, line 7043). The poll treats a Standby state inside the lease window as waiting.
- Goldens: `cli_v1a_health_not_running`, `cli_v1a_health_unknown_option`. Tests to replay: `tests/cli/test_daemon_health_admission.py`.

**Acceptance:**

- 3.1.1 - The health goldens replay. test: `crates/gclient/src/command/health/tests.rs::goldens_replay`.
- 3.1.2 - Each distinct backend state prints once, and a timeout names the last one. test: `crates/gclient/src/command/health/tests.rs::startup_states_print_once`.
- 3.1.3 - A first Standby answer keeps waiting, and a standby that stays is refused. test: `crates/gclient/src/command/health/tests.rs::the_lease_window_is_not_a_failure`.

### 3.2 stop (depends: 1.2, 1.3, 2.1, 3.1, 3.5, 4.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/stop.rs`
- `crates/gclient/src/command/stop/local.rs`
- `crates/gclient/src/command/stop/tests.rs`

**Research context:**

- Python: `src/gobby/cli/daemon_lifecycle.py::_do_stop`, `_request_admin_stop`, `_admin_stop_outcome`, `_unload_service_job`, `src/gobby/cli/daemon_singleton.py::stop_singleton_gate` and `src/gobby/cli/utils_shutdown.py::stop_daemon`. Options: `--docker`, `--force`, `--wait`, `--terminals`; `--force` with `--wait` is a usage error.
- Order: activation admission (1.3), the singleton gate over the shared record (1.2), protected runs (1.3), then the admin shutdown route. The route answers 409 `handoff_pending`; `--wait` retries each second up to 30 minutes and `--force` passes force.
- The signal fallback comes with #27452. A 503 alone does not prove which process answered, so gclient itself never signals. On any 503 it starts the hidden one-shot `gdaemon stop-signal` with the recorded identity. That process opens one connection, proves that the recorded process owns its server side, repeats the checked request on it, takes the handoff guard, repeats the proof and signals. SIGTERM comes first. SIGKILL follows only after 75 seconds, on the same PID and birth with the guard unchanged. `--force` skips the guard and no part of the proof. `--terminals` refuses the fallback, because a signal stop writes no marker that drains the terminals.
- `stop.rs` exports the stop function that restart, cutover, restore, hub-backup, pack and unpack call. It stops only a process whose identity the record proves.
- The answer of the protected-run check can belong to a daemon that is replaced before the stop. The verb records the daemon's process and generation before admission and requires the same identity when it stops. If it changed, the verb stops nothing and asks again or returns. This holds with `--force` too, and the server's own check without force stays. An address from the environment can point away from the recorded daemon, so a refused connection alone never proves that no daemon runs.
- `Probe::Refused` is a hint only. The probe resolves the host again after the request, and its bind check accepts an unspecified address, or any address where the system allows nonlocal binds. Before a lifecycle decision uses it, pin the resolved addresses to the request and leave an unspecified or unproven target unanswered, with a control for a wildcard and for a changed address. 3.3 needs the singleton record in the same way (readers, 2026-12-25).
- `gdaemon handoff-guard` (2.1) releases its handoff lock before it exits, so its answer would be old when a signal is sent. #27452 owns that race: no handoff can be staged between the successful check and the signal, and the signal reaches the daemon generation that was checked (lead's gate, 2026-12-25). It binds the proof to the connection that was actually accepted. gobby#23322 and gobby#23402 read its design before any code.
- Intended difference from Python, which unloads the service job as part of its stop: this verb first ends the daemon that it admitted, bound to that daemon's identity, and only then calls 3.5's `service_stop`. After a forced end, launchd or systemd may start a new daemon after about 10 seconds. When that daemon takes the singleton first, `service_stop` refuses and the verb reports an incomplete stop. A service-manager failure is never reported as a successful stop (lead's ruling, 2026-12-26). An unknown outcome of the manager's stop leaves 3.5's start hold. This verb's singleton gate cancels an ordinary live reservation as Python does, but it clears that hold only by 3.5's rule.
- A plain stop leaves the terminal host running. `--docker` calls `gdaemon managed-services stop` (4.1).
- Goldens: `cli_v1a_stop_not_running`, `cli_v1a_stop_unknown_option`. Tests to replay: `tests/cli/test_daemon_singleton.py`, `tests/cli/test_lifecycle_daemon_commands.py`. Security read required.

**Granularity:** the gate, the admission, the route and the service stop are one stop with one result, so they stay together. The signal fallback is #27452, because it needs its own design read.

**Acceptance:**

- 3.2.1 - The stop goldens replay. test: `crates/gclient/src/command/stop/tests.rs::goldens_replay`.
- 3.2.2 - A 409 refuses, `--wait` goes on once it clears, and `--force` passes force. test: `crates/gclient/src/command/stop/tests.rs::a_pending_handoff_holds_the_stop`.
- 3.2.3 - A process that the record does not prove is never signalled. test: `crates/gclient/src/command/stop/tests.rs::an_unproven_holder_is_left_alone`.
- 3.2.4 - A 503 starts the one-shot with the recorded identity, with and without `--force`, and its confirmed stop is a stop. test: `crates/gclient/src/command/stop/tests.rs::an_unavailable_daemon_is_stopped_by_the_proven_signal`.
- 3.2.5 - A seat is refused before any request is sent. test: `crates/gclient/src/command/stop/tests.rs::a_seat_sends_nothing`.
- 3.2.6 - A listener that is replaced between the check and the stop is not stopped, with and without `--force`. test: `crates/gclient/src/command/stop/tests.rs::a_replaced_daemon_is_not_stopped`.
- 3.2.7 - Every other answer of the one-shot, and an unreadable one, is a clear error with no second attempt, with and without `--force`. test: `crates/gclient/src/command/stop/tests.rs::a_fallback_without_a_confirmed_stop_is_an_error`.
- 3.2.8 - The service job is stopped only after the admitted daemon has exited. A replacement that takes the singleton after a forced end, and a failing service manager, each give an incomplete stop and a failure exit. test: `crates/gclient/src/command/stop/tests.rs::a_stop_that_leaves_a_daemon_is_incomplete`.

### 3.3 start (depends: 1.2, 1.3, 1.4, 1.5, 2.2, 2.3, 3.1, 3.5, 4.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/start.rs`
- `crates/gclient/src/command/start/direct.rs`
- `crates/gclient/src/command/start/tests.rs`

**Research context:**

- Python: `src/gobby/cli/daemon_start.py::start`, `_start_dependency_errors`, `_launch_direct_runner`, `_reconcile_exposures`, `_show_runtime_output_tail`.
- Refusals, before anything launches: activation, native Windows, the bootstrap read with its 0600 rule, a node, the worktree guard, and one error per missing required dependency (1.4).
- Then managed services through `gdaemon managed-services start` (4.1), and the service path (3.5) or the direct launch of `gdaemon serve`. The environment never carries `GOBBY_BACKEND_COMMAND`. No hub step runs in gclient.
- The parent detaches only after the sidecar record names the child and `gobby.pid` holds its PID (producer contract, `docs/port/record.md`, section V1B). A child that exits after the detach is a failed start.
- A start that follows the caller's own admitted stop skips the activation check, as Python does (`START_AFTER_OWN_STOP`). That is a parameter of the Rust start function; no flag, environment variable or file can set it. The `start` verb always passes false. Security read required.
- After readiness, the exposures come from `gdaemon status-read` and are reconciled (1.5) as warnings.
- Golden: `cli_v1a_start_unknown_option`. Tests to replay: `tests/cli/test_daemon_start_identity.py`, `tests/cli/test_daemon_remote_mode.py`, `tests/cli/test_cli_daemon.py`, lines 603 to 618.

**Acceptance:**

- 3.3.1 - Each refusal gives Python's text and launches nothing. test: `crates/gclient/src/command/start/tests.rs::refusals_launch_nothing`.
- 3.3.2 - A direct start waits for the record and readiness, and its child carries no backend command. test: `crates/gclient/src/command/start/tests.rs::a_direct_start_waits_for_the_record`.
- 3.3.3 - A child that exits early is reported with the log tail and exit 1. test: `crates/gclient/src/command/start/tests.rs::an_early_exit_is_a_failed_start`.
- 3.3.4 - A failing `tailscale` only warns. test: `crates/gclient/src/command/start/tests.rs::a_failed_exposure_only_warns`.
- 3.3.5 - The start golden replays. test: `crates/gclient/src/command/start/tests.rs::goldens_replay`.
- 3.3.6 - No argument and no environment value lets a seat's `start` skip the admission. test: `crates/gclient/src/command/start/tests.rs::only_the_caller_function_skips_admission`.

### 3.4 restart (depends: 3.2, 3.3)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/restart.rs`
- `crates/gclient/src/command/restart/seat.rs`
- `crates/gclient/src/command/restart/tests.rs`

**Research context:**

- Python: `src/gobby/cli/daemon_lifecycle.py::restart`, `_restart_backend`, `_restart_from_spawned_seat`, `_restart_unreachable_reason`, `_spawned_daemon_port`.
- The start half is proved with `gdaemon start-proof` before anything stops. The route restart is tried first. The full stop and start run only when no daemon answers.
- With no worker, the route answers a null `backend_pid`. The verb then waits for startup readiness and for a singleton generation higher than the one it read before the request, because the old daemon can still answer ready. Without both in the time limit it exits 1 and says that the restart was requested but could not be confirmed. An operator without a readable record is refused before the request; a seat sends its request and ends with the same unconfirmed answer.
- On 503 `shutdown_in_progress` the verb refuses, as it does on 200 `already_restarting`. Python goes on to its own full stop there, which `docs/port/record.md`, line 7537, records as wrong.
- A spawned seat signs its request with the key that `crates/gruntime/src/signed.rs` verifies, sends no bearer, runs no local stop or start, and reads no operator bootstrap.
- Golden: `cli_v1a_restart_unknown_option`. Security read required for the signed path.

**Acceptance:**

- 3.4.1 - A failed proof refuses while the daemon keeps running. test: `crates/gclient/src/command/restart/tests.rs::a_failed_proof_stops_nothing`.
- 3.4.2 - A null `backend_pid` ends in readiness under a higher singleton generation, and without one in the time limit in exit 1, requested but could not be confirmed. test: `crates/gclient/src/command/restart/tests.rs::a_restart_without_a_worker_waits_for_readiness`.
- 3.4.3 - A shutdown already in progress refuses. test: `crates/gclient/src/command/restart/tests.rs::a_running_shutdown_refuses`.
- 3.4.4 - A seat sends one signed request, and its bearer never leaves the process. test: `crates/gclient/src/command/restart/tests.rs::a_seat_sends_one_signed_request`.
- 3.4.5 - The restart golden replays. test: `crates/gclient/src/command/restart/tests.rs::goldens_replay`.
- 3.4.6 - A seat without a readable record sends its request once and, on a null `backend_pid`, exits 1 as unconfirmed without calling it a failure. test: `crates/gclient/src/command/restart/tests.rs::a_seat_without_a_readable_record_cannot_confirm_a_restart`.

### 3.5 service (depends: 1.2, 1.3, 1.4)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/service.rs`
- `crates/gclient/src/command/service/unit_text.rs`
- `crates/gclient/src/command/service/launchd.rs`
- `crates/gclient/src/command/service/systemd.rs`
- `crates/gclient/src/command/service/tests.rs`
- `crates/gcore/src/pid_file.rs`
- `crates/gcore/src/pid_file/record.rs`
- `crates/gcore/tests/pid_file_record.rs`
- `docs/port/record.md`

**Research context:**

- Python: `src/gobby/cli/service.py` (install, uninstall, status, enable, disable), `src/gobby/cli/installers/service.py`, `src/gobby/cli/installers/service_linux.py`, `src/gobby/cli/installers/service_common.py`. The Windows file is not ported; native Windows answers start's text.
- The unit is Rust text with the fields of the two templates under `src/gobby/install/shared/services/`. It runs `gdaemon serve` from the resolved gdaemon, named by its absolute path, with the home as working directory and the installing shell's PATH with gdaemon's directory first. It carries no `GOBBY_BACKEND_COMMAND` and names no Python. No uv step runs.
- Install prints no `Python:` or `CLI:` line, names the distribution, and prints that distribution's upgrade line.
- Install and enable reserve the commanded start (1.2). When the service manager never starts the unit, release the reservation; Python leaves it live for 30 seconds (`docs/port/record.md`, line 2664).
- 1.2 has only the operator's unconditional cancellation, which could remove a newer reservation. This leaf adds a cancellation to gobby-core that compares the issued nonce and nonce path with the current reservation under its lock. A mismatch leaves both files untouched. The unconditional cancellation stays.
- Readiness is bound to the issued reservation. The conversion acknowledgement gains one optional field, the nonce of the reservation that it consumed. A start counts as ready only when the acknowledgement carries the issued nonce within the deadline; a missing, wrong or expired one does not. Python's readers ignore the field, and an acknowledgement that Python wrote has none, so it never proves readiness here. The nonce is consumed by then, and it still stays out of Debug output, logs and refusal texts (coordinator's ruling 7f068578, 2026-12-26).
- An unknown stop leaves a durable refusal. When the manager's stop call times out, its client vanishes or its answer cannot be read, the verb turns its held claim into a start hold with no unclaimed interval, and exits nonzero with an incomplete stop. The hold is one record of 1.2 that combines two existing forms: its `state` is `transitioning`, and it carries a reservation whose `age_bound_seconds` never runs out, so elapsed time never ends it. In Rust and in Python the reservation refuses every claim and every new reservation, and the state is read before the reservation, so Python's `gobby stop` refuses and cancels nothing. Python needs no change. The granted additive state is used only if the tests show that this record does not hold. The hold also keeps the PID, birth and generation of the checked daemon. On macOS the recorded boot id is the boot time as local text, so a new time zone or a clock change alters it without a reboot and makes the reservation look stale. Native claims therefore recognise the hold itself and refuse whatever the boot id says (same ruling, and 6577a901).
- The hold has no nonce file. The unit always carries the nonce path, so a daemon that the manager starts would otherwise consume the hold as its own start.
- While the hold stands, every start path refuses, also after the client has exited. Only a later verb clears it, after the manager reports the job settled and the recorded process identity is proven gone. No path may call the unconditional cancellation on it. Python calls that only for a plain live reservation (`src/gobby/cli/daemon_singleton.py`, `stop_singleton_gate`) and for one that it issued itself (`src/gobby/cli/daemon_start.py`).
- Reboot recovery is a separate commit of this leaf, after the first dormant one, with its tests first and 23402's clearance of its design and of the exact commit. The hold gains one optional field, the kernel's boot session id: `kern.bootsessionuuid` on macOS, `/proc/sys/kernel/random/boot_id` on Linux. The hold is cleared only when both ids are valid and differ, the current manager reports no unsettled action on the unit, and the record is still the exact hold that was read. A missing or unreadable id, the formatted boot time and elapsed time never clear it. No new dependency and no second fence. If current Python does not read a hold with the field as before, the writer stops and tells the coordinator (coordinator's ruling 476ba2a2, 2026-12-26).
- The recovery's design names the process that clears the hold when the manager starts the daemon by itself after a reboot, so that the daemon does not stay down until someone runs a verb. Every refusal by a hold says that an earlier stop is not settled and names the command that clears it. After a reboot that command can prove the old identity gone (security read, 2026-12-26).
- Windows has no such id here and keeps an indeterminate hold after a reboot. The port record says so.
- Activation of the native service verbs needs the reboot recovery landed and the coexistence condition below met.
- Coexistence restriction (coordinator's ruling 6577a901, 2026-12-26): Python stays unchanged. The one known way past the hold in Python is a changed boot id, after which its claims take the reservation for stale. This leaf names it in `docs/port/record.md`, and the native service verbs stay inactive while a Python start or stop path can act on a hold. Dormant landing is allowed.
- The accepted commit of 1.2 stays frozen. The shared changes are commits of this leaf, with the agreement of 23479 and 23478, and 23402 and 23418 read their tests first. A counterexample from a real service manager goes to the coordinator. No test calls a real manager.
- Intended difference from Python: install, uninstall and disable refuse while a daemon runs and name `gobby stop`, because Python's versions stop it without the handoff and protected-run checks. Reinstalling the service under a live daemon therefore takes two commands. The PID record and the singleton lock decide, never HTTP, and a malformed record refuses. The check stays in force through the call that changes the service, so no daemon starts in between. enable changes nothing when a daemon already runs. Every verb that changes something takes the activation admission first (lead's ruling, 2026-12-25).
- `service.rs` exports the start, stop and restart calls that 3.2, 3.3 and 3.4 use. The service manager's stop cannot name a daemon, so the exported stop and restart run only after the caller has ended the admitted daemon. They take the singleton maintenance claim before any manager call and hold it through the manager's stop. When a daemon already holds the singleton, they refuse with an error that differs from a manager failure, and call no manager. Restart converts the held claim into its start reservation with no unclaimed interval, and cleans up only that reservation. Every managed start path honors the claim. A manager failure is returned (lead's ruling, 2026-12-26).
- The singleton claim protects only the caller's own home, while the manager goes by service label. Before any manager call that changes something, and again under the claim, the verb therefore compares `GOBBY_HOME` in the unit file and in the loaded job with its own canonical home. A mismatch, an ambiguous unit or an unreadable one refuses with no such call. One read-only manager query is allowed for the comparison. A missing variable passes only at the default home (security read, 2026-12-26).
- Intended difference from Python: `service install --verbose` is still accepted, but `gdaemon serve` has no such flag. The unit is the same as without it. A successful admitted install then prints one fixed line on stderr that says the flag has no effect; stdout and the exit status stay as they are (lead's ruling, 2026-12-26).
- Goldens: every `cli_v1a_service` case; install takes a fixture copy (D9). Test to replay: `tests/cli/test_cli_service.py`. Path values are quoted for XML and for systemd. Security read required.

**Granularity:** launchd and systemd are two managers behind one verb and one unit text. The goldens and the reservation rule are shared, so they stay in one leaf.

**Acceptance:**

- 3.5.1 - The service goldens replay, install through its fixture copy. test: `crates/gclient/src/command/service/tests.rs::goldens_replay`.
- 3.5.2 - Both units run gdaemon by its absolute path, name no Python and carry no backend command. test: `crates/gclient/src/command/service/tests.rs::units_run_gdaemon_only`.
- 3.5.3 - A path with special characters cannot add a unit field. test: `crates/gclient/src/command/service/tests.rs::unit_values_are_quoted`.
- 3.5.4 - A manager that starts nothing leaves no reservation. test: `crates/gclient/src/command/service/tests.rs::a_failed_enable_releases_the_reservation`.
- 3.5.5 - Tests write to temporary unit directories only. test: `crates/gclient/src/command/service/tests.rs::unit_paths_stay_in_the_test_home`.
- 3.5.6 - A reservation that gclient issues at 1800000000.0000067 is expired at 1800000030.0000067, with the features that gclient ships. test: `crates/gclient/src/command/service/tests.rs::a_reservation_expires_exactly`.
- 3.5.7 - A cancellation with the issued nonce removes that reservation, and a newer reservation survives it. test: `crates/gcore/tests/pid_file_record.rs::a_late_cancel_keeps_a_newer_reservation`.
- 3.5.8 - With a live daemon or a malformed record, install, uninstall and disable refuse, name `gobby stop` and make no service-manager call; enable with a live daemon makes none either. test: `crates/gclient/src/command/service/tests.rs::a_live_daemon_is_left_alone`.
- 3.5.9 - A daemon start is refused from the check until the service change is done. test: `crates/gclient/src/command/service/tests.rs::no_daemon_starts_during_a_service_change`.
- 3.5.10 - The exported stop holds the singleton claim through the manager's stop and returns a manager failure. When a daemon holds the singleton, stop and restart refuse and call no manager. test: `crates/gclient/src/command/service/tests.rs::a_service_stop_holds_the_singleton`.
- 3.5.11 - The exported restart turns its claim into the start reservation without an unclaimed interval, and a failed restart removes only that reservation. test: `crates/gclient/src/command/service/tests.rs::a_service_restart_hands_its_claim_to_the_start`.
- 3.5.12 - A unit file or a loaded job that names another home, an unreadable unit, and a unit without `GOBBY_HOME` outside the default home each refuse every verb that changes something, before the claim and again under it, with no manager call but the one query. test: `crates/gclient/src/command/service/tests.rs::a_service_of_another_home_is_left_alone`.
- 3.5.13 - An install with `--verbose` writes the same unit, stdout and exit status as one without it, and adds one fixed line on stderr. test: `crates/gclient/src/command/service/tests.rs::verbose_install_reports_that_logging_follows_configuration`.
- 3.5.14 - A unit that sets `GOBBY_HOME` twice is refused, even with equal values, with no manager call and the unit unchanged. test: `crates/gclient/src/command/service/tests.rs::an_ambiguous_home_refuses_without_manager_calls`.
- 3.5.15 - A start is ready only with an acknowledgement that carries the issued nonce. A foreign daemon, a replaced, cancelled or expired reservation, and an acknowledgement without the field each fail the launch. test: `crates/gclient/src/command/service/tests.rs::readiness_belongs_to_the_issued_start`.
- 3.5.16 - Python ignores the new field. Against a hold, also one issued long ago, Python's direct claim, service claim, new reservation and stop gate each refuse and leave the record's bytes unchanged. test: `crates/gcore/tests/pid_file_record.rs::python_reads_the_new_record`.
- 3.5.17 - A stop whose client times out or vanishes exits nonzero as incomplete. Every start path, a daemon that carries the unit's nonce path included, then refuses in a new process. test: `crates/gclient/src/command/service/tests.rs::an_unsettled_stop_refuses_every_start`.
- 3.5.18 - A later verb clears the hold only when the manager reports the job settled and the recorded identity is gone; either one alone leaves it, and so do elapsed time and a changed boot id. test: `crates/gclient/src/command/service/tests.rs::a_hold_ends_only_with_settlement_and_identity`.
- 3.5.19 - Reboot recovery: two valid and different boot session ids, a settled manager and an unchanged hold clear it. An equal, missing or unreadable id, an unsettled manager and a hold that was replaced after the read each keep it. test: `crates/gclient/src/command/service/tests.rs::a_proven_reboot_ends_the_hold`.
- 3.5.20 - Python treats a hold with the boot session id as 3.5.16 says. test: `crates/gcore/tests/pid_file_record.rs::python_reads_the_boot_session_field`.
- 3.5.21 - A daemon that the manager starts against a hold is refused with a text that names the unsettled stop and the command that clears it, and after a proven reboot that command clears it. A manager-started daemon also clears the unchanged hold after a proven reboot when the exact launchd GUI job is running with its PID, or systemd reports its PID as MainPID, active/running and no pending job, under the same singleton lock and process checks. test: `crates/gclient/src/command/service/tests.rs::a_hold_names_the_command_that_clears_it`.

### 3.6 status (depends: 1.4, 2.3, 3.1, 3.5)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/status.rs`
- `crates/gclient/src/command/status/probe.rs`
- `crates/gclient/src/command/status/versions.rs`
- `crates/gclient/src/command/status/render.rs`
- `crates/gclient/src/command/status/tests.rs`

**Research context:**

- Python: `src/gobby/cli/daemon_lifecycle.py::status`, `src/gobby/utils/status.py::fetch_rich_status` and `format_status_message`, and the version and hook reads of `src/gobby/utils/deps.py`. The renderer is about 480 lines in Python; `render.rs` is split by section.
- Hub rows come from `gdaemon status-read`. When that fails, print Python's dependency collection failed row.
- Adds the OCR row, and leaves out the Python runtime row (fixture copy, D9). Every value from the daemon or a tool is terminal-escaped.
- Goldens: `cli_v1a_status_not_running`, `cli_v1a_status_unknown_option`. Tests to replay: `tests/cli/test_status.py`, `tests/cli/test_status_listener_inspection.py`, `tests/utils/test_utils_status.py`, `tests/utils/test_utils_status_1.py`.

**Acceptance:**

- 3.6.1 - The status goldens replay. test: `crates/gclient/src/command/status/tests.rs::goldens_replay`.
- 3.6.2 - With no daemon running, the hub rows still print. test: `crates/gclient/src/command/status/tests.rs::a_stopped_daemon_still_shows_hub_rows`.
- 3.6.3 - A failed hub read prints Python's failure row and the rest of the output. test: `crates/gclient/src/command/status/tests.rs::a_failed_hub_read_keeps_the_rest`.
- 3.6.4 - Python's formatting cases match for healthy, degraded and refused daemons. test: `crates/gclient/src/command/status/tests.rs::render_cases_match_python`.

## P4: Managed services and datastores
`kind: framing`

### 4.1 Managed services in gdaemon (depends: 1.3)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/services.rs`
- `crates/gmaint/src/services/environment.rs`
- `crates/gmaint/src/services/compose.rs`
- `crates/gmaint/src/services/lock.rs`
- `crates/gmaint/src/services/docker_guard.rs`
- `crates/gdaemon/src/oneshot/managed_services.rs`
- `crates/gmaint/tests/managed_services.rs`
- `crates/gdaemon/tests/oneshot_admission.rs`

**Research context:**

- Python: `src/gobby/cli/_daemon_services.py`, `src/gobby/cli/installers/compose_env.py`, `src/gobby/cli/installers/managed_services_lock.py`, `src/gobby/cli/installers/docker_guard.py`, `src/gobby/cli/installers/postgres.py::reconcile_unified_compose` and `src/gobby/cli/service_preflight.py`.
- Actions: `start`, `stop`, `refusal` (the unhealthy-service text), and `environment-check`. Passwords go only into the environment of the compose process; they are never printed and never reach an argument.
- The lock file format is shared with Python, so both can hold it during the port. Compose is ended by group on a timeout.
- The docker guard refuses real docker under test protection. Keep it as the only way to a docker process in this crate.
- The compose file comes from gclient's asset copy (4.2), which passes its path. The reconcile keeps a disabled restart policy.
- Tests to replay: `tests/cli/test_daemon_managed_services.py`, `tests/cli/test_service_preflight.py`. Security read required.

**Acceptance:**

- 4.1.1 - Start and stop issue Python's compose commands for each profile set. test: `crates/gmaint/tests/managed_services.rs::compose_commands_match_python`.
- 4.1.2 - A second holder waits and then names the first. test: `crates/gmaint/tests/managed_services.rs::the_lock_names_its_holder`.
- 4.1.3 - No password appears in arguments, output or errors. test: `crates/gmaint/tests/managed_services.rs::passwords_stay_in_the_child_environment`.
- 4.1.4 - Under test protection no real docker process starts. test: `crates/gmaint/tests/managed_services.rs::test_protection_refuses_docker`.
- 4.1.5 - A hung compose run is ended with its children. test: `crates/gmaint/tests/managed_services.rs::a_hung_compose_group_is_ended`.
- 4.1.6 - A seat, and an unmarked caller without the operator credential, that start the subcommand directly are refused before any docker process. test: `crates/gdaemon/tests/oneshot_admission.rs::managed_services_refuse_a_seat`.

### 4.2 postgres and qdrant install and status (depends: 2.3, 4.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/assets/install/docker-compose.services.yml`
- `crates/gclient/assets/install/postgres-pgsearch/Dockerfile`
- `crates/gclient/assets/install/postgres-pgsearch/initdb.d/01-pg_search.sql`
- `crates/gclient/assets/install/postgres-pgsearch/initdb.d/02-pgaudit.sql`
- `crates/gclient/assets/install/postgres-pgsearch/initdb.d/03-pgcrypto.sql`
- `crates/gclient/assets/install/postgres-pgsearch/version.json`
- `crates/gclient/src/command/install_assets.rs`
- `crates/gclient/src/command/postgres.rs`
- `crates/gclient/src/command/qdrant.rs`
- `crates/gclient/src/command/postgres/tests.rs`
- `crates/gmaint/src/services.rs`
- `crates/gdaemon/src/oneshot/managed_services.rs`
- `crates/gmaint/src/services/install.rs`
- `crates/gclient/tests/install_assets.rs`

**Research context:**

- Python: `src/gobby/cli/postgres.py` (install, status), `src/gobby/cli/installers/postgres.py`, `src/gobby/cli/qdrant.py`, `src/gobby/cli/installers/qdrant.py`.
- gclient is published, so it embeds crate-local copies of `src/gobby/data/docker-compose.services.yml` and `src/gobby/data/postgres-pgsearch/`. V1B adds to the same directory. The copies must equal the originals byte for byte.
- gclient writes the assets, then runs `gdaemon managed-services install postgres` or `install qdrant`, which writes the bootstrap defaults, waits for readiness and probes the extensions.
- Docker is refused before the compose file is written. Python writes the file first, after which `qdrant status` reports an install that never happened (`docs/port/record.md`, lines 2650 and 2651). The two install goldens and the status golden take fixture copies.
- Goldens: `cli_v1a_postgres_install`, `cli_v1a_postgres_status`, `cli_v1a_postgres_help`, `cli_v1a_postgres_unknown_subcommand` and every `cli_v1a_qdrant` case. Security read required.

**Acceptance:**

- 4.2.1 - The named goldens replay, with fixture copies for the refused installs. test: `crates/gclient/src/command/postgres/tests.rs::goldens_replay`.
- 4.2.2 - Each asset equals its original. test: `crates/gclient/tests/install_assets.rs::copies_equal_their_originals`.
- 4.2.3 - A refused install writes no file. test: `crates/gclient/src/command/postgres/tests.rs::a_refused_install_writes_nothing`.

### 4.3 postgres backup and restore (depends: 1.2, 4.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/postgres_backup.rs`
- `crates/gmaint/src/postgres_backup/target.rs`
- `crates/gmaint/src/postgres_backup/checksums.rs`
- `crates/gdaemon/src/oneshot/postgres_backup.rs`
- `crates/gclient/src/command/postgres_backup.rs`
- `crates/gclient/src/command/postgres_backup/tests.rs`
- `crates/gmaint/tests/postgres_backup.rs`
- `crates/gdaemon/tests/oneshot_postgres_backup.rs`

**Research context:**

- Python: `src/gobby/cli/postgres_backup.py`. hub-backup and pack reuse `target.rs` and the dump calls.
- Three targets only (`_managed_postgres_container`): the managed production target, the exact `gobby_test` database under `GOBBY_TEST_PROTECT`, and a stack that `GOBBY_HUB_REHEARSAL_PROFILE` names. The default DSN on port 60891 means the production container, so no test may use it (`docs/port/record.md`, line 2657).
- Restore keeps `--clean`, `--yes`, `--allow-unverified`, the checksum check before anything is dropped, the refusal while the daemon runs, and the probes after it. It holds the maintenance claim until its last write (D12).
- A dump and its staging directory are created 0600 and 0700, not changed to that later.
- Goldens: every `cli_v1a_postgres_backup` and `cli_v1a_postgres_restore` case. Tests to replay: `tests/cli/test_postgres_backup.py`. Security read required.

**Acceptance:**

- 4.3.1 - The named goldens replay. test: `crates/gclient/src/command/postgres_backup/tests.rs::goldens_replay`.
- 4.3.2 - Only the three targets resolve, and an unknown DSN refuses. test: `crates/gmaint/tests/postgres_backup.rs::only_named_targets_resolve`.
- 4.3.3 - A changed dump is refused before the database is reset. test: `crates/gmaint/tests/postgres_backup.rs::a_changed_dump_resets_nothing`.
- 4.3.4 - A backup restores into the isolated database with equal probes. test: `crates/gmaint/tests/postgres_backup.rs::a_backup_restores_with_equal_probes`.
- 4.3.5 - A daemon start is refused until the restore's last write is done. test: `crates/gmaint/tests/postgres_backup.rs::no_daemon_starts_during_a_restore`.
- 4.3.6 - A dump is private from its creation. test: `crates/gmaint/tests/postgres_backup.rs::dumps_are_created_private`.
- 4.3.7 - A seat, and an unmarked caller without the operator credential, are refused before the hub or docker is opened. test: `crates/gdaemon/tests/oneshot_postgres_backup.rs::callers_are_admitted_first`.

### 4.4 datastores expose and rotate-password (depends: 4.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/expose.rs`
- `crates/gmaint/src/rotation.rs`
- `crates/gmaint/src/rotation/observe.rs`
- `crates/gdaemon/src/oneshot/datastores.rs`
- `crates/gclient/src/command/datastores.rs`
- `crates/gclient/src/command/datastores/tests.rs`
- `crates/gmaint/tests/expose.rs`
- `crates/gmaint/tests/rotation.rs`
- `crates/gdaemon/tests/oneshot_datastores.rs`

**Granularity:** two commands, one leaf. Both fill the same one-shot, verb and test files, so two writers could not work on them at once. The coordinator accepted the merge on 2026-12-25.

**Research context:**

- Python: `src/gobby/cli/datastores.py::expose_datastores`, `validate_bind_address`, `validate_published_host`, `_snapshot_compose_running`, `_restore_compose_state`, `_commit_shared_endpoints`.
- The bind address must be one of this host's Tailscale addresses. On a failure the earlier compose state and environment come back, and the shared endpoints are committed last.
- Goldens: every `cli_v1a_datastores_expose` case, `cli_v1a_datastores_help`, `cli_v1a_datastores_unknown_subcommand`. Test to replay: `tests/cli/test_datastores_expose.py`. Security read required.

datastores rotate-password (section 4.5 until 2026-12-25):

- Python: `src/gobby/cli/datastores.py::_rotate_postgres_password_locked`, `_observe_hub_alter`, `_finalize_postgres_rotation`, `_rotate_falkordb_password`.
- `ALTER ROLE` carries a SCRAM verifier made on the client, as Python does (`encrypt_password`), so the clear password never reaches the server log.
- The pending record is written at 0600 and synced to disk before the ALTER is sent.
- When the ALTER's answer is lost, the rotation tests which password works and never guesses. The new password is stored so that a crash at any point leaves one working credential on disk.
- Error text names the failure class only (`_rotation_failure_detail`). No password or DSN is printed.
- Golden: `cli_v1a_datastores_rotate_password_unknown_service`. Test to replay: `tests/cli/test_datastores_rotate_password.py`. Security read required.

**Acceptance:**

- 4.4.1 - The named goldens replay. test: `crates/gclient/src/command/datastores/tests.rs::expose_goldens_replay`.
- 4.4.2 - A public or foreign address is refused. test: `crates/gmaint/tests/expose.rs::only_a_tailscale_address_is_bound`.
- 4.4.3 - A failure at each step restores the earlier state. test: `crates/gmaint/tests/expose.rs::a_failure_restores_the_services`.
- 4.4.4 - For both `datastores` actions, a seat and an unmarked caller without the operator credential are refused before the hub or docker is opened. test: `crates/gdaemon/tests/oneshot_datastores.rs::callers_are_admitted_first`.
- 4.4.5 - After a stop at each step, one credential on disk opens the hub. test: `crates/gmaint/tests/rotation.rs::every_crash_point_keeps_a_working_credential`.
- 4.4.6 - A lost ALTER answer is settled by observation. test: `crates/gmaint/tests/rotation.rs::a_lost_answer_is_observed`.
- 4.4.7 - No output holds either password. test: `crates/gmaint/tests/rotation.rs::passwords_are_never_printed`.
- 4.4.8 - The rotate-password golden replays. test: `crates/gclient/src/command/datastores/tests.rs::rotate_golden_replays`.
- 4.4.9 - The statement text holds a SCRAM verifier and not the password. test: `crates/gmaint/tests/rotation.rs::the_statement_carries_a_verifier`.
- 4.4.10 - The pending record exists at 0600 before the ALTER is sent. test: `crates/gmaint/tests/rotation.rs::the_pending_record_comes_first`.

## P5: Promotion
`kind: framing`

### 5.1 rollback hold clear and the shared landing freeze (depends: 1.3)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gtasks/src/landing_freeze.rs::*` — scope-reason: the file becomes a re-export of the moved module
- `crates/gcore/src/landing_freeze.rs`
- `crates/gclient/src/command/rollback.rs::*` — scope-reason: `hold clear` calls its module, and `restore` gets its call site
- `crates/gclient/src/command/rollback/restore.rs`
- `crates/gclient/src/command/rollback/hold_clear.rs`
- `crates/gclient/src/command/rollback/hold_clear_tests.rs`
- `crates/gclient/src/command/rollback/tests.rs::unported_commands_refuse_until_their_pair_lands`

**Research context:**

- `crates/gclient/src/command/rollback.rs` answers "not ported" for `hold clear` (line 329) and `restore` (line 272).
- Python: `src/gobby/cli/rollback.py::_hold_clear`. It clears the hold, then the freeze of the checkout named by `--path`, but only a freeze that is bound to a task. A seat is refused with the text of `spawned_hold_clear_refusal`.
- `crates/gtasks/src/landing_freeze.rs` (127 lines) owns the freeze file. gclient may depend on gobby-core only, so the file code moves there and gtasks re-exports it. The file format does not change.
- `restore.rs` is created here as a slot that still answers "not ported"; 5.2 fills it.
- `unported_commands_refuse_until_their_pair_lands` loses only its `hold clear` assertion, whose coverage moves to `hold_clear_tests.rs`. It keeps its `restore` assertion.
- Goldens: `cli_v1a_rollback_hold_clear`, `cli_v1a_rollback_hold_clear_missing_path`. Security read required.

**Acceptance:**

- 5.1.1 - The two goldens replay. test: `crates/gclient/src/command/rollback/hold_clear_tests.rs::goldens_replay`.
- 5.1.2 - An unbound freeze stays, and a bound one is cleared with its reason. test: `crates/gclient/src/command/rollback/hold_clear_tests.rs::only_a_bound_freeze_is_cleared`.
- 5.1.3 - A hold and a freeze that Python wrote are cleared. test: `crates/gclient/src/command/rollback/hold_clear_tests.rs::python_written_records_are_read`.

### 5.2 rollback restore (depends: 2.1, 2.2, 3.2, 3.3, 5.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/rollback/restore.rs`
- `crates/gclient/src/command/rollback/restore_tests.rs`
- `crates/gclient/src/command/rollback/tests.rs::unported_commands_refuse_until_their_pair_lands`
- `crates/gcore/src/installed_set/promotion/restore/execute.rs::*` — scope-reason: a failed restore returns the warnings that it collected

**Research context:**

- `crates/gcore/src/installed_set/promotion/restore/run.rs::run_restore` takes four caller functions: the start refusal, the stop, the target check and the start. Wire them to `gdaemon start-proof` in candidate mode, 3.2's stop and 3.3's start.
- Python: `src/gobby/cli/rollback.py::_restore` and `_report_outcome`. Options: `--bin`, `--all`, `--hold-token`, `--wait`. The source identities and commits come from the admitted generation manifest.
- Open conditions of attestation `fb1e8684`: the failure path must return the swap warnings collected before the failure, which `execute.rs` drops today, and stored `task_id` and `expires_at` must be escaped before terminal output.
- After 5.1, `unported_commands_refuse_until_their_pair_lands` holds only its `restore` assertion. 5.2 removes the test, and `restore_tests.rs` covers both a restore that succeeds and one that is refused.
- After a gclient restore, print that the `gobby` alias may still name the burned version. S3-NAME settles it.
- Goldens: `cli_v1a_rollback_restore_absent_generation`, `cli_v1a_rollback_restore_bin_and_all`. Test to replay: `tests/install/test_bin_restore.py`. Security read required.

**Acceptance:**

- 5.2.1 - The two goldens replay. test: `crates/gclient/src/command/rollback/restore_tests.rs::goldens_replay`.
- 5.2.2 - A generation that Python retained is restored on a temporary bin directory and started. test: `crates/gclient/src/command/rollback/restore_tests.rs::a_python_generation_is_restored`.
- 5.2.3 - A failed restore prints its collected warnings, burns what it replaced and starts nothing. test: `crates/gclient/src/command/rollback/restore_tests.rs::a_failed_restore_reports_its_warnings`.
- 5.2.4 - Control characters in a stored hold are escaped. test: `crates/gclient/src/command/rollback/restore_tests.rs::stored_text_is_escaped`.
- 5.2.5 - A refusal before the stop leaves the daemon running and the files unchanged. test: `crates/gclient/src/command/rollback/restore_tests.rs::a_refusal_stops_nothing`.

### 5.3 cutover (depends: 2.1, 2.2, 3.2, 3.3, 5.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/cutover.rs`
- `crates/gclient/src/command/cutover/build.rs`
- `crates/gclient/src/command/cutover/promote.rs`
- `crates/gclient/src/command/cutover/catalog.rs`
- `crates/gclient/src/command/cutover/tests.rs`

**Research context:**

- Python: `src/gobby/cli/cutover.py::run_cutover`. Options: `--path`, `--allow-dirty`, `--wait`, `--hold-token`.
- Order: signing identity, retention refusal, source identities, build, release preflight of all six binaries, candidate start proof, retention again, catalog freshness on the isolated schema-test database, unchanged sources, handoff guard and protected runs, stop, promote the set, start, then gmcp, gterm and gclient.
- Reuse `crates/gcore/src/installed_set/promotion/`: the workspace set's stage, swap and stamps, and the companion functions. `swap.rs` rechecks the installed release under the generation lock (`recheck_component_release`). The brief requires that proof through the operator path, for the same source and for a changed source under the same version.
- The caller supplies the trusted release identity, taken from the workspace fingerprint and never from the candidate itself.
- A companion that fails after the set is live prints `gobby install <name>` as its remedy (fixture copy, D9). A missing or untrusted bin directory refuses.
- Goldens: every `cli_v1a_cutover` case. Python lets `CutoverError` escape as a traceback; native prints the message and exits 1 (fixture copy). The success path has no golden, so this leaf's own tests prove it with stub builds on a temporary bin directory.
- Tests to replay: `tests/cli/test_cutover.py`, `tests/install/test_bin_set_coherence.py`. Security read required.

**Granularity:** build, proof and promotion are one ordered transaction, and the order is the behavior under test. The files are split by step; the leaf is not.

**Acceptance:**

- 5.3.1 - The cutover goldens replay through their fixture copies. test: `crates/gclient/src/command/cutover/tests.rs::goldens_replay`.
- 5.3.2 - Each refusal before the stop leaves the daemon running and the bin directory unchanged. test: `crates/gclient/src/command/cutover/tests.rs::every_early_refusal_changes_nothing`.
- 5.3.3 - The same source is promoted again, and a changed source under the same version is refused while the lock is held. test: `crates/gclient/src/command/cutover/tests.rs::same_version_is_decided_under_the_lock`.
- 5.3.4 - A hold that Python set refuses without its token, and a version that Python burned is refused. test: `crates/gclient/src/command/cutover/tests.rs::python_holds_and_burns_are_honored`.
- 5.3.5 - A successful run leaves new inodes, the identity stamp, the receipts and a retained generation. test: `crates/gclient/src/command/cutover/tests.rs::a_cutover_promotes_the_whole_set`.
- 5.3.6 - A failed companion names its install command, and the daemon stays up. test: `crates/gclient/src/command/cutover/tests.rs::a_failed_companion_keeps_the_daemon`.

## P6: Hub backup and pack
`kind: framing`

### 6.1 Backup manifest, integrity and targets (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/hub_backup.rs`
- `crates/gmaint/src/hub_backup/manifest.rs`
- `crates/gmaint/src/hub_backup/integrity.rs`
- `crates/gmaint/src/hub_backup/inventory.rs`
- `crates/gmaint/src/hub_backup/rehearsal.rs`
- `crates/gmaint/tests/hub_backup_manifest.rs`

**Research context:**

- Python: `src/gobby/cli/hub_backup/_manifest.py`, `_integrity.py`, `_content.py` and `rehearsal.py`. `hub_backup.rs` declares the modules of 6.2 to 6.6 so that they share no file.
- The manifest format does not change: Python and Rust read each other's backups while both exist. Files are opened without following links, written with exclusive creation into a staging directory, and published by rename after an fsync.
- Accept and refuse the same rehearsal profiles as `tests/cli/test_hub_backup_rehearsal.py`; every later rehearsal restores through that profile.
- Security read required.

**Acceptance:**

- 6.1.1 - A manifest that Python wrote loads, and Python's schema accepts a native one. test: `crates/gmaint/tests/hub_backup_manifest.rs::manifests_cross_both_ways`.
- 6.1.2 - Links, changed bytes and escaping paths are refused. test: `crates/gmaint/tests/hub_backup_manifest.rs::unsafe_artifacts_are_refused`.
- 6.1.3 - Python's accepted and refused profiles match. test: `crates/gmaint/tests/hub_backup_manifest.rs::rehearsal_profiles_match_python`.
- 6.1.4 - Content digests equal Python's for the same archive and points. test: `crates/gmaint/tests/hub_backup_manifest.rs::content_digests_match_python`.

### 6.2 PostgreSQL capture for the hub backup (depends: 4.3, 6.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/hub_backup/postgres.rs`
- `crates/gmaint/src/hub_backup/globals.rs`
- `crates/gmaint/tests/hub_backup_postgres.rs`

**Research context:**

- Python: `src/gobby/cli/hub_backup/_stores.py`, from `collect_postgres_identity` to `_check_archive_readable`, and `archive_rule_allow_audit_logs`.
- `drain_ephemeral_principals` and `reconcile_restored_principals` remove run credentials so that none survives in a backup. The globals script is stored without role passwords and without managed roles. The dump and the globals file are created 0600 in a 0700 staging directory.
- Test to replay: the PostgreSQL cases under `tests/cli/hub_backup`. Security read required.

**Acceptance:**

- 6.2.1 - The dump, probes and object counts match a seeded hub. test: `crates/gmaint/tests/hub_backup_postgres.rs::capture_matches_the_seeded_hub`.
- 6.2.2 - The globals hold no password and no managed role. test: `crates/gmaint/tests/hub_backup_postgres.rs::globals_carry_no_credential`.
- 6.2.3 - Ephemeral principals are drained before the dump. test: `crates/gmaint/tests/hub_backup_postgres.rs::run_credentials_are_not_archived`.
- 6.2.4 - The dump, the globals and their staging directory are private from their creation. test: `crates/gmaint/tests/hub_backup_postgres.rs::artifacts_are_created_private`.

### 6.3 Qdrant, FalkorDB and volume capture (depends: 4.1, 6.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/hub_backup/qdrant.rs`
- `crates/gmaint/src/hub_backup/falkordb.rs`
- `crates/gmaint/src/hub_backup/volumes.rs`
- `crates/gmaint/tests/hub_backup_stores.rs`

**Research context:**

- Python: `src/gobby/cli/hub_backup/_stores.py`: `snapshot_qdrant`, `dump_falkordb`, `tar_volumes`, `_redis_cli`, `_await_falkordb_bgsave`.
- The Qdrant client follows no redirect and uses no proxy (D124). The FalkorDB password reaches `redis-cli` through `REDISCLI_AUTH` in the environment, inside the container too. Python's `-a` argument is not ported. Security read required.
- Python deletes the Qdrant snapshot that it made after the download. Keep that, and only for the snapshot that this run made.
- Uses 4.1's docker guard for every docker call.

**Acceptance:**

- 6.3.1 - Collections, graph counts and volume inventories match Python's records for the same input. test: `crates/gmaint/tests/hub_backup_stores.rs::store_records_match_python`.
- 6.3.2 - A background save that does not finish fails at its limit. test: `crates/gmaint/tests/hub_backup_stores.rs::a_stuck_save_times_out`.
- 6.3.3 - No password reaches an argument list, on the host or inside the container. test: `crates/gmaint/tests/hub_backup_stores.rs::store_passwords_stay_out_of_arguments`.
- 6.3.4 - Only the run's own snapshot is deleted. test: `crates/gmaint/tests/hub_backup_stores.rs::foreign_snapshots_stay`.

### 6.4 files_home archive and restore (depends: 1.2, 6.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/files_archive.rs`
- `crates/gmaint/src/files_archive/write.rs`
- `crates/gmaint/src/files_archive/restore.rs`
- `crates/gmaint/src/files_archive/bootstrap.rs`
- `crates/gmaint/tests/files_archive.rs`

**Research context:**

- Python: `src/gobby/cli/hub_backup/files_home.py` and `bootstrap_restore.py`. pack and unpack use the same functions.
- The maintenance claim comes from the shared PID record (1.2, `require_maintenance_claim`). The prewalk, the link graph check, the free-space check and the refusal of an output inside a source stay.
- Reuse `crates/gcore/src/files_home.rs` for held-directory access: a restore writes through directory handles that it holds and follows no link. It strips setuid, setgid and sticky bits and refuses a duplicate member. The archive is created 0600 and its staging directory 0700.
- `merge_bootstrap_preserving_files_home` keeps the destination's files_home. A restore requires the archived machine id to be named.
- Unlike Python, archive and restore refuse a files_home that holds a Gobby key file name or is or contains the Gobby home, and refusal texts carry no path outside the operator's terminal (port record).
- Security read required.

**Acceptance:**

- 6.4.1 - An archive that Python wrote restores to equal files and permission bits, and a native one passes Python's check. test: `crates/gmaint/tests/files_archive.rs::archives_cross_both_ways`.
- 6.4.2 - A link that leaves the root, a special file and a traversal path are refused before any write. test: `crates/gmaint/tests/files_archive.rs::unsafe_members_write_nothing`.
- 6.4.3 - A running daemon refuses the claim. test: `crates/gmaint/tests/files_archive.rs::a_live_daemon_refuses_the_claim`.
- 6.4.4 - The merged bootstrap keeps the destination's files_home. test: `crates/gmaint/tests/files_archive.rs::the_destination_files_home_is_kept`.
- 6.4.5 - A directory that is replaced by a link during the restore receives no write outside the root. test: `crates/gmaint/tests/files_archive.rs::a_swapped_directory_is_not_followed`.
- 6.4.6 - Special mode bits are stripped, and a duplicate member is refused. test: `crates/gmaint/tests/files_archive.rs::special_bits_and_duplicates`.
- 6.4.7 - The archive and its staging directory are private from their creation. test: `crates/gmaint/tests/files_archive.rs::archives_are_created_private`.
- 6.4.8 - A Gobby key file name at any depth and in any letter case, as a file or a directory, refuses the archive before any file is opened, and no archive or staging directory stays. test: `crates/gmaint/tests/files_archive.rs::key_files_refuse_the_archive`.
- 6.4.9 - An archive that holds such a name restores nothing. test: `crates/gmaint/tests/files_archive.rs::key_files_refuse_a_restore`.
- 6.4.10 - Archive and restore refuse a files_home that is or contains the Gobby home, also through a link. test: `crates/gmaint/tests/files_archive.rs::a_files_home_around_the_gobby_home_is_refused`.
- 6.4.11 - The user's own `.env`, `*.pem`, `*.key` and `id_*` files are archived and restored. test: `crates/gmaint/tests/files_archive.rs::the_users_own_credentials_are_archived`.
- 6.4.12 - The documented files_home, inside the Gobby home beside the key file, is accepted. test: `crates/gmaint/tests/files_archive.rs::the_documented_files_home_is_accepted`.
- 6.4.13 - A refusal carries no path in its error text or debug output, and the operator's terminal text is escaped. test: `crates/gmaint/tests/files_archive.rs::refusals_carry_no_path`.
- 6.4.14 - The refused key names equal the list that protects them from agent commands. test: `crates/gmaint/tests/files_archive.rs::the_key_names_match_the_protected_list`.

### 6.5 Verification in disposable containers (depends: 6.2, 6.3, 6.4)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/hub_backup/verify.rs`
- `crates/gmaint/src/hub_backup/verify/containers.rs`
- `crates/gmaint/src/hub_backup/verify/postgres.rs`
- `crates/gmaint/src/hub_backup/verify/stores.rs`
- `crates/gmaint/tests/hub_backup_verify.rs`

**Research context:**

- Python: `src/gobby/cli/hub_backup/_verify.py`. It restores each store into a scratch container and compares roles, row counts, object counts, points, graphs and archives.
- A container is removed only when its id and its disposal label match what this run created (`_has_disposal_capability`). Any doubt leaves the container and prints a warning.
- Container cases run only where the isolated docker setup allows them. The others use recorded answers.
- Security read required for the removal rule.

**Granularity:** the three stores share one container owner and one removal rule. That rule is the risk, so it is proved once.

**Acceptance:**

- 6.5.1 - Each kind of mismatch fails its store with Python's text. test: `crates/gmaint/tests/hub_backup_verify.rs::mismatches_fail_their_store`.
- 6.5.2 - A container without this run's id and label is never removed. test: `crates/gmaint/tests/hub_backup_verify.rs::foreign_containers_are_never_removed`.
- 6.5.3 - A failed verification still removes the run's own container. test: `crates/gmaint/tests/hub_backup_verify.rs::own_containers_are_removed_on_failure`.

### 6.6 hub-backup command and its restore (depends: 1.3, 2.1, 2.2, 3.2, 3.3, 6.5)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/hub_backup/run.rs`
- `crates/gmaint/src/hub_backup/restore.rs`
- `crates/gdaemon/src/oneshot/hub_backup.rs`
- `crates/gclient/src/command/hub_backup.rs`
- `crates/gclient/src/command/hub_backup/tests.rs`
- `crates/gmaint/tests/hub_backup_run.rs`
- `crates/gmaint/tests/hub_backup_restore.rs`
- `crates/gdaemon/tests/oneshot_hub_backup.rs`

**Granularity:** two commands, one leaf. Both fill the same one-shot, verb and test files, so two writers could not work on them at once. The coordinator accepted the merge on 2026-12-25.

**Research context:**

- Python: `src/gobby/cli/hub_backup/cli.py::hub_backup`, `_preflight`, `_run_backup`, `_verify_stores`, `_retain_unverified_backup`, `_require_stop_admitted`. Options: `--output`, `--json`, `--force`, `--wait`.
- gclient does the admission, in this order: activation (1.3), start proof (2.2), handoff guard (2.1), protected runs (1.3). Then it stops the daemon, runs `gdaemon hub-backup run`, and starts the daemon again on every path after its own stop.
- A backup that fails verification is kept and marked as unverified, and the command fails.
- Goldens: `cli_v1a_hub_backup_help`, `cli_v1a_hub_backup_refused`, `cli_v1a_hub_backup_unknown_subcommand`. Tests to replay: `tests/cli/hub_backup`. Security read required.
- The one-shot holds the maintenance claim until its last write (D12), and its staging directory is created 0700.

hub-backup restore (section 6.7 until 2026-12-25):

- Python: `src/gobby/cli/hub_backup/cli.py::restore_hub_backup`. Options: `--database-url`, `--clean`. PostgreSQL and files_home only (D6).
- The manifest gate runs first, then the target check with 4.3's three targets. Globals are replayed without passwords, and restored run principals are removed.
- A URL given on the command line is visible in the process list, as it is in Python. Accept it from `GOBBY_DATABASE_URL` too, and never print it. gclient passes it on through the child's environment only (D1).
- A running daemon refuses the restore, and the one-shot holds the maintenance claim until its last write (D12).
- No restored value appears in output or errors, and the operator-only path text never goes to a log.
- The caller opens the files_home archive once, without following a link, and passes that handle to the restore. An archive output that exists already stays refused, which differs from Python (recorded with #27365).
- Goldens: `cli_v1a_hub_backup_restore_missing_backup`, `cli_v1a_hub_backup_restore_missing_database_url`. Security read required.

**Acceptance:**

- 6.6.1 - The three goldens replay. test: `crates/gclient/src/command/hub_backup/tests.rs::goldens_replay`.
- 6.6.2 - Each refusal comes before the stop. test: `crates/gclient/src/command/hub_backup/tests.rs::refusals_come_before_the_stop`.
- 6.6.3 - A failed run starts the daemon again and exits nonzero. test: `crates/gclient/src/command/hub_backup/tests.rs::the_daemon_returns_after_a_failure`.
- 6.6.4 - An unverified backup is kept and marked. test: `crates/gmaint/tests/hub_backup_run.rs::an_unverified_backup_is_marked`.
- 6.6.5 - For `run` and `restore`, a seat and an unmarked caller without the operator credential are refused before the hub or docker is opened. test: `crates/gdaemon/tests/oneshot_hub_backup.rs::callers_are_admitted_first`.
- 6.6.6 - A daemon start is refused until the backup's last write is done. test: `crates/gmaint/src/hub_backup/run.rs::tests::no_daemon_starts_during_a_backup`.
- 6.6.7 - The two restore goldens replay. test: `crates/gclient/src/command/hub_backup/tests.rs::restore_goldens_replay`.
- 6.6.8 - A backup that Python wrote restores into the isolated target with equal counts. test: `crates/gmaint/tests/hub_backup_restore.rs::a_python_backup_restores`.
- 6.6.9 - An unverified manifest and an unnamed target are refused before any write. test: `crates/gmaint/tests/hub_backup_restore.rs::an_ungated_restore_writes_nothing`.
- 6.6.10 - No run principal is left after the restore. test: `crates/gmaint/tests/hub_backup_restore.rs::restored_run_principals_are_removed`.
- 6.6.11 - A running daemon refuses the restore, and no daemon starts before its last write. test: `crates/gmaint/tests/hub_backup_restore.rs::no_daemon_runs_during_a_restore`.
- 6.6.12 - The database URL is absent from the child's arguments and from all output. test: `crates/gclient/src/command/hub_backup/tests.rs::the_url_stays_in_the_environment`.
- 6.6.13 - The staging directory and the destination's parent are refused unless they are trusted, and nothing else can change them between validation and the rename. test: `crates/gmaint/tests/hub_backup_run.rs::publishing_needs_trusted_parents`.
- 6.6.14 - After a failed sync of the parent the published directory stays, and its manifest, artifacts and parent are verified again. test: `crates/gmaint/src/hub_backup/run.rs::tests::a_failed_parent_sync_keeps_the_backup`.
- 6.6.15 - A live PID, a claim that another process holds and a malformed PID file each refuse, through the real record and lock. The operation's own valid maintenance claim admits it, and a daemon start is refused while that claim is held. test: `crates/gmaint/tests/hub_backup_restore.rs::a_restore_needs_a_proven_absence`.
- 6.6.16 - The manifest gate refuses a backup that is too old, names another source, has one store without `restore_verified`, has a changed artifact, or has a `created_at` more than 300 seconds in the future; it accepts a sound one, and one that is exactly 300 seconds ahead. The last refusal is an intended difference from Python. test: `crates/gmaint/tests/hub_backup_restore.rs::the_manifest_gate_names_each_refusal`.
- 6.6.17 - A target with another port, user, database or system identifier is refused. test: `crates/gmaint/tests/hub_backup_restore.rs::the_database_target_must_match`.
- 6.6.18 - A restore, whether it succeeds or fails, leaves the destination's `bootstrap.yaml` byte-equal with the same mode, and a native backup holds no copy of it. test: `crates/gmaint/tests/hub_backup_restore.rs::the_bootstrap_is_unchanged`.
- 6.6.19 - A files_home restore that stops partway keeps the files it already restored. The command reports it as a failure, exits nonzero and never reports it as done. test: `crates/gclient/src/command/hub_backup/tests.rs::a_partial_restore_is_a_failure`.

### 6.8 pack and unpack (depends: 1.3, 2.1, 2.2, 3.2, 3.3, 4.3, 6.4)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gmaint/src/pack.rs`
- `crates/gmaint/src/pack/write.rs`
- `crates/gmaint/src/pack/unpack.rs`
- `crates/gmaint/src/pack/members.rs`
- `crates/gdaemon/src/oneshot/pack.rs`
- `crates/gclient/src/command/pack.rs`
- `crates/gclient/src/command/pack/tests.rs`
- `crates/gmaint/tests/pack.rs`
- `crates/gdaemon/tests/oneshot_pack.rs`

**Research context:**

- Python: `src/gobby/cli/pack.py`. Options of pack: `--output`, `--no-docker`, `--no-transcripts`, `--dry-run`. unpack adds `--restore-identity`, `--force` and `--no-postgres`.
- Member rules (lines 284 to 316): only regular files and directories, no absolute path in POSIX or Windows form, no parent traversal, and a resolved target under the base, with Python's refusal text (D124).
- Python checks a resolved path and then writes. Native unpack writes through held directory handles and follows no link, strips setuid, setgid and sticky bits, and refuses a duplicate member, with 6.4's functions. The archive is created 0600 and the staging directory 0700.
- pack and unpack hold the maintenance claim until their last write (D12).
- unpack plans every overwrite before the daemon stops. pack keeps its behavior on a non-managed database, where it refuses (golden `cli_v1a_pack_archive`).
- The stop goes through 1.3 and 2.1 first, which closes the debt at `docs/port/record.md`, line 7529.
- `pack --dry-run` starts no docker process in Rust; the golden passes `--no-docker`, so it does not change.
- Goldens: every `cli_v1a_pack` and `cli_v1a_unpack` case. Test to replay: `tests/cli/test_pack.py`, with the member cases at lines 627 and 701. Security read required.

**Granularity:** writer and reader share one archive layout and one set of member rules, and the round trip is the proof. They stay together.

**Acceptance:**

- 6.8.1 - The pack and unpack goldens replay. test: `crates/gclient/src/command/pack/tests.rs::goldens_replay`.
- 6.8.2 - Python's unsafe-member cases are refused with nothing written. test: `crates/gmaint/tests/pack.rs::unsafe_members_match_python`.
- 6.8.3 - An archive written by either side unpacks to equal files on the other. test: `crates/gmaint/tests/pack.rs::archives_cross_both_ways`.
- 6.8.4 - A seat, a pending handoff and a protected run each refuse before the stop. test: `crates/gclient/src/command/pack/tests.rs::refusals_come_before_the_stop`.
- 6.8.5 - The daemon runs again after a failed unpack. test: `crates/gclient/src/command/pack/tests.rs::the_daemon_returns_after_a_failure`.
- 6.8.6 - For both subcommands, a seat and an unmarked caller without the operator credential are refused before any file is read or written. test: `crates/gdaemon/tests/oneshot_pack.rs::callers_are_admitted_first`.
- 6.8.7 - A swapped directory receives no write outside the base, special mode bits are stripped, and a duplicate member is refused. test: `crates/gmaint/tests/pack.rs::unpack_writes_through_held_directories`.
- 6.8.8 - No daemon starts before unpack's last write. test: `crates/gmaint/tests/pack.rs::no_daemon_starts_during_an_unpack`.
- 6.8.9 - The archive and its staging directory are private from their creation. test: `crates/gmaint/tests/pack.rs::archives_are_created_private`.
- 6.8.10 - After unpack the published `bootstrap.yaml` is 0600 and keeps exactly the destination fields that Python's `merge_bootstrap_preserving_files_home` keeps, with and without `--restore-identity`, the API key included. It is published under its lock by an atomic replace, and it is unchanged when the merge or the publish fails. test: `crates/gmaint/tests/pack.rs::the_bootstrap_is_published_atomically`.

## P7: New verbs, documentation and the gate
`kind: framing`

### 7.1 config get and set, and lease status, promote and recover (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gclient/src/command/config.rs`
- `crates/gclient/src/command/lease.rs`
- `crates/gclient/tests/config_verb.rs`
- `crates/gclient/tests/lease_verb.rs`

**Research context:**

- These verbs have no Python command and no ledger row; their native tests are their evidence (D53, D86).
- config: plan `.gobby/plans/client-operator-verbs.md`, section 1.4, over GET and PATCH `/api/config/values`. `set` re-reads and retries once on 409 `revision_conflict`. A value that starts with a dash follows `--`. A masked secret is printed as the route masks it.
- lease: `/api/admin/lease/status`, `promote` and `recover` (`crates/gdaemon/src/lease/admin_api.rs`). `status` answers on a standby too. `recover` takes `--stale-after SECONDS` and requires `--yes`. There is no handoff verb, because stop releases the lease.
- An agent token exits 3 with the route's code. All requests go through `OperatorClient` (D5). Security read required.

**Acceptance:**

- 7.1.1 - get prints the value, and an unknown key fails with the route's message. test: `crates/gclient/tests/config_verb.rs::get_reads_one_key`.
- 7.1.2 - set retries one conflict and gives up on the second. test: `crates/gclient/tests/config_verb.rs::set_retries_one_conflict`.
- 7.1.3 - The lease status answers on an active daemon and on a standby. test: `crates/gclient/tests/lease_verb.rs::status_answers_on_a_standby`.
- 7.1.4 - recover without `--yes` sends no request. test: `crates/gclient/tests/lease_verb.rs::recover_needs_confirmation`.
- 7.1.5 - An agent token exits 3. test: `crates/gclient/tests/lease_verb.rs::an_agent_token_exits_three`.

### 7.2 Operator command guides [category: docs] (depends: 3.6, 7.1)
`kind: deliverable`

Category: docs.

Targets:
- `docs/guides/gclient-user-guide.md`
- `docs/guides/admin-operations.md`

**Research context:**

- The brief carries #21571's section 1.6: an "Operator commands" section with status, projects, tasks and config, one example and the exit codes of each, and the lease verbs beside the routes in the lease section of the admin guide.
- State that the commands are operator-only and that they ship with the operator switch. Describe rollback as the `gobby rollback` verbs.

**Acceptance:**

- 7.2.1 - The section names the four commands with an example and exit codes. behavior: "Operator commands" in `docs/guides/gclient-user-guide.md`.
- 7.2.2 - The lease section names the three verbs. behavior: "gobby lease recover" in `docs/guides/admin-operations.md`.

### 7.3 Prepared commit: bundled references [category: docs] (depends: 7.2)
`kind: deliverable`

Category: docs.

Targets:
- `src/gobby/install/shared/skills/gobby/references/admin/gclient-commands.md`
- `src/gobby/install/shared/skills/gobby/references/admin/daemon.md`

**Research context:**

- Bundled templates change only at a cut (A17-TEMPLATES). This leaf's commit goes to the branch `port/prepared/V1A`, is recorded by its SHA, and is landed by CP-PREDELETE-CUT in its step 6. It does not land on 0.9.0 by itself.
- Each file takes a version bump in the same commit (rule 17). The content is 7.2's, with the credential rule and the `--` rule for values that start with a dash.

**Acceptance:**

- 7.3.1 - Both references carry the verbs and a new version. file: `src/gobby/install/shared/skills/gobby/references/admin/gclient-commands.md`.
- 7.3.2 - The daemon reference names the lease verbs. file: `src/gobby/install/shared/skills/gobby/references/admin/daemon.md`.

### 7.4 Parity gate over all V1A rows [category: test] (depends: 2.4, 3.4, 3.6, 4.2, 4.4, 5.2, 5.3, 6.6, 6.8, 7.1)
`kind: deliverable`

Category: test.

Targets:
- `crates/gclient/tests/v1a_goldens.rs`
- `tests/contracts/fixtures/cli_v1a/parity-waivers.json`
- `docs/port/record.md`

**Research context:**

- REC-CLI recorded 90 `cli_v1a` goldens under `tests/contracts/v3/` for 44 rows (`docs/port/record.md`, line 6854). Eighteen rows have no success golden and need native evidence (line 6856).
- The gate lists every golden and every row, and fails on one that no leaf replays. It holds the fixture copies of D9, each with its reason, so that the activation commit can turn each into a parity entry.
- It also proves that nothing is live: under the name `gclient` no operator verb runs, and no caller of a new gdaemon subcommand exists outside gclient's operator path.
- The record gets one found-work entry per leaf, written through the port tool.
- Condition before any operator verb is activated: a blank or `~` GOBBY_HOME behaves as in Python. Task #27389 fixes the shared home function and blocks this gate.

**Acceptance:**

- 7.4.1 - All 90 goldens replay, or name an accepted difference. test: `crates/gclient/tests/v1a_goldens.rs::every_golden_is_replayed`.
- 7.4.2 - Each of the 44 rows has a success case or named native evidence. test: `crates/gclient/tests/v1a_goldens.rs::every_row_has_evidence`.
- 7.4.3 - The operator verbs are unreachable under the client name. test: `crates/gclient/tests/v1a_goldens.rs::the_verbs_are_dormant`.

## V1 Verification
`kind: verification`

- Each leaf: tests first with the failing run recorded, then its focused filters, Clippy and formatting for the touched crates, the Windows compile legs, and production files under 1,000 lines. Python's negative tests that a leaf names are replayed as native cases (D124).
- Database tests run on an isolated hub with `DATABASE_URL` set, and the receipt says so.
- Leaves marked for a security read get it before they land.
- The 24 landed children stay closed. No leaf changes the generation store's format.
- Before CP-PREDELETE-CUT: 7.4 is green on the cut's tip, the prepared commit of 7.3 is recorded, and the conditions in C4 have their evidence.
- Checks run while writing this plan: source reading, outlines, task lookups and the plan validator. No build and no test ran.
