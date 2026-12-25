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

The plan makes the daemon run one native recovery round, attach one native generation to the existing periodic driver, and take first-run times and segment plans from the registry that already holds the group specs. There is no second scheduler.

Lead ruling ee0db3d8 sets the scope: #27116 owns the no-worker recovery round, the native generation and schedule admission. The round and generation are the first leaf.

## C2 Decisions
`kind: framing`

- **D1 Authority.** "No Python owner exists" is proved by a value, `NoWorkerAuthority`, with private fields: the generation and the held write fence. One supervisor method creates it, and only when all of these hold: the start form is `NoWorker` (`without_child` cleared `spawns`), the runner mode is Rust, the supervisor holds a write fence, and the lease watch reads Active. A missing, late or malformed worker reply never creates it.
- **D2 Who may start a round, and why there is only one.** Only the supervise loop of the process that holds the lease may start a no-worker round.
  - The machine's PID claim allows one daemon process per machine home.
  - The hub's advisory lease allows one active daemon. Each acquisition raises the epoch, so fenced writes of an earlier holder are refused.
  - The loop holds the `stop_requests` lock for its whole life, so a second loop in the same process fails to start.
  - The startup gate ends the database connections of a predecessor before the round. An orphaned Python worker cannot keep writing.
  - The authority is checked again after the round and before the generation attaches. If the lease is lost in between, nothing attaches.
- **D3 Skip proof.** The owner proof gets a no-worker form built from `NoWorkerAuthority`. It proves every owner key, for its own generation only. The worker form is unchanged.
- **D4 Slot outcome.** A slot that did not succeed keeps its groups withheld for the whole generation, with the slot named in the group's status. It is never skipped silently. This is the rule the worker path has today (`missing_slot` in `crates/gdaemon/src/periodic/admission.rs`).
- **D5 Repeating a round.** An incomplete hook barrier caused by a step that ran and failed repeats the round after the existing `crash_delay` backoff, as the worker path does when it replaces the worker. A slot with no native owner is not repeated, because repeating cannot help. A fatal step error follows the existing `disposition`: back off, or refuse.
- **D6 Schedule source.** First run, next run, segment plan, skip rule and error scope come from the group specs in `crates/gdaemon/src/periodic/registry.rs`, which `crates/gdaemon/src/periodic/steps.rs` fills. Leaf 1.2 corrects the rows whose times differ from Python.
- **D7 A step with no native owner.** Refuse the start and name every missing step and slot. A degraded start was rejected: groups such as the agent monitor stop at their first missing step under the skip rule, so a "degraded" daemon would lose recovery and expiry work and still look healthy.
  - The refusal is the last leaf, because 49 steps and 13 slots have no active native owner now (one step and one slot of these are built but dormant). Until it lands, a no-worker start stays up and shows each gap as `withheld:no_native_owner:<name>`. Nothing ships on a hub in that state, because #26054 is the change that selects `NoWorker` there.
- **D8 Difference between D4 and D7.** A missing owner is a build fault and refuses the start. An owner that exists but fails at run time is an operating fault and withholds its groups.
- **D9 Front door.** Native hooks answer ungated in `NoWorker` today. Once every owner exists they must wait for the round, as they wait for the worker's round. The front door takes the admission handle in the last leaf, together with the refusal. Taking it earlier would refuse every hook, because no hold slot can succeed yet.
- **D10 No new limit.** The plan introduces no new limit, so it adds no configuration key. It uses the existing backoff and the existing interval keys listed in C4.

## C3 Recovery slots
`kind: framing`

Prerequisites, by name. "None" means that no open task owns the native step.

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
| SandboxReaping | none. The map gives it to #26002, which is closed without a production registration | none |
| CompletionSubscriberRecovery (hold slot) | none | #26037 |
| CoreServices | needs none, always succeeds | not needed |
| NodeMachineLocalLifecycle | needs none, always succeeds | not needed |
| SystemAutomationStart | needs none, always succeeds | not needed |
| AgentLifecycleMonitor | none | none (no map sentence names an owner of the slot) |
| CronScheduler | yes, through the cron lease (`recovery/driver/cron_slot.rs`) | none needed |
| PipelineRecovery (hold slot) | none | #26031 |
| MemoryProjectionRepair | yes (`gmemory/src/projection_repair.rs`, about line 86) | none needed |
| RecoveryReady | the registry refuses a native registration | leaf 1.1 answers it in the driver |

