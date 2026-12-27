Plan artifact: `.gobby/plans/native-send-keys-target-gate.md`

# Native send_keys target gate

**Plan ID:** native-send-keys-target-gate

Existing leaf #27063 under #26029. RED 5451 and GREEN 5452. Source inspected at `1adea6a6e5020388f57c725d49f32c4bddf1ace8`. #27061 and #27062 are the bound-only lookup precedents.

## P1. Native terminal owner

`kind: framing`

### 1. Native gate and composer release

`kind: deliverable`

Category: code. Domain: backend. TDD: required.

Targets:
- `crates/gdaemon/src/terminal_tools.rs::*` — scope-reason: reuse its bound lookup and move native gate orchestration into a child module to keep this 874-line file below the ceiling.
- `crates/gdaemon/src/terminal_tools/target_gate.rs`
- `crates/gdaemon/src/terminal_tools/target_gate/foreground.rs`
- `crates/gdaemon/src/terminal_tools/target_gate/tests.rs`
- `crates/gdaemon/src/terminal_tools/bound_pane.rs::*` — scope-reason: extend the existing deterministic route fixtures and controls.
- `crates/gdaemon/src/state_services/terminal_effects.rs::*` — scope-reason: select the gate provider and connect native effects to the admitted terminal host.
- `crates/gdaemon/src/front_door/sessions.rs::WorkerComposer::release`
- `crates/gdaemon/src/front_door/sessions.rs::composer_worker`
- `crates/gdaemon/src/serve/start.rs::run_adopting`
- `crates/gdaemon/src/mcp/registry_hook.rs::production_families_with_broker`
- `crates/gdaemon/src/pane_detection/idle.rs::plain_text`
- `crates/gterminals/src/write/verified_submit.rs::composer_key`
- `crates/gterminals/src/write/verified_submit.rs::ComposerKey`
- `docs/port/record.md`

**Research context**

- `terminal_tools::deliver` checks speed-command and recipient rules, reads the binding with `use_context=false`, invokes the worker gate, then re-reads the binding before normal input. `TargetGate` carries refusal with recovery, cleared, or no refusal. `WorkerComposer::release` invokes the worker release op. `serve/start.rs` lines 321–324 install the port in Worker/Rust runner form. Evidence excerpt `db548fcee35d9b8c5975f12124a09dad2afd77e4004b6648079169cdf927ed68`.
- Reuse `session_binding::live_for_session` from #27062 in the terminal-tools helper from #27061. The existing query requires the session foreign key and live/pending state (lines 25–30, excerpt `a56b71af10e9f0750bcb7c03ef2f3000a8985e04e0dd7a095a32ea8bf31f8c19`). The gate and release use the same resulting row. Context process facts may corroborate a bound pane's foreground identity. Its terminal ID never grants a route.
- Python references are `_terminal_send_keys_gate.py`, `terminals/pane_io.py`, and `terminals/composer_ledger.py`. TERM-1 record limits L1/L2 and #27062's caller map assign the native replacements to TERM-HOST at CP-WAVE5-CUT. The stored-ID fallback is the debt retired from the two native paths.
- Consumers unchanged: MCP descriptors, release HTTP and MCP target/self checks, capture, termination, live wake and continuation delivery, and the Python gate and ledger. `gcode grep -w release_composer crates/gdaemon/src`, `gcode grep -F composer_worker crates/gdaemon/src`, and `gcode grep -F terminal_tools::family crates/gdaemon/src` identify the composition boundaries.

**Decision record for lead approval**

**Granularity:** Keep one leaf because the gate and release must share the same bound authority and owner activation. The daemon adapters and coordinator guard implement that one authority boundary. The replay exercises both operations against the same fixture and ledger.

