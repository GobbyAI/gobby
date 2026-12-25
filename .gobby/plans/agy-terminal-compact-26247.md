Plan artifact: `.gobby/plans/agy-terminal-compact-26247.md`

# #26247 AGY terminal compaction and handoff
**Plan ID:** agy-terminal-compact-26247

## 1 Prerequisites and decision record
`kind: framing`

R-RETIRE #25959 is live. docs/port/record.md:7507–7508 records the successful Dec 14, 2026 cut at 8:30:56 PM Central, commit 802daa151ef2db58056288bf3b482cb09dbd9a2e, receipt a15f3cd6 and unmarked Python-runner exit 78. The cut SHA is an ancestor of 0.9.0 and gobby#23332 released the task hold (82656244). This proves runner retirement, not native handoff delivery. D75 (record.md:669–673) retains the Python delivery owner until CP-WAVE5-CUT, which binds TERM-HOST and HOOK-3's native owner. Current checkout has only the CP-RUNNER-CUT checkpoint tag. Treat CP-WAVE5-CUT as the live activation dependency. Plan dormant Rust work against the D75 native seam once approved; refuse AGY staging while that owner is unbound. Do not change the worker op or accelerate the cut. Keep #26898's hook rows and all SessionStart handlers outside this task.

Choose bare /compact, then the existing receipt-gated get_handoff continuation. Google documents bare compact-and-stop, the v1.2.15+ CLI, its completion divider and the empty-conversation behavior. A trailing message can execute normally before the first response. The CLI hooks list exposes no compact lifecycle hook. The documented version is the vendor’s minimum for the command. Gobby’s qualified CLI version list is currently empty. The source for each future entry is the exact CLI version and attributable completion evidence captured in the coordinator-approved isolated AGY recording. [Compact command](https://antigravity.google/docs/commands/compact/) · [CLI hooks](https://antigravity.google/docs/hooks/?tab=cli)

## P1: AGY terminal handoff
`kind: framing`

### A1 Stage, observe and continue one AGY attempt (depends: #25959)
`kind: deliverable`
Category: code (backend, TDD)

Targets:
- `crates/gsessions/src/handoff_stage.rs::stage_terminal`
- `crates/gsessions/src/handoff_stage.rs::HandoffStageHost`
- `crates/gdaemon/src/hook_handoff_delivery.rs::*` — scope-reason: register the AGY terminal observer module at the delivery-owner boundary.
- `crates/gdaemon/src/hook_handoff_delivery/agy.rs`
- `crates/gdaemon/src/hook_handoff_delivery/command.rs::command_for_source`
- `crates/gdaemon/src/hook_handoff_delivery/owner.rs::deliver`
- `crates/gdaemon/src/hook_handlers/compact_continuation.rs::ContinuationJob::run`
- `crates/gsessions/tests/handoff_stage.rs::*` — scope-reason: extend the fake-host capability and stage-gate matrix.
- `crates/gdaemon/src/hook_handlers/compact_continuation/tests.rs::*` — scope-reason: extend the staged owner fixture and proof cases together.

Consumers unchanged:
- `crates/gsessions/src/ports.rs` — no-edit-reason: the new host capability defaults to unavailable, so the unbound host remains a refusal.
- `crates/gsessions/tests/processor.rs` — no-edit-reason: its fake host uses the default refusal and its existing provider cases retain their current path.

**Research context:**
- handoff_stage.rs:307–321 currently selects compact for Claude/Codex/Grok and compress for Droid, otherwise refuses (excerpt 8790ca1e64f05bcc8d1e0684a8711a1a9c1c3dc8fb482818316c122021b849ad). owner.rs:235–243 separately returns before claiming without command_for_source (excerpt 8cd04a06400c077e3e0284d01d584775d3ff899da78bf69e79e2d6f3bb88). Adding AGY to staging alone strands delivery.
- Existing StagedDelivery.observe_boundary feeds BoundaryRegistry.confirm_observed, receipt_staged_compact and schedule_for_attempt. The Codex rollout watcher and late read only understand Codex transcript boundaries. No Rust AGY adapter or parser exposes a compact boundary. The ingress AgyAdapter remains dedicated to documented hook inputs. The proposed AGY adapter is terminal-side, beside the D75 owner.
- gcode literal sweep 'stage_terminal|command_for_source|observe_compact_transcript' found set_handoff, owner.rs and the Codex watch. 'HandoffStageHost for' found UnboundHandoffHost plus the handoff_stage and processor fixtures. 'StagedDelivery {' found the owner and the native staged continuation fixture. Schedule_for_attempt callers are the staged owner, its Codex watch and tests. D75 owns production host binding; coordinate its concrete AGY capability and observer wiring at that seam in the same activation. Fixtures alone cannot establish reachability.

Implementation:
1. Default-deny AGY via the native host's per-seat capability. Admit a live, hosted interactive AGY process only when the native D75 stage/delivery binding is installed, slash commands are enabled and the supported CLI observation is available. Refuse unknown capability, older/disabled CLI, headless and unhosted without staging or terminal writes. Preserve stage validation, stop gates and attempt reuse. Both command selectors use exactly /compact for AGY. No new numeric limit; reuse existing owner deadlines and holds.
2. Feed evidence into the existing attempt-bound `observe_boundary` input. In the approved isolated recording, inspect the session-bound transcript, conversation state and checkpoint writes first. Prefer a fresh provider-written boundary attributable to the same external session, process epoch and armed attempt. If such a boundary exists, use it as the sole confirmation source. If the recording establishes that no attributable non-pane boundary exists, the fallback is a fresh provider-rendered divider and checkpoint statistics attributable to the exact armed bare command under the existing action hold. Start at the bound process’s pre-submit position. Admit only exact CLI versions documented in the qualification list with their recording and accepted proof source. Leave all unqualified versions off. Stale, quoted, unrelated, replayed, gapped or rebound evidence never confirms. Leave capability off and return to the lead with the recording if neither source meets the attribution requirement. Empty-conversation, cancellation, rejected and disabled outcomes never confirm, even if the seat becomes idle. A missing or ambiguous boundary follows the existing failed-attempt recovery gate. Recovery may confirm from retained attempt-bound evidence. It never retypes after uncertain submission.
3. Commit the existing receipt first and use schedule_for_attempt with the same scope and attempt. Send one retrieval-only continuation via the existing owner. For AGY, retain the marker while held until existing wake admission permits a safe continuation, and allow the existing durable mailbox fallback only on a positive pre-write refusal. After an ambiguous typed submission, preserve the receipt and allow argumentless manual retrieval; do not enqueue a second prompt. Keep acknowledgement and existing providers' ladder unchanged. get_handoff consumes the staged structured handoff once; explicit failed_attempt_id remains recovery only.

**Acceptance:**
- A1.1 - Supported interactive AGY stages and submits exactly one bare command. Headless, unavailable, unsupported and disabled cases send none. test: `crates/gsessions/tests/handoff_stage.rs::agy_compact_requires_native_interactive_support`.
- A1.2 - Only a fresh, attributed completion creates a receipt. Stale, duplicate, delayed, foreign, lost, empty-conversation, failed and cancelled evidence cannot consume or wake the wrong attempt. test: `crates/gdaemon/src/hook_handlers/compact_continuation/tests.rs::agy_compact_boundary_is_bound_to_the_attempt`.
- A1.3 - One safe continuation follows the receipt even across duplicate notifications and a hold. No second prompt on ambiguous submission. First same-session get_handoff finds the original payload; a second or concurrent read finds it empty. test: `crates/gdaemon/src/hook_handlers/compact_continuation/tests.rs::agy_continues_once_after_receipt_and_hold`.
- A1.4 - Native owner is reachable in the isolated D75 composition; before the cut AGY staging stays refused. Current provider cases stay green. file: `crates/gdaemon/src/hook_handoff_delivery/owner.rs`.
- A1.5 - A refused, empty-conversation or cancelled compact that returns the seat to idle leaves the staged handoff unconsumed and produces zero continuation prompts. test: `crates/gdaemon/src/hook_handlers/compact_continuation/tests.rs::agy_idle_without_compact_keeps_handoff_unconsumed`.

## 2 Verification and ruling
`kind: verification`

Before the tests-only RED freeze, record the current integration tip and list every A1 target plus any Rust fixture path added for the test. Compare that list with the changes in open gate pairs #26898 / 5377 remake, #27061, #27038 5341/5342, #27056, #26988 and #27060 against that tip. Send any overlap to the lead before freezing. Use synthetic AGY fixtures and only the sanitized material needed from the isolated recording. Exclude real account data and unsanitized CLI output. Freeze tests-only RED first. Use the existing gsessions staging fixture and daemon staged-owner fixture with a controlled fake AGY terminal, each on the coordinator-assigned isolated hub with GOBBY_TEST_PROTECT=1. Run cargo +1.98.0 nextest run --locked --offline -p gobby-sessions --test handoff_stage and the gobby-daemon compact_continuation tests, plus package fmt/check/clippy. Use nice -n 15 and CARGO_BUILD_JOBS=4 in the assigned compile window. Verify the native binding using an isolated host, retaining the actual version, compact signal and exact single receipt/continuation/read. Use existing proof admission for a real provider run, never an operator session. The lead accepted this plan with conditions (message a788c4cb), including dormant Rust work and D75 ownership of production binding and activation at CP-WAVE5-CUT. The coordinator assigns the compile and hub slot, isolated recording window, pair and readers. AGY remains refused if the recording cannot prove a boundary or the existing hold cannot preserve one continuation.