Two facts for the owners:

- Admission opens only after one of the four hold slots succeeds. Until one of #26028/#26029, #25999, #26037 or #26031 registers its step, a no-worker round cannot open.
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
| agent-monitor | terminal-run-sessions | native: no skip, own scope | built, dormant (entry :448, `cut_active` is false) | activation waits for a production terminal host; #27249 changes its commits only |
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

19 steps and two slots (SandboxReaping and AgentLifecycleMonitor) have no open owner. Part of their code exists from the closed tasks but is not bound, so their new tasks start from it:

- memory-reconcile and graph-queue: both passes are in `crates/gmemory/src/background.rs` (`run_reconcile_fixture`, `run_graph_queue_fixture`). The only caller found is `crates/gmemory/tests/background.rs`.
- reap-stale-pending and acknowledged-stale-sweep: parts in `crates/gagents/src/stale.rs`. initialization-timeout: `crates/gagents/src/init_timeout.rs`. reconcile-pending-terminations: `crates/gagents/src/retry.rs`. idle-agents: the recency read in `crates/gagents/src/idle_activity.rs`. Each header says the module is dormant, and the first three name what a caller must do first.
- SandboxReaping: the reaper is in `crates/gdaemon/src/nodes/agents/sandbox/reaper.rs`. No production code registers it for the slot.
- The other agent-monitor steps were not checked for unbound code.

Ports of the missing steps and slots are not leaves of this plan. Each belongs to the task in the last column. The rows marked "none" need a task before leaf 1.5 can pass, and leaf 1.5's inventory test fails until every one of them is bound.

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
- **#27211** binds the three hook steps on Windows, and its owner must also confirm the two hook recovery slots there. Leaf 1.5 depends on it, because the refusal would otherwise stop every Windows start.
- **#26054 (daemon without Python)** is the last cut this plan must land before, at its commit A. Leaf 1.5 lands after #26043, when the wave 5 owners are active, and before the review #26053 that guards #26054. The coordinator adds the edge "#26053 blocked by leaf 1.5" when the leaves are filed.
- **#26055** deletes the Python code later and needs nothing here.

## P1: Schedule and admit natively without a worker
`kind: framing`

The leaves land in number order. They share files, so each depends on the one before it.