1. **Activation.** Keep `gobby_terminals::family::OWNERSHIP_DEFAULT` at Proxy, so `RouteLatch::mode()` remains Observer. Both operations select the worker adapter in Observer. At CP-WAVE5-CUT, the compiled ownership default switches to Native, the latch selects Owner, and the admitted TERM-HOST supplies the route, foreground and snapshot sources, manifest provider and its existing shared ledger to both native consumers. Reuse the shared owner-lifetime publication. Owner without admitted native dependencies returns unavailable, with no worker fallback. No new toggle, Python edit, or second ledger. Validate selected Owner and unselected Observer with isolated fixtures; 5452 does not switch the live host.
2. **One binding per attempt.** Resolve before process or frame inspection. Carry the same session, terminal, project and host identity through effects. Revalidate after awaited observations and at the guarded drain and input dispatch. Preserve caller and machine admission before native mutation. Reuse per-terminal coordinator serialization and `VerifiedWriteGuard`. A failure or stale row must not select a replacement or retry an uncertain input. An unbound context-only row receives zero effects.
3. **Foreground and composer parity.** Use existing process birth, group/TTY, descendant and argv inspection off the async executor. The foreground module reads actual executable paths through procfs on Linux and the existing libc `proc_pidpath` pattern on macOS, and requires those paths to match the canonical install tree. Neither argv nor a basename proves executable identity. Port direct, versioned and SRT admission cases. Use `ManifestSet`, `CompiledManifest::detect/match_rule`, `IdleDetector::composer_read` and existing ANSI stripping. Preserve Python gate order: foreground, ledger if requested, bounded ANSI snapshot, last nonblank plain-text credential prompt, then whole-pane activity and frame checks when requested. Manual send_keys still checks terminal integrity when idle gating is off. A busy rule error refuses, even if another rule reports idle. Report no raw frame or credential contents.
4. **Drain and release.** Only casefolded pure named clear keys can drain daemon-held text. Keep the Python sized erase and provider clear sequence, readback verdict, typed failures and recovery. Use the verified composer-key path for bounded steps; extend its key representation for clear steps it cannot express. Revalidate the binding and compare the ledger observation at dispatch and before recording the drain, preserving newer ledger state. A successful drain returns cleared without an ordinary write. An operator draft's clear key remains an ordinary explicit write. Release uses the same bound resolver and guarded ledger mutation, with no probe, drain or input. Keep self-release, missing terminal and unavailable ledger responses.
5. **Port record.** Mark L1 and L2 implemented in the Owner route, closed at TERM-HOST activation, and state their pre-switch worker scope. No schema, descriptor, dependency, bundled definition or Python changes.

**Replay inventory**

The Rust names below group cases from `test_terminal_send_keys_gate.py`. Retain one asserted ID per source parameter tuple, preserving each `REFUSALS` ID verbatim. Apply the same expected code, recovery, order and write count. Run the relevant `REFUSALS` subsets again with the appropriate flags and public route.

- `foreground_node_matrix` covers `test_node_claude_counts_only_as_the_seats_own_foreground_process` (script × seat × busy, 32).
- `gate_refusals` covers `test_refuses_a_target_that_cannot_take_keys` (27 `REFUSALS`). `gate_without_idle_check` covers `test_without_the_composer_gate_an_occupied_or_busy_composer_takes_keys` and `test_without_the_composer_gate_an_unsafe_target_is_still_refused` (the same IDs in the two partitions).
- `gate_idle_and_credential_position` covers `test_admits_a_target_showing_an_idle_agent_composer`, `test_a_password_line_above_an_idle_prompt_is_not_a_credential_prompt`, and `test_missing_manager_or_registry_refuses`.
- `foreground_install_tree` covers `test_only_the_installed_grok_or_a_sibling_build_beside_it_is_an_agent_cli` (5 with missing-path assertions), `test_claude_builds_follow_the_path_launchers_install_tree` (8), `test_a_program_named_like_an_agent_cli_is_not_one` (5), `test_admits_an_idle_composer_on_a_superseded_claude_build` (direct and symlink), `test_refuses_an_unknown_versioned_binary` (other-tree, non-version-name, look-alike-tree), and `test_refuses_a_versioned_path_that_does_not_exist`.
- `gate_activity_error` covers `test_a_busy_rule_timeout_over_a_hook_denial_refuses`, using a deterministic native match issue.
- `public_gate_routes` covers `test_public_send_keys_writes_to_an_occupied_or_busy_composer` and `test_public_send_keys_refusal_never_writes` (the two partitions), `test_public_send_keys_delivers_to_idle_cli_composer` (capable/operator), `test_public_send_keys_applies_the_composer_gate_to_the_operator`, and `test_occupied_composer_refusal_names_a_recovery_route` (held/draft/unknown).
- `gate_held_drain` covers `test_clear_key_drains_a_held_compact_so_a_later_handoff_does_not_replay_it` (both casings), `test_clear_key_drains_a_held_wake_line_so_the_next_wake_types_fresh`, `test_only_a_pure_clear_key_drains_a_held_composer` (4), and `test_a_clear_key_reaches_an_operator_draft_as_an_ordinary_write`.
- `gate_empty_ledger_safety` covers `test_a_bare_shell_or_credential_prompt_is_refused_with_an_empty_composer` (both) and `test_a_visible_draft_refuses_an_idle_agent_composer`.
- `foreground_srt_matrix` covers `test_srt_runner_admits_npm_claude_only_as_the_seats_own_provider` (4 × 3), `test_srt_runner_admits_an_idle_composer_on_its_native_claude_child`, `test_srt_runner_counts_only_the_seats_own_recorded_provider` (3), `test_srt_runner_refuses_without_a_live_agent_cli_child` (5), `test_a_runner_copy_outside_the_installed_root_admits_nothing`, and `test_srt_admission_leaves_the_composer_checks_in_force` (3).
- `bound_gate_effects` adds L1 rows for a live context-only unbound pane and deterministic binding loss between read and gate, frame and drain, and gate and write. Assert no effect on an unbound or successor pane. Retain the bound controls and the original #27061 passing assertions.
- `bound_release_effects` adds L2 rows for a context-only unbound pane and changed binding with unchanged complete ledger and zero pane I/O. Positive control releases the bound target entry only. Preserve public self-release refusal.
- `gate_owner_selection` checks Observer worker delegation, Owner native dispatch, and unavailable Owner refusal without worker calls.

