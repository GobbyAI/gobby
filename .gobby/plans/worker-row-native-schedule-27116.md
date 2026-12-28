Plan artifact: `.gobby/plans/worker-row-native-schedule-27116.md`

# Native schedule and admission without a Python worker

**Plan ID:** worker-row-native-schedule-27116

## C1 Goal and result
`kind: framing`

Task #27116. Source read at `19bb092720`; the classification landing `d15da8e2d5` (#27163) is included.

Goal: when the Python worker is gone, every step of the worker rows still runs, at the same times, with the same order and error rules, and never on two owners.

Today, with start form `NoWorker`, the daemon does much less than the task describes:

- `crates/gdaemon/src/state.rs::worker_admission` returns nothing for `NoWorker`. `crates/gdaemon/src/serve/start.rs` (about line 275) therefore builds no recovery registry and no recovery progress, and (about line 604) no recovery driver.
- `BackendSupervisor::hold_without_child` in `crates/gdaemon/src/lifecycle/backend/portable.rs` only renews the lease and waits for a stop. It runs no recovery round and attaches no generation.
- So no worker row starts, and neither do the native generation groups (code-index sync and trigger) or native cron. Only groups that need the lease alone run, such as the test-schema sweep.

The plan consumes the native recovery outcome from #27317, attaches one native generation to the existing periodic driver, and takes first-run times and segment plans from the registry that already holds the group specs. It uses the existing scheduler.

Lead rulings 72043a5f and ad3558db assign the recovery round, retry and outcome publication to #27317. #27116 owns the native generation attachment, schedule and cohort admission, reporting and final startup refusal and hook gate. #27320 introduces no recovery slot for scheduling. #27256 and #27257 own the bindings identified below.

## C2 Decisions
`kind: framing`

- **D1 Authority.** The no-worker boundary carries a private capability bound to the outcome's lease, held write fence and generation. The supervising path may create it only in the explicit Rust `NoWorker` start form with an active lease and current write fence. A missing, late or malformed worker reply never creates it.
- **D2 Round ownership and attach.** Only #27317's supervise loop may run a no-worker recovery round. It publishes one outcome per round with lease and generation identity, succeeded, failed and skipped slots, and the ordered readiness facts required by the existing hook gate. #27116 consumes that outcome and attaches at most once per current generation.
  - The machine's PID claim allows one daemon process per machine home.
  - The hub's advisory lease allows one active daemon. Each acquisition raises the epoch, so fenced writes of an earlier holder are refused.
  - The loop holds the `stop_requests` lock for its whole life, so a second loop in the same process fails to start.
  - The startup gate ends the database connections of a predecessor before the round. An orphaned Python worker cannot keep writing.
  - The immutable final outcome and private proof name both lease epoch and supervisor generation. Recheck active lease, current write fence, outcome identity and committed stop before enqueue, at command consumption, and in the driver immediately before starting groups after previous-owner retirement. The driver's serialized lease/attachment state and stop fence govern the actual start. No lock spans retirement. Reject stale and duplicate commands. Recheck the same authority before the first execution under the new generation so a spawned task cannot outlive its admission.
- **D3 Skip proof.** A no-worker capability proves the absence of a Python owner only for its lease and generation. Still require a bound native owner and a ready receipt where applicable. All members of an atomic cohort must qualify. The worker proof path stays separate.
- **D4 Slot outcome.** A slot that did not succeed keeps its groups withheld for the whole generation, with the slot named in the group's status. It is never skipped silently. This is the rule the worker path has today (`missing_slot` in `crates/gdaemon/src/periodic/admission.rs`).
- **D5 Repeating a round.** #27317 alone owns retries. If HookInboxDrain or HookBarrierClassification ran and failed, the existing `crash_delay` precedes a fresh round on the same lease. A missing native owner causes no retry. Other ordinary failures stay degraded until the next round. Stop or lease loss ends the wait. #27116 reads these outcomes without starting recovery or adding timers. #23421 confirmed this ordering in 3edea35c under ruling 72043a5f, superseding the earlier next-lease retry wording for the two barrier slots.
- **D6 Schedule source.** First run, next run, segment plan, skip rule and error scope come from the group specs in `crates/gdaemon/src/periodic/registry.rs`, which `crates/gdaemon/src/periodic/steps.rs` fills. Leaf 1.2 corrects the rows whose times differ from Python.
- **D7 A step with no native owner.** Refuse the start and name every missing step and slot. A degraded start was rejected: groups such as the agent monitor stop at their first missing step under the skip rule, so a "degraded" daemon would lose recovery and expiry work and still look healthy.
  - The refusal is the last leaf, after the owners in C3 and C5 bind the applicable steps and slots. Until it lands, health names missing owners and each affected group remains withheld. #26054 selects `NoWorker` on the hub only after the completed inventory passes.
- **D8 Difference between D4 and D7.** A missing owner is a build fault and refuses the start. An owner that exists but fails at run time is an operating fault and withholds its groups.
- **D9 Front door.** Development and isolated `NoWorker` starts before leaf 1.5 remain ungated. Production cannot select that form until 1.5 is landed. In 1.5 install the closed native hook handle before accepting the first live request. Keep it closed while preflight runs and on refusal. Use one ordered readiness predicate for both forms. It observes completed barrier, a later qualifying hold-slot success, and then serving publication for the same current lease and generation. A set of succeeded slots cannot establish that order. The NoWorker serving event comes from its native supervisor after proven recovery. #27317's replay barrier and the worker form retain their existing behavior and replay scope.
- **D10 No new limit.** The plan introduces no new limit, so it adds no configuration key. It uses the existing backoff and the existing interval keys listed in C4.

## C3 Recovery slots
`kind: framing`