### 1.1 No-worker recovery round and native generation
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/state.rs::*` — scope-reason: the admission writer is built for the Rust runner in both start forms
- `crates/gdaemon/src/serve/start.rs::*` — scope-reason: recovery registry, progress and driver wiring for both start forms; the front door keeps no handle in the no-worker form
- `crates/gdaemon/src/lifecycle/backend.rs::*` — scope-reason: the generation source and shared imports lose their Unix-only gates; one module line
- `crates/gdaemon/src/lifecycle/backend/portable.rs::*` — scope-reason: the hold loop runs the round, attaches the generation and then waits
- `crates/gdaemon/src/lifecycle/backend/monitor.rs::*` — scope-reason: the between-worker wait and backoff helpers lose their Unix-only gates
- `crates/gdaemon/src/lifecycle/backend/periodic.rs::*` — scope-reason: the cohort functions move out and two module lines come in
- `crates/gdaemon/src/lifecycle/backend/periodic/cohorts.rs`
- `crates/gdaemon/src/lifecycle/backend/periodic/native_generation.rs`
- `crates/gdaemon/src/lifecycle/no_worker.rs`
- `crates/gdaemon/src/lifecycle/mod.rs::*` — scope-reason: one module line
- `crates/gdaemon/src/lifecycle/ownership.rs::*` — scope-reason: the owner proof gets its no-worker form
- `crates/gdaemon/src/lifecycle/recovery/order.rs::*` — scope-reason: the order runs over a peer instead of a worker channel
- `crates/gdaemon/src/lifecycle/recovery/peer.rs`
- `crates/gdaemon/src/lifecycle/recovery.rs::*` — scope-reason: one module line
- `crates/gdaemon/src/lifecycle/recovery/driver.rs::*` — scope-reason: the driver lists slots with no native owner and reads proof from the peer
- `crates/gdaemon/src/lifecycle/recovery/driver/barrier.rs::*` — scope-reason: the drain and classification slots take the peer
- `crates/gdaemon/src/lifecycle/recovery/driver/cron_slot.rs::*` — scope-reason: the cron slot takes the peer
- `crates/gdaemon/src/periodic/driver.rs::*` — scope-reason: an attachment may carry the no-worker authority instead of a worker port
- `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs`

**Granularity:** more than six production files, and two lifecycle steps (round, then generation). Lead ruling ee0db3d8 makes them one leaf, first in order: a round without a generation has no visible effect, and a generation without a round has no recovered slots to admit on. The writer makes two commits: first the peer seam and the module move with unchanged behaviour, then the no-worker path.

**Research context:**

- Worker path to mirror: `BackendSupervisor::supervise_worker` in `crates/gdaemon/src/lifecycle/backend/worker_unix.rs` (about line 56). Its order is: prove the lease, `begin_round`, `run_pre_spawn`, prove the lease again, spawn, `note_spawned`, handshake, `run_order`, `attach_generation`. The after-healthy hooks run at `lifecycle/backend/handshake.rs` (about line 312).
- `RecoveryDriver::run_order`, `succeed_slot`, `ready_slot`, `complete_recovery`, `proved_startup_skips` and `run_slot` in `order.rs` touch the worker in five ways only: the start fence, one op call, the generation number, "is this owner key proved" and "record this owner skip". `drain_slot`, `classification_slot` and `cron_slot` use the same five.
- Peer: a new crate-private trait `RoundPeer` with those five methods. `WorkerPeer` wraps the current channel and session, and `run_order` keeps its signature by wrapping its arguments, so existing tests and callers do not change. `NoWorkerPeer` holds the authority. Its fence is set when the lease leaves Active or a stop is committed. It answers every op with a typed "no native owner" result, which becomes a failed slot with that reason. It never builds a reply that looks like a worker's.
- `services.communications_inbound_open` is called after the first hold slot succeeds. The no-worker peer logs it as a missing owner (#26040) and the round goes on, as it does today when the op fails.
- `RecoveryReady`: the registry refuses a native registration. For the no-worker peer the driver decides itself. With no failed step it marks the row ready, records the slot and runs the recovery-complete hooks. Otherwise it publishes the failed steps.
- Authority: `NoWorkerAuthority` in `no_worker.rs`. Private fields: generation and write fence. The only constructor is a supervisor method that checks four things: `spawns` is false, the mode is Rust, a fence is held, and the lease watch reads Active. A missing worker reply is not an input.
- One round only: the PID claim, the advisory lease with its rising epoch, the startup gate that ends a predecessor's connections, and the `stop_requests` lock that the hold loop keeps. The authority is checked again between the round and the attach.
- Hold loop: `begin_round`, `run_pre_spawn`, authority check, `note_spawned`, `run_order`, authority check, after-healthy hooks, attach, then today's wait. Every await goes through the lease pulse, by the rule for `supervise` in `crates/AGENTS.md`, so the lease keeps its heartbeat during a long round. A committed stop during the round ends in `end_without_worker`, as now.
- An incomplete barrier: if a step that ran failed, back off with `crash_delay` and repeat. If the cause is a missing owner, stop repeating, attach nothing and leave the slot named in the recovery progress.
- Generation: `native_generation.rs` holds `attach_native_generation`. It takes a number from `GenerationSource`, builds the no-worker owner proof, sets the cron lease's proof, and attaches with `attach_after_open`. No exchange client and no worker op client is published. In the periodic driver, `Attachment` carries a peer that is either a worker port or the authority. In this leaf the authority starts the generation-native groups and the mapped lease-native groups. Worker rows show `withheld:no_schedule` until leaf 1.3.
- Admission writer: built for the Rust runner in both forms and given to the recovery driver. The front door's `admission` field stays empty in the no-worker form, so hooks answer as they do today. Leaf 1.5 changes that.
- `crates/gdaemon/src/lifecycle/backend/periodic.rs` has 978 lines. Move its cohort functions (`Cohort`, `cohort_group`, `row_steps`, `contested_settings`, `plan_cohorts`, `publish_cohort`, about lines 375-547) into the new `crates/gdaemon/src/lifecycle/backend/periodic/cohorts.rs` before anything else changes there. They move unchanged.
- `crates/gdaemon/src/periodic/driver.rs` has 839 lines and must stay under 1,000.
- Rejected: a fake worker port that answers like Python. It would let a forged or empty reply count as proof.
- Rejected: skipping the round and treating every slot as succeeded. It would admit cron and agent work before recovery.
- Fixtures to reuse: the supervisor rig in `lifecycle/backend/periodic_tests.rs`, and the slot fixtures in `lifecycle/recovery/tests.rs`. Slots and steps in new tests are registered by the test with made-up family names.
- Planned checks: `cargo nextest run -p gobby-daemon -E 'test(no_worker)'`, then the filters `test(lifecycle::recovery)` and `test(lifecycle::backend)` with the same test counts as before the change. Clippy, format, and the Windows compile legs. The new tests must fail first, because no round runs today.

**Acceptance:**

- 1.1.1 - With native steps registered for every slot, a no-worker start runs one round in compiled order, marks the row ready and attaches one generation. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::no_worker_runs_one_round_then_attaches_a_generation`.
- 1.1.2 - The authority cannot be created in the worker form, in the Python runner mode, without a fence, or after the lease leaves Active. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::authority_needs_the_start_form_and_the_held_fence`.
- 1.1.3 - A lease lost or a stop committed during the round attaches nothing, and the lease keeps its heartbeat while a step is slow. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::a_lost_lease_or_a_stop_during_the_round_attaches_nothing`.
- 1.1.4 - An incomplete barrier from a failed step repeats the round after the backoff. One from a missing owner does not repeat, and the slot stays named. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::an_incomplete_barrier_repeats_only_for_a_step_that_ran`.
- 1.1.5 - A slot that failed keeps each of its groups withheld with the slot's name, and the other groups start. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::a_failed_slot_withholds_only_its_groups`.
- 1.1.6 - The no-worker proof covers owner keys of its own generation only, and the worker path's recovery and backend tests pass unchanged. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::the_no_worker_proof_is_bound_to_its_generation`.

