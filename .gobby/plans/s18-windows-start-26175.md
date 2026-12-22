Plan artifact: `.gobby/plans/s18-windows-start-26175.md`

# S18 Windows daemon start

**Plan ID:** s18-windows-start-26175

## 1 Decision record
`kind: framing`

Amended #26175 is authoritative. Amendment 2 and lead ruling 72491fb5 supersede the earlier transport scope. The Windows lane starts the Rust daemon in `NoWorker`. The Windows named pipe, Job Object spawn, and fixture are removed from the plan because the Python worker would have been their only caller. Windows production entry always selects `NoWorker`; no option or fallback selects Python. Keep Unix worker behavior and the existing readiness gate. Criterion 3 is already covered by `take_worker_boot` at `src/gobby/worker/channel.py` (79–80, excerpt 01749cac57702a6893ffcd6f385c47b4679c9e6cdd46d7a250971f75e927d955), which raises the existing refusal on nt. No Python source or tests enter this diff. S3-DELETE (#21574) owns the two R-RETIRE launch branches and waits at commit 4 on the CODE edge `S18_WINDOWS_START_SHA`. Publish that SHA only after the native start lands; coordinator owns the map row. R6 #25955 supplies lease/shutdown fencing. The retired worker transport no longer depends on S13. Ruling 31 defers runtime smoke; #26184 supplies the two Windows compile legs. The existing owner and readiness contracts apply.

**Granularity:** the pure extraction and the Windows entry land separately. Lead ruling 7a9102fe assigns 5390/5391 to phase 2 and 5392/5393 to phase 4. Phase 4 starts after 5391 lands. Static reader `gobby#23418` and security reader `gobby#23424`.

## P1: Extract shared startup and lifecycle
`kind: framing`

### 2 Shared startup and lifecycle boundary (depends: #25955)
`kind: deliverable`
Category: refactor.

Targets:
- `crates/gdaemon/src/serve.rs::*` — scope-reason: redistribute startup imports, helper visibility and module declarations across the serve boundary.
- `crates/gdaemon/src/serve/start.rs`
- `crates/gdaemon/src/lifecycle/backend.rs::*` — scope-reason: extract the worker-only half and audit its module and method gates while retaining one shared supervisor.
- `crates/gdaemon/src/lifecycle/backend/worker_unix.rs`

**Research context:** `run_adopting` orchestrates both node and hub start; current entry refusal is `serve/entry.rs` 118–126 (excerpt 52ef8fc207b5bab6d7fe3bf39969fe47cbfab174c70a29eda6ecfe63668ecd91). `BackendSupervisor::supervise` already diverts to `hold_without_child`. `BackendSupervisor::run_lifetime` owns admission, lease pulses, teardown and machine claim release; retain it. The worker branch directly uses Unix exit-status/process-group mechanisms (`lifecycle/backend.rs` 31–50, excerpt b6c36da31b1d2f0388a646b28d5d9a7306a8019716d77ad785bd5427ee793848). Source navigation and baseline inventory were checked; no build ran.

Move `run_adopting` and startup-only helpers to `crates/gdaemon/src/serve/start.rs`. Extract the Unix worker spawn/handshake/signal/respawn body and its worker-only helpers to `crates/gdaemon/src/lifecycle/backend/worker_unix.rs`. The existing `supervise` no-child branch and interval assertions remain in the parent. Preserve the body, statement order, cfg conditions, budgets and Pulse await points. Mechanical imports, visibility and module paths follow the moved code. Scope proof for each moved block compares the old and new body bytes, normalizing indentation and necessary `super::` qualification, and records any substitutions explicitly. 5390 is a baseline record with existing tests only and no new RED. Freeze the integration tip and list the exact four nextest filters and their counts. 5391 repeats those filters with identical counts, and adds fmt, clippy, workspace all-target check and production line count. For an intervening gate landing that touches `serve.rs`, replay tip-first, recapture the baseline when the test inputs change, and send overlap to the lead before the freeze.

**Acceptance:**

- 2.1 - Both oversized owners are decomposed below 1,000 lines, including inline Rust tests. file: `crates/gdaemon/src/serve/start.rs`. file: `crates/gdaemon/src/lifecycle/backend/worker_unix.rs`.
- 2.2 - The existing Unix worker lifecycle and no-child stop preserve readiness, lease ownership, and teardown ordering. test: `crates/gdaemon/src/lifecycle/backend/stop_tests/generation.rs::hold_without_child_ends_on_a_committed_stop`.

## P2: Start Windows in NoWorker mode
`kind: framing`