Prerequisites, by name. #27317 alone runs the recovery order. The final owner check consumes actual registrations and keeps skipped, failed and succeeded slots distinct.

| Slot | Native step today | Owner of the missing step |
| --- | --- | --- |
| PendingInteractionExpire | built, dormant (`hold_open_interactions/startup.rs`, about line 154) | #26013 activates it |
| FeedbackOrphanMark | none | #26037 |
| MemoryDreamReconcile | none | #26007 |
| WorktreeDeleteRecovery | none | #25998 (port map, R5 goal: until the chunk that ports worktree deletion takes it) |
| CommunicationsStart | none, and `services.communications_inbound_open` has no native form | #26040 |
| HookInboxDrain | yes (`hook_inbox_drain/registration.rs`) | Windows: #27211 |
| HookBarrierClassification | yes (`hook_inbox_drain/registration.rs`, #27163) | Windows: #27211 |
| RestartSessionReconciliation | none | #26037 |
| DeadHandoffResume (hold slot) | none | #26028 builds it, #26029 composes it |
| WakeReplayOpen (hold slot) | none | #25999 |
| AgentRunReconciliation | none | #26037 |
| SandboxReaping | none at the original source pin | #27256 |
| CompletionSubscriberRecovery (hold slot) | none | #26037 |
| CoreServices | needs none, always succeeds | not needed |
| NodeMachineLocalLifecycle | needs none, always succeeds | not needed |
| SystemAutomationStart | needs none, always succeeds | not needed |
| AgentLifecycleMonitor | none at the original source pin | #27256 |
| CronScheduler | yes, through the cron lease (`recovery/driver/cron_slot.rs`) | none needed |
| PipelineRecovery (hold slot) | none | #26031 |
| MemoryProjectionRepair | yes (`gmemory/src/projection_repair.rs`, about line 86) | none needed |
| RecoveryReady | the registry refuses a native registration | #27317 publishes the native readiness outcome |

Two facts for the owners:

- General hook admission in leaf 1.5 requires one of the four qualifying hold slots, the completed hook barrier and the supervisor serving publication. Individual groups use their own succeeded slots as soon as the current outcome is attachable.
- The recovery registry refuses a once-per-process step on a hold slot (`HoldSlotOncePerProcess`, `crates/gcore/src/recovery_step.rs` about line 241). The port map describes the pipeline step as once per process. #26031 must register it for every start and make it safe to repeat. The registry rule stays, because a hold slot that runs once cannot open a later round.

## C4 Worker-row inventory: groups
`kind: framing`

All groups start their next run after the previous one finishes. "Offset" is Python's fixed offset, computed from the group's offset name. A difference in the last column is corrected by leaf 1.2.

| Group | First run | Next run | Slots | Hub only | Native table today |
| --- | --- | --- | --- | --- | --- |
| metrics-cleanup | offset 24 s | 24 h | - | yes | wrong first run (0) |
| tool-result-cleanup | offset 18 s | 24 h | - | yes | wrong first run (0) |
| workflow-audit-cleanup | at once | 24 h | - | yes | same |
| metrics-archive | offset 165 s | 24 h | - | yes | wrong first run (0) |
| span-cleanup | at once | 24 h | - | yes | same |
| unmodeled-observation-cleanup | at once | 24 h | - | yes | same |
| loop-progress-cleanup | at once | 24 h | - | yes | same |
| memory-reconcile | offset 221 s | 24 h, or 5 min after a vector-store error | - | yes | wrong first run (0) |
| skill-retention-purge | offset 71 s (offset name `deleted-skill-purge`) | 24 h | - | yes | wrong first run (0) |
| chat-attachment-cleanup | at once | `chat.attachment_gc_interval_minutes` | - | yes | same (step cadence) |
| metric-snapshot | at once | 60 s | - | yes | same |
| resource-monitor | at once | 5 min | - | no | same |
| approval-timeout-expiry | 60 s | 60 s | PipelineRecovery | yes | same |
| hook-inbox-drain | at once | 60 s with up to 5 s of jitter | - | no | same (step cadence) |
| hook-quarantine-retention | at once | 1 h | - | no | same |
| hook-receipt-retention | at once | 1 h | - | yes | same |
| zombie-message-cleanup | at once | 6 h | - | yes | same |
| comms-message-cleanup | offset 194 s | 24 h | - | yes | wrong first run (0) |
| expired-isolation-cleanup | 1 h | 1 h | - | no | same |
| session-expire | at once | `session_lifecycle.expire_check_interval_minutes` | CoreServices; node: NodeMachineLocalLifecycle | no | fixed 1 h |
| session-process | at once | `session_lifecycle.transcript_processing_interval_minutes` | CoreServices; node: NodeMachineLocalLifecycle | no | same (step cadence) |
| session-kg | at once | `knowledge_graph_queue.interval_minutes` | CoreServices | yes | fixed 30 min |
| agent-monitor | 5 s | 30 s | AgentLifecycleMonitor | no | same |
| cron-tick | at once | `cron.check_interval_seconds` | CronScheduler | yes | native cron runtime |
| cron-cleanup | 6 h | 6 h | CronScheduler | yes | native cron runtime |
| system-automation (120 s limit per run) | at once | `system_loops.automation.interval_seconds` | SystemAutomationStart, PipelineRecovery | yes | fixed 60 s |
| model-metadata-refresh | at once | 24 h | - | yes | same |
| provider-capability-refresh | at once | 24 h; built only when `provider_capabilities.refresh_enabled` | - | yes | no condition |
| mcp-oauth-keepalive | at once | 60 s | - | no | same |
| code-index-maintenance | `code_index.maintenance_interval_seconds` | same key; built only when `code_index.enabled` | - | yes | fixed 1 h, no condition |
| service-health | at once | 60 s | - | yes | same |

The intervals are in `crates/gdaemon/src/periodic/steps.rs` (`ROWS`, about lines 41-99) and in `src/gobby/worker/periodic/`. The recorded contract is `tests/contracts/periodic/loop_list.json`.

## C5 Worker-row inventory: steps
`kind: framing`

75 steps. 26 have an active native owner and 49 do not. Steps are in group order. "Skip" means that an error skips the later steps that share its error scope. "Entry" is a row of `NATIVE_STEPS` in `crates/gdaemon/src/periodic/natives.rs`, with the approximate line of its cut.

| Group | Step | Error rule | Native owner | Missing step owned by |
| --- | --- | --- | --- | --- |
| metrics-cleanup | tool-metrics-cleanup | no skip, pass | none | #25989 |
| tool-result-cleanup | tool-result-cleanup | no skip, pass | none | #26041 |
| workflow-audit-cleanup | workflow-audit-retention | no skip, pass | entry :472 | - |
| metrics-archive | metrics-archive | no skip, pass | none | #25989 |
| span-cleanup | span-cleanup | no skip, pass | none | #25989 |
| unmodeled-observation-cleanup | unmodeled-observation-cleanup | no skip, pass | none | #25989 |
| loop-progress-cleanup | loop-progress-cleanup | no skip, pass | entry :480 | - |
| memory-reconcile | memory-reconcile | no skip, pass | none | none (#26006 is closed) |
| skill-retention-purge | skill-retention-purge | no skip, pass | entry :525 | - |
| chat-attachment-cleanup | chat-attachment-sweep | no skip, pass | entry :543 | - |
| metric-snapshot | metric-snapshot | no skip, pass | none | #25989 |
| resource-monitor | resource-monitor | no skip, pass | none | #25989 |
| approval-timeout-expiry | approval-timeout-expiry | no skip, pass | none | #26031 |
| hook-inbox-drain | hook-inbox-drain | skip, pass | entry :562 (not Windows) | Windows: #27211 |
| hook-inbox-drain | hook-inbox-prune | skip, pass | entry :572 (not Windows) | Windows: #27211 |
| hook-quarantine-retention | hook-quarantine-retention | no skip, pass | entry :581 (not Windows) | Windows: #27211 |
| hook-receipt-retention | hook-receipt-retention | no skip, pass | entry :551 | - |
| zombie-message-cleanup | zombie-message-cleanup | no skip, pass | none | #25999 |
| comms-message-cleanup | comms-messages | skip, pass | entry :590 | - |
| comms-message-cleanup | comms-message-attachment-files | skip, pass | entry :599 | - |
| comms-message-cleanup | delivered-mailbox-retention | skip, pass | none | #25999 |
| comms-message-cleanup | comms-old-attachments | skip, pass | none | #26040 |
| expired-isolation-cleanup | expired-worktrees | skip, pass | none | #25998 |
| expired-isolation-cleanup | expired-clones | skip, pass | none | #25998 |
| expired-isolation-cleanup | remote-workspace-expiry | skip, pass | none | #25998 |
| expired-isolation-cleanup | missing-isolation-records | skip, pass | none | #25998 |
| expired-isolation-cleanup | isolation-registry-reconcile | skip, pass | none | #25998 |
| session-expire | idle-inactive-sessions | skip, expire-pass | entry :481 | - |
| session-expire | expire-orphaned-handoffs | skip, expire-pass | entry :482 | - |
| session-expire | compact-workflow-prune | skip, expire-pass | entry :490 | - |
| session-expire | expired-session-state | skip, expire-pass | none | #26013 |
| session-expire | expire-stale-sessions | skip, expire-pass | entry :491 | - |
| session-expire | retire-hook-effects | no skip, expire-pass | entry :499 | - |
| session-expire | prune-startup-marks | skip, expire-pass | entry :507 | - |
| session-expire | prune-thread-hosts | skip, expire-pass | none | #26029 (port map, HOOK-3 registration) |
| session-expire | expire-empty-sessions | skip, expire-pass | entry :508 | - |
| session-expire | prune-empty-sessions | skip, expire-pass | entry :509 | - |
| session-expire | soft-deleted-definition-purge | no skip, definition-purge | entry :517 | - |
| session-expire | dream-hidden-purge | no skip, dream-purge | none | #26007 |
| session-expire | dream-run-history-prune | no skip, dream-purge | none | #26007 |
| session-expire | prompt-file-cleanup | no skip, prompt-files | none | #26001 |
| session-process | transcript-processing | no skip, pass | entry :534 | - |
| session-kg | graph-queue | no skip, pass | none | none (#26006 is closed) |
| agent-monitor | credential-rotation | skip, reconcile-callback | entry :456 | - |
| agent-monitor | reconciliation-pending-reclassify | skip, reconcile-callback | none: `agent_monitor.rs` only wraps worker calls | none (#26002 is closed) |
| agent-monitor | parked-non-task-resume | no skip, resume-callback | none | #26037 |
| agent-monitor | reconcile-pending-terminations | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | reap-stale-pending | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | trust-prompts | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | loop-prompts | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | approval-prompts | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | queued-continuation-prompts | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | periodic-enters | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | attention-agents | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | unhealthy-agents | skip, monitor-pass | entry :440 | - |
| agent-monitor | daemon-stop-orphans | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | terminal-run-sessions | native: no skip, own scope | built, dormant (entry :448, `cut_active` is false) | #27336 activates the sweep after #26036 supplies the production terminal host. #27249 owns the dormant sweep. |
| agent-monitor | initialization-timeout | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | idle-agents | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | provider-stalls | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | completed-task-agents | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | autonomous-stuck-agents | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | dispatch-mutex-refresh | skip, monitor-pass | none | none (#26002 is closed) |
| agent-monitor | acknowledged-stale-sweep | no skip, monitor-pass | none | none (#26002 is closed) |
| cron-tick | check-due-jobs | no skip, pass | native cron runtime (`cron_runtime.rs`, about line 59) | - |
| cron-cleanup | run-history-cleanup | no skip, pass | native cron runtime | - |
| system-automation | stale-claim-sweep | skip, tick | entry :464 | - |
| system-automation | pipeline-maintenance | skip, tick | none | #26031 |
| model-metadata-refresh | fetch-models | skip, pass | none | #25985 |
| model-metadata-refresh | replace-model-metadata | skip, pass | none | #25985 |
| model-metadata-refresh | coverage-audit | no skip, pass | none | #25985 |
| provider-capability-refresh | provider-capability-refresh | no skip, pass | none | #25985 |
| mcp-oauth-keepalive | oauth-keepalive | no skip, pass | none | #26038 |
| code-index-maintenance | code-index-maintenance | no skip, pass | entry :607 | - |
| service-health | graph-ping | no skip, pass | none | #25989 |

"None" was checked by searching `crates/` for each step name. A few helper functions exist, for example `expire_zombies` in `crates/gagents/src/messaging/mailbox.rs`, but none is bound as a periodic step.

The original source pin had 19 unbound steps and two slots without an open owner. The two memory steps are assigned to #27257. The 17 agent-monitor steps, SandboxReaping and AgentLifecycleMonitor are assigned to #27256. Earlier rows marked “none (#26006 is closed)” or “none (#26002 is closed)” identify the original unbound state. These successor tasks now own the bindings:

- memory-reconcile and graph-queue: both passes are in `crates/gmemory/src/background.rs` (`run_reconcile_fixture`, `run_graph_queue_fixture`). The only caller found is `crates/gmemory/tests/background.rs`.
- reap-stale-pending and acknowledged-stale-sweep: parts in `crates/gagents/src/stale.rs`. initialization-timeout: `crates/gagents/src/init_timeout.rs`. reconcile-pending-terminations: `crates/gagents/src/retry.rs`. idle-agents: the recency read in `crates/gagents/src/idle_activity.rs`. Each header says the module is dormant, and the first three name what a caller must do first.
- SandboxReaping: the reaper is in `crates/gdaemon/src/nodes/agents/sandbox/reaper.rs`. No production code registers it for the slot.
- The other agent-monitor steps were not checked for unbound code.

Binding the missing steps and slots belongs to the named owner tasks. Leaf 1.5's inventory test requires their applicable registrations to be active.

## C6 The cut from worker to no-worker
`kind: framing`

The start form is fixed when the process starts, so the cut is always a process restart: commit A of #26054 changes the compiled default, and `gobby cutover` installs it and restarts the daemon.

- **No double run.** The old process ends its generation, waits for the worker to exit, and then releases the lease and the PID claim. The new process does nothing until it holds both. If the old process died instead, the startup gate ends its database connections, and the raised epoch refuses its fenced writes.
- **No missed run.** Group timers live in memory in both forms. A start runs each group at its first-run time, so a restart can bring a run forward but cannot lose one. This is today's behaviour, and every step already tolerates an early repeat.
- **Restart in the middle of a round.** The unfinished round leaves no "done" mark. The next process runs a full round again. Once-per-process steps run again, as they do today. Cron runs that were in flight are settled by the cron lease's own recovery before the tick starts.
- **Restart in the middle of a group.** The steps that finished stay finished and the group runs from its first step at its next first run.
- **Going back.** There is no rollback path (ruling 36). A fault is fixed forward.

## C7 Fit with neighbouring tasks
`kind: framing`

- **#26175 (Windows start)** keeps its own scope, which is start-up only. It needs nothing from this plan to reach ready. Afterwards, Windows gets the round, the generation and the schedule from leaves 1.1 to 1.4, because their code is not Unix-only. The Windows compile legs (#26184) prove that it builds. Until leaf 1.5, Windows starts and shows its gaps.
- **#27317** owns the portable no-worker recovery round, retries, fresh progress, readmission after lease retirement, and publication of the outcome consumed in 1.1 and 1.5. **#27320** has no scheduler slot. Its CLI summary gate remains state-owned.
- **#27256** binds the 17 missing agent-monitor steps and two recovery slots. **#27257** binds memory-reconcile and graph-queue, sets the memory-reconcile 221-second first run in `periodic/steps.rs::ROWS` and returns the five-minute retry through `NativeOutcome::next_delay`. #27300 activates the native memory family. Leaf 1.5 requires actual active bindings.
- **#27211** binds the three hook steps on Windows, and its owner must also confirm the two hook recovery slots there. Leaf 1.5 depends on it, because the refusal would otherwise stop every Windows start.
- **#26054 (daemon without Python)** is the last cut this plan must land before, at its commit A. Leaf 1.5 lands after #26043, when the wave 5 owners are active, and before the review #26053 that guards #26054. The coordinator adds the edge "#26053 blocked by leaf 1.5" when the leaves are filed.
- **#27275 and #27334** must land before native cron activation. Leaf 1.5 needs the bound cron owners and the fix from **#27295** in the running build before enabling unhealthy-agents. The production activation steps of #27275, #27334 and #26054 commit A must wait for landed leaf 1.5 wherever they select NoWorker. Separate landing the prerequisite code from production activation to keep the dependency order acyclic.
- **#26055** deletes the Python code later and needs nothing here.

## P1: Schedule and admit natively without a worker
`kind: framing`

The leaves land in number order. They share files, so each depends on the one before it.

### 1.1 Attach a fenced native generation from recovery (depends: #27317)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/lifecycle/backend.rs::*` — scope-reason: the generation source and shared imports lose their Unix-only gates; one module line
- `crates/gdaemon/src/lifecycle/backend/portable.rs::*` — scope-reason: consume the #27317 outcome at the recovery-to-attach boundary
- `crates/gdaemon/src/lifecycle/backend/periodic.rs::*` — scope-reason: the cohort functions move out and two module lines come in
- `crates/gdaemon/src/lifecycle/backend/periodic/cohorts.rs`
- `crates/gdaemon/src/lifecycle/backend/periodic/native_generation.rs`
- `crates/gdaemon/src/lifecycle/no_worker.rs`
- `crates/gdaemon/src/lifecycle/mod.rs::*` — scope-reason: one module line
- `crates/gdaemon/src/lifecycle/ownership.rs::*` — scope-reason: the owner proof gets its no-worker form
- `crates/gdaemon/src/periodic/driver.rs::*` — scope-reason: an attachment may carry the no-worker authority instead of a worker port
- `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs`

**Granularity:** the generation authority, portable supervisor call site, proof and attachment change together. Keep them in one testable leaf. Move the cohort helpers unchanged before adding production attachment logic to keep the original file under the line limit. Recovery is the separate prerequisite #27317.

**Research context:**

- #27317 owns startup recovery, lease-retirement ordering, retries, the authoritative generation number and readiness publication. Its outcome is immutable per round. Consume the final outcome of the round selected by that supervisor for attachment. A retryable intermediate outcome updates recovery reporting and does not attach. A non-retryable degraded outcome permits only groups with their own successful prerequisites. A skipped slot never satisfies a prerequisite. #27317's exact type is a dependency of this leaf and the round interface needs a security pass before implementation.
- Reuse the existing portable supervision boundary. Today `portable.rs:33–34` enters `hold_without_child` and lines 56–68 hold the stop-request lock and pulse the lease (excerpt `a03f4215530ea96743e4f15ef25eb98cc5ee03cccb6c89ecba27abe3e875b54e`). Check `NoWorker`, the Rust runner, the outcome's current generation and lease, the active lease watch, the held write fence and pending stop at attachment. Reject replay of the same outcome. Preserve pulse/stop ownership in #27317 and retire old tasks before readmission using the existing driver retirement.
- Attach by reusing the outcome's generation, without allocating a second one. Carry a private no-worker authority on the native attachment; it can establish absence of a worker for the matching lease and generation. No exchange client or worker proof is synthesized. In this leaf generation-native and mapped lease-native groups use their real prerequisites and native owner receipts. In leaf 1.3 the same attachment admits WorkerRows. The cron lease keeps its own prerequisite and ownership checks.
- Existing driver attachment has a worker-specific `wait_open` and worker schedule exchange, plus an independent message for native groups after unsettled owners are checked (`periodic/driver.rs:616–650`, excerpt `e09ee5c9aaa73083873078496e88d8a4e573f152cd0bfd73a986d4b1f1205e69`). Preserve the previous-owner exclusion and worker behavior. Keep the native proof on both the queued attachment and the subsequent ready-to-start command. In the driver command loop, validate that proof and stop state when it consumes the attachment and again when it consumes the ready command after retirement. A detached, stopped or superseded generation cannot enter group start. Carry the existing write fence and native stop signal to group execution. The native branch sends no worker exchange and uses the current outcome's succeeded slots. No public native hook gate in this leaf.
- `services.communications_inbound_open` is currently a worker op after the first qualifying hold slot (`lifecycle/recovery/order.rs:525–542`, excerpt `5d07fdd02b32d28edf4f01f7f68f347803e6f9d9c5004b14f3e73d966dcda629`). #26040 owns the native communications binding. Worker `RecoveryReady` uses a decoded worker ready flag and no failed steps (lines 575–594 in the same excerpt). Read #27317's native outcome for that readiness fact. No synthetic reply or skip receipt.
- Reuse the supervisor rig in `lifecycle/backend/periodic_tests.rs`. Use synthetic steps, lease transitions and stop barriers. Run `cargo nextest run -p gobby-daemon -E 'test(no_worker)'`, the existing lifecycle recovery/backend tests, Clippy, formatting and the Windows compile legs.

**Acceptance:**

- 1.1.1 - RED on the current outcome producing no attachment. After GREEN the same outcome attaches once and a duplicate does not start a second generation. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::a_current_recovery_outcome_attaches_once`.
- 1.1.2 - Worker form, Python runner, stale lease or generation, absent fence and lost lease all refuse native authority. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::authority_needs_the_start_form_and_the_held_fence`.
- 1.1.3 - Stop or lease loss between publication and attachment starts nothing. Also pause previous-owner retirement after enqueue, commit stop or lose the lease, then release retirement and assert that no stale group starts. A fresh-generation control starts once after retirement. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::a_lost_lease_or_committed_stop_prevents_attach`.
- 1.1.4 - A retryable outcome never attaches. The final degraded outcome withholds dependent groups for failed or skipped slots. Groups with the required successes run. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::only_the_final_outcome_admits_eligible_groups`.
- 1.1.5 - The proof names its own lease and generation and cannot satisfy a missing binding. Existing worker schedule, recovery and retirement controls pass. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::the_no_worker_proof_is_bound_to_its_generation`.

### 1.2 Native first-run, interval and build rules equal Python's (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/periodic/steps.rs::*` — scope-reason: corrected first-run values and per-group configuration rules
- `crates/gdaemon/src/periodic/registry.rs::*` — scope-reason: the group spec carries its configuration rule
- `crates/gdaemon/src/periodic/driver/group_task.rs::*` — scope-reason: the next delay falls back to the group's configuration rule
- `crates/gdaemon/src/periodic/steps/tests.rs::*` — scope-reason: the table test compares every recorded cadence field

**Research context:**

- At the original source pin, `ROWS` in `steps.rs` stores zero as the first run of six groups and the worker supplies the offset. In NoWorker the table is the source. #27257 owns the memory-reconcile value of 221000 ms. Recheck the merged base and preserve that binding.
- Python's rule is `1 + (blake2s(name, 4-byte digest, big endian) mod 300)` seconds, in `src/gobby/runner_maintenance_recurring.py::_deterministic_startup_delay`. The names are fixed, so the table stores the results. This leaf owns the other five values computed on 2026-12-25 with Python's own hash: metrics-cleanup 24000 ms, tool-result-cleanup 18000 ms, metrics-archive 165000 ms, skill-retention-purge 71000 ms (offset name `deleted-skill-purge`), comms-message-cleanup 194000 ms.
- Rejected: hashing in Rust. No crate in the workspace uses BLAKE2, and six constants do not justify a new dependency.
- Next run from configuration: session-expire uses `session_lifecycle.expire_check_interval_minutes`, session-kg uses `knowledge_graph_queue.interval_minutes`, system-automation uses `system_loops.automation.interval_seconds`, and code-index-maintenance uses `code_index.maintenance_interval_seconds` for both its first and its next run. The value is read from the configuration epoch captured for each attempt, as Python does. `CapturedCadence` in `registry.rs` already has the right shape for a step. This leaf gives a group the same kind of rule. A step's own cadence wins over the group's.
- The three groups that already have a step cadence (chat-attachment-cleanup, session-process, hook-inbox-drain) and the two cron groups keep their current source.
- Build conditions read once at start, as in Python: `provider_capabilities.refresh_enabled` and `code_index.enabled`. When false, the group is not built. Conditions on a service, such as a configured memory store, stay with the step's owner, who uses the existing ready receipt.
- The memory-reconcile retry after 5 minutes needs no table rule. `NativeOutcome::next_delay` already lets a step set its next delay, so its owner returns it.
- In the worker form nothing changes: the worker's reply still supplies first run and plan.
- Planned checks: `cargo nextest run -p gobby-daemon -E 'test(periodic::steps)'` and `-E 'test(periodic::driver)'`. The table test must fail first on the owned offsets. #27257's regression covers the memory offset and retry.

**Acceptance:**

- 1.2.1 - Each group's first run, next run, slots, hub-only flag and time limit equal the recorded loop list, with the five owned offsets checked by value. test: `crates/gdaemon/src/periodic/steps/tests.rs::first_run_and_interval_match_the_loop_list`.
- 1.2.2 - Each configuration-driven group takes its next delay from the epoch captured for the attempt, and code-index-maintenance also takes its first run from its key. test: `crates/gdaemon/src/periodic/steps/tests.rs::group_intervals_follow_the_captured_configuration`.
- 1.2.3 - A group whose build condition is false is not built, and the condition is read once at start. test: `crates/gdaemon/src/periodic/steps/tests.rs::a_disabled_group_is_not_built`.

### 1.3 Native schedule and admission of worker rows (depends: 1.2)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/periodic/admission.rs::*` — scope-reason: admission splits into the worker source and the native source over shared gate checks
- `crates/gdaemon/src/periodic/admission/native.rs`
- `crates/gdaemon/src/periodic/driver.rs::*` — scope-reason: the attach task picks the native source for the no-worker authority
- `crates/gdaemon/src/periodic/tests/native_schedule.rs`
- `crates/gdaemon/src/periodic/tests.rs::*` — scope-reason: one module line

**Research context:**

- `admit_generation` in `admission.rs` (about line 77) does four things: it withholds rows whose slot is missing, asks the worker for first runs and plans, checks that the reply agrees with the bound natives, and checks the owner proof. It returns `Admission` with one `AdmittedGroup` (index, first run, plan) for each row to start. `Lease::admit` in `driver.rs` starts those and needs no change of shape.
- Native source: a new function `native_schedule` in `admission/native.rs`. It takes the registry, the succeeded slots, the captured configuration and `&NoWorkerAuthority`. The authority is a required argument, so the function cannot be called because a worker did not answer.
- For each worker row: apply the same `missing_slot` gate, resolve the first run by leaf 1.2's rule, and build the plan from the row's segments in order. A bound step is already a native segment after `split_python`, with its own skip rule and error scope (`GroupSpec::native_error_rule`).
- A row with any step that has no native owner is not started. Its status is `withheld:no_native_owner:<step>`, naming the first such step. The whole row waits, because running the steps after a gap would break the order and skip rules. Do not reuse `Lease::native_plan`: it drops Python segments without a word.
- A step bound through the worker-only form (`BoundStep` with a worker, as `agent_monitor.rs` binds the reclassification step) counts as having no native owner. Without a worker its `run` only returns an error.
- A row that was not built is `withheld:not_built`, as today. A cohort is admitted whole or not at all, by the existing owner checks with the no-worker proof.
- The hook inbox drain and prune pair is one atomic row. It is the first consumer named by the task.
- Restart: there is no saved schedule. A new generation starts every group at its first run, which is today's behaviour.
- Lease-native groups keep their due time across generations of one lease (`mapped_due`). That stays.
- Tests use made-up groups and steps. Only the table comparison in leaf 1.2 reads the recorded loop list.
- Planned checks: `cargo nextest run -p gobby-daemon -E 'test(native_schedule)'` and `-E 'test(periodic::)'` with unchanged counts for the worker form. The new tests must fail first, because worker rows show `withheld:no_schedule` after leaf 1.1.

**Acceptance:**

- 1.3.1 - Without a worker, a fully native row starts at its rule's first run and runs its steps in table order, and no worker request is made. test: `crates/gdaemon/src/periodic/tests/native_schedule.rs::a_native_row_runs_on_the_registry_schedule`.
- 1.3.2 - Skip rules and error scopes are the same as in the worker form for the same failures. test: `crates/gdaemon/src/periodic/tests/native_schedule.rs::error_rules_match_the_worker_form`.
- 1.3.3 - A row with one step that has no native owner does not start and names that step. A step bound only through a worker counts as such a step. test: `crates/gdaemon/src/periodic/tests/native_schedule.rs::a_row_with_a_missing_owner_is_withheld_by_name`.
- 1.3.4 - In the worker form, a missing or malformed schedule reply still starts no worker row. test: `crates/gdaemon/src/periodic/tests/native_schedule.rs::a_silent_worker_never_selects_the_native_schedule`.
- 1.3.5 - The drain and prune pair starts together or not at all. test: `crates/gdaemon/src/periodic/tests/native_schedule.rs::an_atomic_row_is_admitted_whole`.

### 1.4 Withheld groups and missing owners are visible in health (depends: 1.3)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/periodic/owners.rs`
- `crates/gdaemon/src/periodic/mod.rs::*` — scope-reason: one module line
- `crates/gdaemon/src/front_door/health.rs::*` — scope-reason: the health body gains the periodic report
- `crates/gdaemon/src/front_door/mod.rs::*` — scope-reason: the front-door state holds the report handle
- `crates/gdaemon/src/serve/start.rs::*` — scope-reason: the supervisor's report handle is passed to the front door
- `crates/gdaemon/src/lifecycle/backend/periodic/native_generation.rs`
- `crates/gdaemon/src/lifecycle/recovery/driver.rs::*` — scope-reason: the missing-slot list is published to the report
- `crates/gdaemon/src/front_door/health/tests.rs`

**Research context:**

- `Registry::statuses` holds each group's `withheld` reason. No route reads it now: only tests call it. So a withheld group is not visible to an operator.
- `with_admission_report` in `front_door/health.rs` (about line 164) already puts a `gdaemon` object with `admission` and `degraded` into the worker's health answer. With no worker, the answer comes from `unavailable_with_admission`.
- New `periodic/owners.rs` has one function that returns the missing owners for a run mode and platform: the steps of the rows that apply, and the recovery slots that apply. A step is missing when no active native owner is bound. A slot is missing when it has no native registration and is not one of the three that need none or the readiness slot. The function reads the registries. It keeps no list of its own.
- The report has two members. `withheld` maps a compiled group name to a fixed reason, with a compiled step or slot name only where needed. `missing_owners` lists compiled steps as `group/step` and compiled slots by name. Both are sorted. Build the projection from the closed reason and name types. Arbitrary worker refusal text and database errors in registry status are excluded from health, the generation warning and startup 503 responses.
- Both health answers carry it at `gdaemon.periodic`, in both start forms. In the worker form `missing_owners` is empty, because Python owns the rest.
- The degraded set gets the entry `periodic` when a no-worker generation has withheld a group for a failed slot or a missing owner. A group that configuration turned off does not count.
- One warning is logged per generation with the same names.
- Planned checks: `cargo nextest run -p gobby-daemon -E 'test(health)'` and the existing health tests. The new tests must fail first on the missing member.

**Acceptance:**

- 1.4.1 - Health names each withheld group with its reason, and each missing step and slot, with and without a worker. test: `crates/gdaemon/src/front_door/health/tests.rs::health_reports_withheld_groups_and_missing_owners`.
- 1.4.2 - A failed slot or a missing owner marks `periodic` degraded, and a group turned off by configuration does not. test: `crates/gdaemon/src/front_door/health/tests.rs::only_faults_mark_periodic_degraded`.
- 1.4.3 - The missing-owner function follows run mode and platform and reads the registries, so binding a step removes it with no other edit. symbol: `missing_owners`. file: `crates/gdaemon/src/periodic/owners.rs`.
- 1.4.4 - Inject distinct synthetic markers into stored worker refusal and database error fields. Health, warning capture and startup refusal expose only fixed reason values and compiled names. test: `crates/gdaemon/src/front_door/health/tests.rs::periodic_diagnostics_exclude_registry_error_text`.

### 1.5 Refuse a start with a missing owner and gate hooks on ordered readiness (depends: 1.4, #25985, #25989, #25998, #25999, #26001, #26007, #26013, #26028, #26029, #26031, #26036, #26037, #26038, #26040, #26041, #26043, #27211, #27256, #27257, #27275, #27295, #27300, #27334, #27336)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/lifecycle/backend/periodic.rs::*` — scope-reason: the refusal check sits between binding and the periodic start; the file is smaller after leaf 1.1's move
- `crates/gdaemon/src/lifecycle/backend/periodic/native_generation.rs`
- `crates/gdaemon/src/lifecycle/backend/periodic/refusal.rs`
- `crates/gdaemon/src/lifecycle/backend/portable.rs::*` — scope-reason: the hold loop returns the refused exit
- `crates/gdaemon/src/serve/start.rs::*` — scope-reason: the front door takes the admission handle in both start forms
- `crates/gdaemon/src/front_door/worker_admission.rs::*` — scope-reason: production hook admission reads the native ordered-readiness facts through the same predicate
- `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs`
- `crates/gdaemon/tests/startup_no_worker.rs::*` — scope-reason: hook admission without a worker now waits for the round
- `crates/gdaemon/tests/no_worker_owner_inventory.rs`

**Research context:**

- The production inventory must be empty for hub, node and Windows when this leaf lands. The heading gives explicit edges to the named outstanding binding owners in C3 and C5, including worktree recovery (#25998), thread-host pruning (#26029) and communications (#26040). It does not rely on inferred transitive dependencies from #26043. #27256 and #27257 own the agent-monitor, sandbox and memory bindings. #27300 activates native memory. #27211 owns the Windows hook bindings. Native cron needs #27275 and #27334. The running build must contain #27295 before native unhealthy-agents is enabled.
- The refusal: after `start_lease_work` binds the registry and before `periodic::start`, a no-worker start with a non-empty list calls the supervisor's `refuse` with the names, and starts no group. The hold loop then returns the refused exit before a round begins. The status is the existing sticky `BackendStatus::Refused`: the daemon stays up, and the front door answers 503 with the reason. A service manager therefore does not relaunch it in a loop.
- The inventory test builds the real periodic and recovery registries for hub and node using the production feature selection of the target. Run it on the deployment host and on a Windows runner after #27211. Emit the selected target and both mode inventories in the recorded validation, including the exact missing names on failure. The Windows compile legs still check build coverage. The runtime inventory result is the pre-cut proof that Windows has no binding gaps.
- The split into `refusal.rs` follows from size: move the check out of `crates/gdaemon/src/lifecycle/backend/periodic.rs` into the new `crates/gdaemon/src/lifecycle/backend/periodic/refusal.rs`, which stays small.
- Hooks: `hooks_admission` returns `Ungated` with no handle (`front_door/worker_admission.rs:489–496`, excerpt `a9319b980659c991790b49ddb7bd7399599b9e8c5a266e3c1e2b1e57de011214`). In this leaf every NoWorker front door gets the closed handle at construction, including before preflight and on a refused start. Route native readiness through the same ordered predicate as the worker. The current predicate moves from a completed seal to ReadyToServe on the first later success among DeadHandoffResume, WakeReplayOpen, CompletionSubscriberRecovery and PipelineRecovery, then opens on worker serving publication (lines 268–302, excerpt `5c047f0dfbf96ceefdfcecb504369d2a6e8f3f8889ad260953bdd9a0ae345f12`). For NoWorker, only the native supervisor's serving publication for the current proven recovery lease and generation satisfies that last fact. No worker listener or acknowledgement exists in that form. A readiness reducer must observe the ordered transitions, including when importing an outcome that records them. A previous lease, early publication, failed/omitted hold slot or incomplete barrier cannot open it. Refuse with the existing 503 until open. Bind accepted hooks to their original generation and write fence until they end or are refused. Preserve the replay marker exception within its current scope and #27317's separate native replay barrier.
- `ungated_native_hook_carries_mail_once_before_acknowledgement` in `crates/gdaemon/tests/startup_no_worker.rs` pins the ungated answer. It keeps its mail assertion and first waits for the round. The other tests in that file start an empty hub and must still reach ready.
- The worker form is unchanged by this leaf.
- Rejected: a degraded start that only reports the gap. See D7: a gap stops the later steps of its group, so sessions and agent runs would stop being recovered.
- Planned checks: `cargo nextest run -p gobby-daemon -E 'test(no_worker)'`, the integration files `startup_no_worker` and `no_worker_owner_inventory`, and the Windows compile legs. The refusal test must fail first, because a gap only degrades health after leaf 1.4.

**Acceptance:**

- 1.5.1 - During preflight and on a refused no-worker start, the first ordinary live hook gets 503 from the closed handle. The daemon refuses before the round or any group and names every missing step or slot using fixed reasons. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::a_missing_owner_refuses_the_start_by_name`.
- 1.5.2 - The production registries have no missing owner for hub and node. test: `crates/gdaemon/tests/no_worker_owner_inventory.rs::every_scheduled_step_and_slot_has_a_native_owner`.
- 1.5.3 - Table-test ordered and out-of-order facts in both forms. In NoWorker incomplete barrier, hold success too early and serving publication too early all keep an ordinary hook closed. The ordered case answers once under its current generation. Keep replay marker controls. test: `crates/gdaemon/tests/startup_no_worker.rs::native_hooks_wait_for_the_no_worker_round`.
- 1.5.4 - A stop or lease transition invalidates a queued native serving publication. A hook already admitted either ends or is refused under its original generation, and its writes are fenced after retirement. A fresh round restores admission without completing the old hook under the new generation. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::a_stale_outcome_cannot_open_native_hooks`.
- 1.5.5 - A Windows-target execution of the inventory test reports empty hub and node inventories using production bindings, alongside the Windows compile result. test: `crates/gdaemon/tests/no_worker_owner_inventory.rs::every_scheduled_step_and_slot_has_a_native_owner`.

## V1 Verification
`kind: verification`

- Each leaf: tests first with the failing run recorded, then the focused filters in its section, clippy and format for `gobby-daemon`, the Windows compile legs, and every touched production file under 1,000 lines. Database tests run on the isolated test hub only.
- Before #26054 commit A, the reviewer of #26053 checks four things: `gdaemon.periodic.missing_owners` is empty in a no-worker start on an isolated hub, no group is withheld for a slot, the inventory test is in the candidate's run, and hooks are refused before the round opens and answered after it.
- After the cutover: health shows an open admission and no withheld group, and each group with a first run under five minutes has a result.
- Checks run while writing this plan: source reading, task lookups, the source-pinned inventory and offset calculation, `uv run --no-sync gobby plans validate .gobby/plans/worker-row-native-schedule-27116.md -p /Users/josh/Projects/gobby` and `git diff --check` for the plan. Base plan validation passed. No build, test or expansion validation ran.