### 1.2 Native first-run, interval and build rules equal Python's (depends: 1.1)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/periodic/steps.rs::*` — scope-reason: corrected first-run values and per-group configuration rules
- `crates/gdaemon/src/periodic/registry.rs::*` — scope-reason: the group spec carries its configuration rule
- `crates/gdaemon/src/periodic/driver/group_task.rs::*` — scope-reason: the next delay falls back to the group's configuration rule
- `crates/gdaemon/src/periodic/steps/tests.rs::*` — scope-reason: the table test compares every recorded cadence field

**Research context:**

- `ROWS` in `steps.rs` stores 0 as the first run of six groups, and its module comment says that the worker supplies the offset. With no worker the table is the only source.
- Python's rule is `1 + (blake2s(name, 4-byte digest, big endian) mod 300)` seconds, in `src/gobby/runner_maintenance_recurring.py::_deterministic_startup_delay`. The six names are fixed, so the table stores the results. Computed on 2026-12-25 with Python's own hash: metrics-cleanup 24000 ms, tool-result-cleanup 18000 ms, metrics-archive 165000 ms, memory-reconcile 221000 ms, skill-retention-purge 71000 ms (its offset name is `deleted-skill-purge`), comms-message-cleanup 194000 ms.
- Rejected: hashing in Rust. No crate in the workspace uses BLAKE2, and six constants do not justify a new dependency.
- Next run from configuration: session-expire uses `session_lifecycle.expire_check_interval_minutes`, session-kg uses `knowledge_graph_queue.interval_minutes`, system-automation uses `system_loops.automation.interval_seconds`, and code-index-maintenance uses `code_index.maintenance_interval_seconds` for both its first and its next run. The value is read from the configuration epoch captured for each attempt, as Python does. `CapturedCadence` in `registry.rs` already has the right shape for a step. This leaf gives a group the same kind of rule. A step's own cadence wins over the group's.
- The three groups that already have a step cadence (chat-attachment-cleanup, session-process, hook-inbox-drain) and the two cron groups keep their current source.
- Build conditions read once at start, as in Python: `provider_capabilities.refresh_enabled` and `code_index.enabled`. When false, the group is not built. Conditions on a service, such as a configured memory store, stay with the step's owner, who uses the existing ready receipt.
- The memory-reconcile retry after 5 minutes needs no table rule. `NativeOutcome::next_delay` already lets a step set its next delay, so its owner returns it.
- In the worker form nothing changes: the worker's reply still supplies first run and plan.
- Planned checks: `cargo nextest run -p gobby-daemon -E 'test(periodic::steps)'` and `-E 'test(periodic::driver)'`. The table test must fail first on the six offsets.