### 4 Enable native Windows entry (depends: 2)
`kind: deliverable`
Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/serve.rs::*` — scope-reason: shared startup re-exports, module gates and listener state have to agree on platform reachability.
- `crates/gdaemon/src/serve/start.rs`
- `crates/gdaemon/src/serve/entry.rs::*` — scope-reason: split Windows production entry from Unix fixture and worker entry forms.
- `crates/gdaemon/src/serve/doors.rs::*` — scope-reason: feed existing Windows console shutdown into the shared stop path.
- `crates/gdaemon/src/lib.rs::*` — scope-reason: expose the shared runtime and only the startup dependencies the native owner reaches.
- `crates/gdaemon/src/lifecycle/mod.rs::*` — scope-reason: expose common lifecycle modules while retaining Unix-only worker phases.
- `crates/gdaemon/src/lifecycle/backend.rs::*` — scope-reason: expose the shared no-child lifecycle and keep worker-only dispatch on Unix.
- `crates/gdaemon/src/lifecycle/backend/portable.rs`
- `crates/gdaemon/src/lifecycle/backend/stop.rs::*` — scope-reason: separate worker signal and drain methods from shared committed-stop handling.
- `crates/gdaemon/src/lifecycle/backend/monitor.rs::*` — scope-reason: separate between-worker helpers from shared Pulse and no-child holding logic.
- `crates/gdaemon/src/front_door/mod.rs::*` — scope-reason: align shared runtime state and no-worker construction gates.
- `crates/gdaemon/src/front_door/registry.rs::*` — scope-reason: retain the native registry with platform-specific entries confined at their sources.
- `crates/gdaemon/src/front_door/surfaces.rs::*` — scope-reason: align runtime-state fields and shared native surfaces.
- `crates/gdaemon/tests/windows_native_start.rs`

**Research context:** `run_adopting` already dispatches node via `NodeServices::prepare_claimed`, hub via `RuntimeState::prepare_claimed`, native readiness via `before_bind`, and `NoWorker` via `without_child`. The Windows rejection is now `entry::run`, while `doors::shutdown_signal` already handles Ctrl-C, Ctrl-Close and Ctrl-Shutdown. `claim_from_environment` has a direct PID claim and the existing service reservation route. Windows uses that existing path; Unix inherited descriptors/service-nonce adoption stays Unix-only. S11-SINGLETON #26178 and the existing Windows reexec reservation behavior supply the boundary. Read-only owners include `ActiveServices`, the startup gate, PID platform/inheritance, the Windows reexec path and route activation owners.

Map of all 42 Unix annotations in baseline `serve.rs` (verified `gcode grep -F '#[cfg(unix)]' crates/gdaemon/src/serve.rs -m 100 --format json`):
- Lines 11, 20–76: startup imports. Relocate with the shared owner and widen portable bootstrap, readiness/config/TLS, credentials, recovery, MCP, family and WebSocket types.
- Lines 83–103: shutdown dispatch, owned/routed serving and shared constants go with the portable entry; existing Unix fixture exports remain platform-specific.
- Lines 107/113: retain Unix-only rlimit. Lines 164/182: share backend-table construction where native MCP needs it; preserve Unix-only worker fixtures. Line 200 is the relocated startup owner.
- Line 551: keep the assignment notifier's worker-ops argument Unix-only (excerpt 02c2ca0136dd0f220a18cb0d5467c18d76935980e6027228644de7e64eed7bf4); Windows uses native notifier behavior. Lines 759/762/805: make MCP startup and outcome publication available to the portable owner. Lines 906/947: make runtime state available to native routing on both platforms.
- Lines 977–992: lift portable admin, AI, ending, hook-door, native templates, owned and routed modules together with their native dependencies; keep platform calls inside their existing branches. Preserve the existing Unix test module; new Windows tests get their own cfg.

In `crates/gdaemon/src/lifecycle/backend.rs`, split the shared no-child entry and its portable dispatch into `crates/gdaemon/src/lifecycle/backend/portable.rs`; compile the worker loop only on Unix. The portable owner rejects an attempted Windows worker dispatch before spawn. At the transitive gates lift `state`, `state_services`, `lifecycle::backend` and shared `services` plus native entry dependencies, using #26184 to expose missed imports. Keep `worker_phases`, Unix group exit, Unix hook sockets and FD-ownership helpers fenced. Route registry/claims, MCP runtime and worker-bound extensions retain their existing platform-specific providers or typed unavailable cases. No blanket removal of cfgs, fake readiness, or gate changes. Native services unsupported by an existing Windows provider retain their typed unavailability; the startup owner still runs bootstrap, claim, readiness, admission, listener, recovery and stop sequencing. `entry::run` calls the one shared native owner with `NoWorker` and Rust mode. A supplied inherited Unix claim refuses before side effects. In Windows NoWorker, no Python discovery, backend spawn, listener hop, worker readiness publication, or fallback proxy is allowed, including with stale Proxy settings. Preserve singleton refusal before admission and the existing lease/stop behavior. 5392 adds the Windows-only `windows_native_entry_needs_no_worker` integration case against the compiled daemon, using isolated state, held listeners and a spawn sentinel. It expects native readiness, no Python/backend spawn, second-owner refusal before admission, and release of claim and listeners on stop. 5392 compiles the case in #26184 on both Windows architectures. The baseline failure to reach ready follows the existing Windows bail and remains a forecast until post-port runtime execution; record compile results or local no-signal without calling a compile result a runtime RED. In 5393 remove the refusal and retain the native lifecycle proof for post-port execution.

Record production evidence through the #26269 clerk batch. Send the clerk the two Mac no-signal rows, external CI results and smoke obligations with the exact candidate and landing SHAs. The clerk owns `docs/port/record.md` edits for S18.

**Acceptance:**

- 4.1 - Windows native entry reaches ready with no Python or backend child, a second owner cannot admit, and shutdown releases claim and listeners. test: `crates/gdaemon/tests/windows_native_start.rs::windows_native_entry_needs_no_worker`.
- 4.2 - Both #26184 matrix legs compile the native daemon and all targets. Record separate local no-signal lines when the Mac cannot reach Rust compilation; a failed Windows runner check remains a defect. symbol: `run`.
- 4.3 - Ruling 31 record names pending Windows x64/arm64 smoke for native hub and node bootstrap, readiness and admission without Python, singleton/second-owner refusal, service reservation/reexec, TLS/listeners, and Ctrl-C/close/shutdown cleanup. symbol: `run`.
- 4.4 - Criterion 7 baseline: `git ls-tree` and literal search on 0.9.0 show no S4-INSTALL node verbs or refusal. Coordinator rechecks integration at landing. If absent, record that fact and S4-INSTALL ships without the refusal. If the S4-INSTALL owner lands first, take the ruled scope for its exact refusal and pinned test, compile both node targets, and add Node verb smoke lines for each shipped verb before publishing the slot. symbol: `run`.

## 5 Freeze-day gate overlap
`kind: framing`

Initial path sweep at integration `3120b0e910b96a2e809445f03133edeeac75695c`. The comparisons below apply to **every Phase 4 Target**, including all three front-door files. A current RED or older GREEN is evidence of existing edits only. An open GREEN or remake with no published path list is unverified, never cleared by this sweep. Obtain its complete staged path list from COORD before the freeze. Compare canonical path strings using the exact integration SHA and each pair's candidate/staged tree. Report all exact path intersections and all conflicts at a moved source/destination boundary to the lead for ordering before freezing.

| Gate | Observed paths against Phase 4 Targets |
| --- | --- |
| #26898 remake | No exact intersection in RED 5376 `8bad436004` or prior GREEN 5280 `5ce05bb469`. Shared startup edges via `family_start.rs`, `mcp/registry_hook.rs`, and `terminal_tools.rs` may affect imports in the move. Remake GREEN path inventory not yet verified. |
| #27061 5380/5381 | Task covers terminal-bound registration and terminal tools. Obtain both staged path inventories; no candidate was visible in the initial ref sweep. Check `serve.rs`, its relocated startup block, the three front-door files and any startup terminal wiring explicitly. |
| #27038 5341/5342 | Task names schema migration, handshake grant-lifetime config and validation carriers. Landed 5340 `34ff641d27` has no intersection. Recheck both 5341/5342 inventories. |
| #27056 5371/5372 | RED `b4eafb8fb4` has no intersection. GREEN mounts the credential exchange, so check `front_door/mod.rs`, `registry.rs`, `surfaces.rs` and startup wiring against its staged paths. |
| #26988 | GREEN 5134 `e4db62bff1` and RED 5369 `815e462b8c` have no exact intersection. Check latest follow-up GREEN paths. |
| #27060 5378/5379 | RED `da2c6d6835` has no intersection. GREEN adds terminal proof binding; require its wiring paths before freeze. |
| #26245 5386 | Current plan names front-door hook execution binding reads and session-start/end lanes, with no exact intersection in those targets. Recheck actual staged paths. |
| #26247 5388 | Branch observed at integration SHA with no committed delta. The task starts from session handoff and AGY adapter code. Require the staged path list before freeze. |

If an overlapping gate has landed, merge tip-first and revalidate before using the overlap result. If an overlapping gate is still open, wait for the lead's serialization ruling. Use the #26269 record clerk for shared documentation. No implementation edits in another seat's checkout.

## 6 Verification and handoff
`kind: verification`

Freeze 5390 at base before moving code. On the assigned isolated hub and compile slot use `nice -n 15`, `CARGO_BUILD_JOBS=4`, `GOBBY_TEST_PROTECT=1`, cargo +1.98.0 locked/offline, load under 60. For each filter separately, capture the test count from `cargo +1.98.0 nextest list --locked --offline -p gobby-daemon -E '<filter>'` and the test result from the matching `nextest run`: `test(lifecycle::backend)`, `test(serve::tests)`, `binary(suite) & test(startup_no_worker::)`, `test(lifecycle::worker_channel)`. The run seat records PASS for all four at the baseline. Repeat 5391 with identical counts, scoped rustfmt and clippy, `cargo +1.98.0 check --workspace --all-targets --locked --offline`, and every touched production file under 1,000 lines. Phase 4 repeats the macOS filters and uses `cargo check --workspace --all-targets --locked --target <matrix target>` in the existing #26184 Windows CI job on x64 and arm64. Do not execute Windows runtime cases before the post-port smoke. Record each target independently. At every freeze, repeat the path sweep against the exact integration SHA. Send the staged tree to the coordinator for each freeze and wait for the commit word. Delete each worktree after LANDED. After 5393 lands, send the full integrated SHA as `S18_WINDOWS_START_SHA` for #21574 commit 4. Coordinator owns the map row and the cutover owns version bumps.