Consumers unchanged:
- `crates/gdaemon/src/serve.rs` — no-edit-reason: the owner selection is internal to run_adopting and does not change its signature.
- `crates/gdaemon/src/serve/entry.rs` — no-edit-reason: existing runner and startup arguments already select the supervisor form.
- `crates/gsessions/src/http/control.rs` — no-edit-reason: release keeps its port, target lookup and response shape.
- `crates/gsessions/src/mcp/control.rs` — no-edit-reason: release keeps its port, target lookup, self-release check and response shape.
- `crates/gdaemon/src/hook_handlers/continuation_delivery.rs` — no-edit-reason: existing verified composer-key behavior remains available with the same binding guard.

**Acceptance:**

- 1.1 - Native replay covers each Python tuple, preserving typed refusals, idle checks, recovery and clear behavior. test: `crates/gdaemon/src/terminal_tools/target_gate/tests.rs::gate_refusals`.
- 1.2 - A context-only terminal is untouched. A stale binding cannot redirect an effect. test: `crates/gdaemon/src/terminal_tools/target_gate/tests.rs::bound_gate_effects`.
- 1.3 - Release on an unbound target leaves the ledger unchanged, with bound control. test: `crates/gdaemon/src/terminal_tools/target_gate/tests.rs::bound_release_effects`.
- 1.4 - Owner selects the native gate and release after host admission. Observer uses the pre-switch adapter. test: `crates/gdaemon/src/terminal_tools/target_gate/tests.rs::gate_owner_selection`.
- 1.5 - TERM-1 L1/L2 state their native resolution and pre-switch scope. file: `docs/port/record.md`.

## 2. Verification and freezes

`kind: verification`

- RED 5451 is tests-only. Extend existing bound-pane and release fixtures to exercise L1/L2 against the old route and fail at the effect boundary. Stage source-derived replay inputs and their case inventory before production edits. Harness cases use synthetic terminals, process facts, frames and ledger observations. The existing no-bound guard already passes and is a control. A RED receipt identifies failing assertions and passing controls; a compile failure alone is not the regression witness.
- GREEN 5452 reruns RED and the complete replay inventory with the native owner injected. Pin exact tree and patch digests and report each effect counter. Use only assigned isolated fixtures and hub, with no calls to real panes or credentials.
- Run the whole `gobby-daemon --lib` and `gobby-daemon --test suite` independently. All changed gdaemon production modules reach the library and integration suite, including terminal tools, sessions, and worker wiring. Workspace all-targets also compiles transcript_check, which does not use these gate/release paths. Any verified-submit change also runs `gobby-terminals --lib --tests` with counts per binary. Apply fmt, Clippy `--all-targets -- -D warnings` for both packages, workspace all-targets check, and the changed-test quality audit. List each scope with nextest and count ignored separately. Build process fixtures from the exact candidate target.
- Lead approval precedes worktree creation and implementation. Readers #23401 and #23402 review this plan and the draft diff before freezes. Use `gobby-worktrees:create_worktree`, then `uv sync --frozen --offline` once. COORD assigns compile slot and isolated hub. Rust 1.98.0, locked/offline, nice 15, four jobs, test protection, load below 60.