**Acceptance:**

- 1.2.1 - Each group's first run, next run, slots, hub-only flag and time limit equal the recorded loop list, with the six offsets checked by value. test: `crates/gdaemon/src/periodic/steps/tests.rs::first_run_and_interval_match_the_loop_list`.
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
- The report has two members. `withheld` maps a group to its reason. `missing_owners` lists steps as `group/step` and slots by slot name. Both are sorted. It holds names from the compiled tables only, so it carries no path, address, command or session data.
- Both health answers carry it at `gdaemon.periodic`, in both start forms. In the worker form `missing_owners` is empty, because Python owns the rest.
- The degraded set gets the entry `periodic` when a no-worker generation has withheld a group for a failed slot or a missing owner. A group that configuration turned off does not count.
- One warning is logged per generation with the same names.
- Planned checks: `cargo nextest run -p gobby-daemon -E 'test(health)'` and the existing health tests. The new tests must fail first on the missing member.

**Acceptance:**

- 1.4.1 - Health names each withheld group with its reason, and each missing step and slot, with and without a worker. test: `crates/gdaemon/src/front_door/health/tests.rs::health_reports_withheld_groups_and_missing_owners`.
- 1.4.2 - A failed slot or a missing owner marks `periodic` degraded, and a group turned off by configuration does not. test: `crates/gdaemon/src/front_door/health/tests.rs::only_faults_mark_periodic_degraded`.
- 1.4.3 - The missing-owner function follows run mode and platform and reads the registries, so binding a step removes it with no other edit. symbol: `missing_owners`. file: `crates/gdaemon/src/periodic/owners.rs`.

### 1.5 Refuse a start with a missing owner, and gate hooks on the round (depends: 1.4, #26043, #27211)
`kind: deliverable`

Category: code. Implementation domain: backend.

Targets:
- `crates/gdaemon/src/lifecycle/backend/periodic.rs::*` — scope-reason: the refusal check sits between binding and the periodic start; the file is smaller after leaf 1.1's move
- `crates/gdaemon/src/lifecycle/backend/periodic/native_generation.rs`
- `crates/gdaemon/src/lifecycle/backend/periodic/refusal.rs`
- `crates/gdaemon/src/lifecycle/backend/portable.rs::*` — scope-reason: the hold loop returns the refused exit
- `crates/gdaemon/src/serve/start.rs::*` — scope-reason: the front door takes the admission handle in both start forms
- `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs`
- `crates/gdaemon/tests/startup_no_worker.rs::*` — scope-reason: hook admission without a worker now waits for the round
- `crates/gdaemon/tests/no_worker_owner_inventory.rs`

**Research context:**

- Condition for starting this leaf: `missing_owners` from leaf 1.4 is empty on a hub, on a node and on Windows. #26043 makes the wave 5 owners active. The rows marked "none" in C3 and C5 need their own tasks first. They are the sandbox-reaping and agent-monitor slots, the two memory steps of the closed task #26006, and the agent-monitor steps of the closed task #26002. The worktree-delete slot (#25998) and the thread-host prune (#26029) must be bound by their owners first.
- The refusal: after `start_lease_work` binds the registry and before `periodic::start`, a no-worker start with a non-empty list calls the supervisor's `refuse` with the names, and starts no group. The hold loop then returns the refused exit before a round begins. The status is the existing sticky `BackendStatus::Refused`: the daemon stays up, and the front door answers 503 with the reason. A service manager therefore does not relaunch it in a loop.
- The inventory test builds the production registries for hub and node and requires an empty list. It keeps commit A of #26054 from landing with a gap, so the refusal at run time is the second guard and not the first.
- The split into `refusal.rs` follows from size: move the check out of `crates/gdaemon/src/lifecycle/backend/periodic.rs` into the new `crates/gdaemon/src/lifecycle/backend/periodic/refusal.rs`, which stays small.
- Hooks: `hooks_admission` in `front_door/worker_admission.rs` answers ungated when the front door has no handle. With the handle, a hook gets the 503 `unavailable` answer until the round opens, and is then bound to the generation. That is the answer hooks get today while a worker starts. The hook client treats it as an unreachable daemon (`classify_http_failure` in `crates/ghook/src/transport.rs`), so its rules for that case apply and the client needs no change. The replay marker exception works as it does with a worker.
- `ungated_native_hook_carries_mail_once_before_acknowledgement` in `crates/gdaemon/tests/startup_no_worker.rs` pins the ungated answer. It keeps its mail assertion and first waits for the round. The other tests in that file start an empty hub and must still reach ready.
- The worker form is unchanged by this leaf.
- Rejected: a degraded start that only reports the gap. See D7: a gap stops the later steps of its group, so sessions and agent runs would stop being recovered.
- Planned checks: `cargo nextest run -p gobby-daemon -E 'test(no_worker)'`, the integration files `startup_no_worker` and `no_worker_owner_inventory`, and the Windows compile legs. The refusal test must fail first, because a gap only degrades health after leaf 1.4.

**Acceptance:**

- 1.5.1 - A no-worker start with a missing step or slot is refused before the round and before any group, and the reason names every one. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::a_missing_owner_refuses_the_start_by_name`.
- 1.5.2 - The production registries have no missing owner for hub and node. test: `crates/gdaemon/tests/no_worker_owner_inventory.rs::every_scheduled_step_and_slot_has_a_native_owner`.
- 1.5.3 - Without a worker, a hook gets the 503 `unavailable` answer until the round opens, then is answered once under that generation. test: `crates/gdaemon/tests/startup_no_worker.rs::native_hooks_wait_for_the_no_worker_round`.
- 1.5.4 - A stop in the middle of a round, followed by a start, runs a full round again, and no step runs under two generations at once. test: `crates/gdaemon/src/lifecycle/backend/no_worker_tests.rs::a_restart_inside_the_round_runs_it_again_without_overlap`.

## V1 Verification
`kind: verification`

- Each leaf: tests first with the failing run recorded, then the focused filters in its section, clippy and format for `gobby-daemon`, the Windows compile legs, and every touched production file under 1,000 lines. Database tests run on the isolated test hub only.
- Before #26054 commit A, the reviewer of #26053 checks four things: `gdaemon.periodic.missing_owners` is empty in a no-worker start on an isolated hub, no group is withheld for a slot, the inventory test is in the candidate's run, and hooks are refused before the round opens and answered after it.
- After the cutover: health shows an open admission and no withheld group, and each group with a first run under five minutes has a result.
- Checks run while writing this plan: source reading, task lookups, a search of `crates/` for each step name that has no native owner, and the six offsets computed with Python's hash. No build, test or plan validation was run.
