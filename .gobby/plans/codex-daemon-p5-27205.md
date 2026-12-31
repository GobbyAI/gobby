Plan artifact: `.gobby/plans/codex-daemon-p5-27205.md`

# Codex daemon P5: wake a thread through the daemon, kill a seat without orphaning its turn

**Plan ID:** codex-daemon-p5-27205

## P5: Act on bound Codex threads (#27205)

`kind: framing`

P5 of #27052, for the existing task #27205. Source pin `92347edea033bd5a923d69e9605a697c8614a13f`. P5 lands dormant; P6 (#27206) activates it together with P4 (#27204). Rust only. No Python, no read or write of `~/.codex/config.toml`, no signal to the shared daemon, no provider launch change.

Division with P4 (`.gobby/plans/codex-daemon-p4-27204.md`, P4.1 decisions 3 and 6): P4 owns the connection, the only event reader, seat proof (`CodexThreadSeatSnapshot`), end, release, and when a compact continuation is due. P5 owns the concrete exact-thread sender for wakes and the kill. A compact continuation has its own, stricter contract (P4.1 decision 7): the queue route below does not satisfy it, so P5 provides no continuation send. P5 writes no SessionEnd.

Binding operator rulings of Dec 21 (relayed by the coordinator): confinement is Gobby's own sandbox, never Codex's per-thread one; no daemon per seat; no binding step that needs typing; a hand-started seat may or may not be sandboxed. Earlier ruling recorded on #27205: a wake needs zero human action.

### Decision 3 of #27052, for the operator

`kind: framing`

**Question.** May a wake to a Codex seat on the shared daemon go to its thread instead of being typed into the pane?

**Recommendation: yes, through Codex's own message queue.** This plan is written for yes. It is not approved for code until the operator answers.

Evidence:

- Probes on Codex 0.177.4, recorded on #27205: a queued message runs a turn with nobody at the keyboard, and the TUI shows that turn without a key press and keeps a typed draft. This answers the operator's question of Dec 21, whether a thread-routed wake really wakes the seat.
- Today a draft in the pane blocks every wake (`composer_occupied`). Through the thread it does not, and the draft stays.
- The holds stay: open turn, pane focus, interrupted, waiting for input or approval, handoff.
- One cost, part of the question: if Gobby crashes in the middle of a wake, one extra turn that only says to check messages can start later (P5.1 decision 14). Wakes are not activated unless the operator accepts this.

If the answer is no, P5.1 is dropped, wakes stay typed into the bound pane as today, and P5.2 (the kill) is unchanged except that it brings the client methods it needs.

## P5.1: Wake a bound thread through the Codex queue (depends: #27203, #27204)

`kind: deliverable`

**Category:** code
**Implementation domain:** backend
**TDD:** true

Targets:
- `crates/gcore/src/acp/codex/mod.rs::*` — scope-reason: declare the new module; no existing item changes.
- `crates/gcore/src/acp/codex/thread_actions.rs`
- `crates/gcore/src/acp/codex/thread_actions/tests.rs`
- `crates/gagents/src/host.rs::WakeWrite`
- `crates/gagents/src/host.rs::WakeTerminal`
- `crates/gagents/src/messaging/wake.rs::wake_terminal`
- `crates/gagents/tests/wake.rs::*` — scope-reason: the fixture terminal implements the changed port and the new rows share it.
- `crates/gsessions/src/variables.rs::RESERVED`
- `crates/gsessions/tests/variables.rs::*` — scope-reason: the new refusal row shares the module's fixture.
- `crates/gdaemon/src/lib.rs::*` — scope-reason: declare the new module.
- `crates/gdaemon/src/codex_thread_actions.rs`
- `crates/gdaemon/src/codex_thread_actions/tests.rs`
- `crates/gdaemon/src/wake_host/terminal.rs::*` — scope-reason: the terminal handles, the local wake and its write guard change together.
- `crates/gdaemon/src/wake_host/terminal/tests.rs::*` — scope-reason: the handle fixture gains the new field and the thread rows use it.
- `crates/gdaemon/src/wake_host/response/tests.rs::*` — scope-reason: the handle fixture gains the new field.
- `crates/gdaemon/src/serve/hook_door.rs::*` — scope-reason: the production terminal handles are built here.
- `crates/gcore/assets/config/runtime_config_registry.json::*` — scope-reason: one new hook setting.
- `crates/gcore/assets/config/runtime_config_contract.json::*` — scope-reason: generated carrier of the new key.
- `crates/gruntime/assets/runtime_config_validation.json::*` — scope-reason: generated value validation of the new key.
- `docs/guides/configuration-keys.md`
- `docs/port/record.md`

**Granularity:** One RED/GREEN pair. The count exceeds six files because one port change crosses three crates, the record needs one reserved name and the setting has generated carriers. The behavior is one: how a wake that passed every hold reaches the seat.

**Research context:**

- `dispatch_live_wake` and `wake_terminal` in `crates/gagents/src/messaging/wake.rs` hold every policy: session refusal, debounce, open turn, focus, composer, second state read, foreground process, then one guarded write. `LocalWake::write` in `crates/gdaemon/src/wake_host/terminal.rs` types through the verified submit, and `WakeGuard::check` repeats the checks at each write. A `Draft` composer returns `composer_occupied`.
- Upstream `rust-v0.177.4`, source reading only:
  - `turn/start` calls `start_or_steer_turn` (`app-server/src/request_processors/turn_processor.rs`, `turn_start_inner`). On a busy thread it adds the text to the running turn, and its answer does not say so. An active turn takes no wake, and no check before the request can close that race.
  - `thread/queue/add` stores the item under a per-thread lock, then awaits the idle dispatch (queue service: `enqueue_item`, `wake_if_loaded`, `dispatch_if_idle`). That dispatch uses `start_turn_if_idle`, which refuses under Codex's own turn lock when a turn exists (turn admission: `NotIdle`), and deletes the item once its turn started. When `add` answers, the attempt is over.
  - `thread/queue/delete` takes the same lock and answers `deleted`. `true` means this request removed the item, so it never started and nothing remains. `false` means only that the item is no longer queued: its turn started, or another client deleted it.
  - A started turn keeps the sender's id: the protocol's `UserMessage` item has `client_id`, and the idle dispatch passes the queued item's id through (upstream test `idle_queue_dispatch_preserves_client_id`). `thread/turns/list` with full items therefore shows whether this exact message started a turn. A live witness is owed in V1.
  - The dispatch does nothing on an interrupted thread or one that is not loaded, and a person's earlier queued message goes first. `add` never resumes a stored thread.
  - A queue item survives an interrupt and a restart, and a later resume dispatches it. An item left by a crash or a lost connection between `add` and `delete` can therefore start later, before Gobby removes it. No queue call closes that window.
  - Queued input passes `inspect_pending_input` (`core/src/session/turn.rs`), the prompt hook path, so the seat receives its queued messages as after a typed wake. A live witness is owed in V1.
  - The queue methods need the experimental handshake. `CodexClientOptions` already has `experimental_api`.

**Rejected alternatives:**

- `turn/start`: steers a running turn, as above.
- `thread/queue/start` after `add`: `add` has already tried, so a second call adds a second outcome to interpret, and it also starts on an interrupted thread, which breaks a hold.
- `codex queue --remote`: starts a process for each wake and gives no exact outcome.
- Leaving an item queued until the thread is idle: it would run after the mailbox has already delivered the message, and after a hold may have begun.
- Removing leftovers by id prefix: the prefix does not show which Gobby, seat or attempt wrote the item.
- The queue for a compact continuation: its text must reach one exact attempt, and a leftover could carry it to a later binding.

**Decisions and implementation:**

1. **Client methods.** New `thread_actions.rs` holds `impl CodexClient` methods over the existing bounded `request`: queue add, list and delete, and a bounded newest-first turn read with full items, all with typed answers. No existing client method changes.
2. **One sender.** New `crates/gdaemon/src/codex_thread_actions.rs` holds the wake sender and the kill. It sends on P4's connection and opens none. For the compact send of P4's `CodexThreadAction` it answers held, `codex_continuation_unavailable`, before any request. P6 keeps automatic continuation dormant until a transport passes P4's own witness. P4 connects with `experimental_api` set. Text sends for one thread run one at a time.
3. **Send if idle.** In order: take a fresh `CodexThreadSeatSnapshot` and require the same seat, terminal, thread and connection generation, idle, with no approval or input wait; settle an earlier record (decision 13); store the new record; take the snapshot again and require the same facts; add one text item whose client message id is the record's id; delete that item by the item id that `add` returned. The text is always the fixed wake prompt, which carries no message content. It sends no model, effort, folder, approval, sandbox or environment field.
4. **Outcomes.** `Delivered` needs positive evidence: a turn of this exact thread whose user message carries the record's id. `deleted: true` is `Refused("codex_turn_open")`. An answer that proves nothing was stored, such as a full queue or an unknown thread, is `Refused("codex_thread_unavailable")`. `deleted: false` without that turn, or a lost or late answer to any request, is `Indeterminate`, with no second send. The record is cleared after `Delivered` or `Refused` and kept after `Indeterminate`.
5. **The wake port.** `WakeTerminal` gets `thread_channel`, default `Pane`. It answers `Pane` for a seat with its own CLI process, `Thread` for a proven idle shared thread, and `Held(reason)` otherwise. `WakeWrite` gets `Thread(prompt)`.
6. **Order in `wake_terminal`.** Everything up to the focus hold stays. Then: `Held` returns a skip with its reason. `Thread` ignores the composer state and uses the wake text. A confirmed compact attempt on a shared thread is never sent here: it returns a skip with `codex_continuation_unavailable`. `Pane` runs today's code unchanged. The second state read and the foreground check apply to all. For `Thread`, a blocked composer raises no attention item, because it no longer blocks the wake.
7. **The write.** `LocalWake::write` sends `Thread` to the sender. `WakeGuard::check` splits into seat checks, used by both channels right before the send, and composer checks, used only for typing.
8. **Mismatch and doubt.** P3's `ThreadSeat::Mismatch`, an unproven or stale snapshot, a lost connection and a worker being replaced all give `Held("codex_thread_unproven")`. A shared thread never falls back to typing.
9. **Trust prompt.** A TUI at Codex's folder trust prompt has no bound thread, so P5 holds the wake and presses nothing. P6 must start a managed seat so that the prompt cannot appear, without writing the provider's config file. A hand-started seat waits for its person.
10. **Other machines.** `NodeTerminal` wakes stay withheld as today. The machine that owns the seat sends its own wakes.
11. **Limit.** `hooks.codex_thread_action_timeout_ms`, default 5000, range 500 to 30000, bounds one whole action of P5.1 or P5.2.
12. **Dormancy.** `TerminalHandles` carries an optional sender. Production passes none until P6, also when the setting is present, so `thread_channel` answers `Pane`.
13. **Record and leftovers.** Before `add`, the sender stores one record in the target session's variables through `merge_variables_in`, under the new reserved name `_codex_thread_wake`. The name joins `RESERVED` in `crates/gsessions/src/variables.rs`, which `set_variable`, agent and persona activation, rule effects, step handlers, inline success variables and the variable registry already refuse, so only the daemon writes it. No tool deletes a stored session value. The Python list does not get the name; P6 may not activate while Python's variable tools can write to the hub. The record holds a fresh UUID as message id, the thread id, the worker process and birth, and the connection generation. If the write fails, nothing is sent. A record left by a crash, a lost connection or an unclear answer is settled once per new connection and before the next send or kill on that thread. Cleanup is bound to the exact worker and thread: P4 must have verified the connection's worker by process id and birth, and P3's host row must name that same worker as the host of exactly the recorded thread. If that worker is not the recorded one, the recorded one must also be proven dead. These facts are read again right before the delete; otherwise nothing is deleted and the record stays. The cleanup pages through the queue of the recorded thread and deletes an item only when its message id equals the recorded id and its text is the fixed wake prompt. Nothing else in the queue is touched. The record is cleared when the item is proven removed, when its turn is found, or when a complete read of the queue on that verified worker does not contain it. If the queue cannot be read completely, the record stays and the thread is held.
14. **Limit that needs the operator's ruling.** It is part of decision 3; without a yes, wakes stay dormant. An item left by a crash can start before the cleanup. The effect is one extra turn on the same thread whose text only says to check messages. The mailbox decides what that seat receives; no message content, handoff or authority travels with the item. A hold that began in between can be missed once. The port record names it.

Consumers unchanged:
- `crates/gagents/src/messaging/mailbox.rs` — no-edit-reason: it calls the dispatcher, whose signature and results stay.
- `crates/gdaemon/src/wake_host/state.rs` — no-edit-reason: a shared-daemon seat still has a local terminal route, and the channel is chosen under the terminal lock.
- `crates/gai/src/llm/tool_chat/codex.rs` — no-edit-reason: it builds its own request for its own headless thread.

**Consumer sweep:** `git grep` at the pin for `WakeWrite`, `GuardedWake`, `TerminalHandles {`, `impl .*WakeTerminal for`, `.start_turn(` and `turn_params(`. The hits outside the Targets are the unchanged consumers above and the client's own tests.

**Acceptance:**

- P5.1.1 - A wake to a proven idle shared thread starts one turn on that thread and no other, with a draft in the pane, and types nothing. test: `crates/gdaemon/src/wake_host/terminal/tests.rs::thread_wake_keeps_a_typed_draft`.
- P5.1.2 - A turn that begins between the check and the send is not steered: the item is removed, the result is a refusal and the queue holds nothing of Gobby's. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::turn_race_leaves_no_input_behind`.
- P5.1.3 - Open turn, focus, interrupted, input or approval wait, handoff and debounce hold a thread wake as they hold a typed one. test: `crates/gagents/tests/wake.rs::thread_channel_keeps_every_hold`.
- P5.1.4 - A seat mismatch, an unproven or stale snapshot, or a changed connection holds the wake and never types. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::doubtful_seat_is_held`.
- P5.1.5 - A lost answer is indeterminate and sends nothing again. After a restart or reconnect the recorded item is removed before the next send; a person's items, and an item with the wake text but another id, stay in their order. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::only_the_recorded_leftover_is_removed`.
- P5.1.6 - A seat with its own CLI process is typed into exactly as before. test: `crates/gagents/tests/wake.rs::pane_channel_is_unchanged`.
- P5.1.7 - The production assembly without P6 sends nothing to a Codex thread, with the setting present. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::production_is_dormant`.
- P5.1.8 - The new limit validates through the registry and its generated carriers. file: `crates/gcore/assets/config/runtime_config_registry.json`.
- P5.1.9 - `deleted: false` counts as delivered only with a turn that carries the recorded id; when another client deleted the item, the result is indeterminate. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::delivery_needs_the_turn_with_our_id`.
- P5.1.10 - A failed record write sends nothing. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::no_record_means_no_send`.
- P5.1.11 - A compact continuation on a shared thread is held and makes no request. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::compact_never_uses_the_queue`.
- P5.1.12 - `set_variable` refuses the record's name and leaves the stored record unchanged. test: `crates/gsessions/tests/variables.rs::the_codex_wake_record_is_reserved`.
- P5.1.13 - Cleanup on another thread, on an unproven connection, or on another worker deletes nothing and keeps the record; a replacement worker may clean up only when the recorded worker is proven dead and the new one is proven to host exactly the recorded thread. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::cleanup_needs_the_exact_worker_and_thread`.

## P5.2: Kill a seat by stopping its thread, then its pane (depends: P5.1)

`kind: deliverable`

**Category:** code
**Implementation domain:** backend
**TDD:** true

Targets:
- `crates/gcore/src/acp/codex/thread_actions.rs`
- `crates/gcore/src/acp/codex/thread_actions/tests.rs`
- `crates/gagents/src/capture.rs::RunTerminal`
- `crates/gagents/src/capture.rs::stop_recorded`
- `crates/gagents/src/self_end.rs::*` — scope-reason: the recorded end moves into an owned task, so its inputs become owned.
- `crates/gagents/tests/termination/self_end.rs::*` — scope-reason: the caller fixture builds the owned inputs and holds the new row.
- `crates/gagents/src/run_recovery/host.rs::*` — scope-reason: its one stop call gains the same step.
- `crates/gagents/tests/termination.rs::*` — scope-reason: the fake terminal and the new order rows share the module.
- `crates/gagents/tests/run_recovery.rs::*` — scope-reason: the host pane fixture and its new row share the module.
- `crates/gdaemon/src/codex_thread_actions.rs`
- `crates/gdaemon/src/codex_thread_actions/tests.rs`
- `crates/gdaemon/src/run_terminal.rs::*` — scope-reason: the shared owner gains the optional sender and the port implements the new step.
- `crates/gdaemon/src/run_terminal/tests.rs::*` — scope-reason: the port rows share its fixtures.
- `docs/port/record.md`

**Granularity:** One RED/GREEN pair, separate from P5.1 because the kill has its own lifecycle and failure cases.

**Research context:**

- Every run stop goes through the `RunTerminal` port. `stop_recorded` in `crates/gagents/src/capture.rs` serves kill, self end, init timeout, unhealthy, retry and remote termination. It captures, then calls `fenced_stop`, which holds the run row for at most `STOP_CEILING` (4 seconds). `run_recovery/host.rs` `settle` calls the port's stop directly. `stop_unsettled_launch` in `crates/gdaemon/src/agent_spawn/production.rs` stops a launch that never settled, before a thread is bound.
- Closing the pane ends only the TUI. The turn runs in the Codex daemon and would go on with nobody watching.
- The daemon cannot be hit by the pane's stop: Codex starts it with `setsid` (`app-server-daemon/src/backend/pid_start.rs`), so it has its own process group, and `stop_by_host` and `stop_by_group` in `crates/gdaemon/src/run_terminal.rs` act on the terminal's slot and recorded group only.
- Upstream `rust-v0.177.4`, source reading only: `turn/interrupt` needs the exact active turn id and answers when that turn is terminal. Afterwards Codex may start a new turn for waiting agent mail (`core/src/tasks/mod.rs`, `abort_taken_tasks`). Background terminals survive an interrupt; `thread/backgroundTerminals/clean` ends them. Spawned sub-agents are threads of their own; `thread/list` finds them at any depth by `ancestorThreadId`. An idle thread without a viewer unloads after 60 seconds by default. The last three methods or fields need the experimental handshake.
- A seat that ends its own run calls `end_agent_run` from inside its turn. The interrupt cancels that turn, and Codex may cancel the call with it. In `crates/gagents/src/self_end.rs`, `end_agent_run` records the intent and the handoff in one transaction and then awaits `finish` inside the same call, so a dropped call would leave the stop half done. At the pin only its tests call it.
- P3's `ThreadSeat::Unproven` covers both missing evidence and evidence that could not be read. It is no proof that a terminal has no thread.
- P4 supplies the active turn id through a fresh exact-thread read, or says unknown.

**Rejected alternatives:**

- Close the pane first: loses the viewer while the turn still runs, and P4 may release the seat before the interrupt.
- Interrupt inside `fenced_stop`: Codex's Stop hook can write the same run row while the stop holds it, and the ceiling is too short.
- Close the pane although the interrupt failed: leaves a working agent that no list shows.
- Archive or unsubscribe the thread: changes a person's thread list, and Codex unloads it anyway.

**Decisions and implementation:**

1. **The step.** `RunTerminal` gets `quiesce(bound)`, default success with no effect. `stop_recorded` calls it after the capture and before the second presence read, outside every transaction. `settle` calls it before its stop, within its remaining time. The stop intent is already stored at that point.
2. **Quiesce a shared thread.** Take the fresh snapshot for the bound terminal incarnation. While a quiesce runs, and until the pane is gone, the sender refuses every text send to that thread. Then repeat until one pass finds nothing active: read the thread's active turn and interrupt it; list its spawned descendants and interrupt each active one. After that, clean the background terminals of the thread and its descendants. Right before every interrupt and every cleanup, take the snapshot again and require the captured seat, terminal incarnation, root thread, worker and connection generation. For a descendant, also read it again and require that its ancestor chain still leads to that root and that no other seat is bound to it. Any difference ends the attempt as a failure, with no further request. Each request names an exact thread id.
3. **Nothing to do.** Four proven cases succeed at once: the pane's own process tree runs the seat's Codex without a shared worker; the live TUI is proven, the seat records were read completely, and no thread is or was bound to this terminal incarnation; the recorded worker is proven dead by process id and birth; the worker itself answers that the thread is not loaded. Evidence that is missing, unreadable, stale or contradictory is none of these and is a failure under decision 4.
4. **Failure.** Unknown state, a refusal or the limit of `hooks.codex_thread_action_timeout_ms` returns `StopFailure::Stop` with the code `codex_thread_not_stopped`. The pane stays open and the stored intent stays, so the existing callers report it and a later stop tries again. The send refusal ends with the failed attempt. No path signals the Codex daemon.
5. **After success** the existing capture result, fenced stop, run ending and delivery run unchanged. P4 settles the session's end from the TUI's exit.
6. **Accepted limit.** A prompt that a person submits in the moment between the last idle pass and the pane's end starts a turn that outlives the pane. Gobby's own sends cannot do this. The port record names it.
7. **Dormancy.** `RunTerminals` holds the optional sender in one slot, empty until P6 fills it for every shared owner. An empty slot means the default step.
8. **Self end.** After the intent and handoff are recorded, `end_agent_run` runs `finish` (quiesce, stop, run ending, delivery) in its own owned task and awaits its answer. If the call is cancelled, for example because the interrupt ended the turn that made it, the task runs on until the run has ended or the stop has failed. A failed stop keeps the run active with its stored intent, as in decision 4. If the Gobby daemon stops meanwhile, the stored intent is left to the existing recovery. The answer to a call that survives is unchanged.

Consumers unchanged:
- `crates/gagents/src/termination_execution.rs` — no-edit-reason: it calls `stop_recorded`, which contains the new step.
- `crates/gagents/src/unhealthy.rs` — no-edit-reason: same shared call and failure text.
- `crates/gagents/src/init_timeout.rs` — no-edit-reason: same shared call.
- `crates/gagents/src/retry.rs` — no-edit-reason: same shared call.
- `crates/gagents/src/remote_termination.rs` — no-edit-reason: the owning machine runs the same shared call.
- `crates/gdaemon/src/agent_spawn/production.rs` — no-edit-reason: an unsettled launch has no bound thread; P6 owns a thread created before its TUI.
- `crates/gagents/tests/init_timeout/stop.rs` — no-edit-reason: its port uses the default step.
- `crates/gagents/tests/unhealthy.rs` — no-edit-reason: its port uses the default step.
- `crates/gagents/tests/termination/blocked_run.rs` — no-edit-reason: its port uses the default step.
- `crates/gdaemon/tests/node_terminate_run.rs` — no-edit-reason: its port uses the default step.
- `crates/gdaemon/src/periodic/tests/run_recovery.rs` — no-edit-reason: its port uses the default step.
- `crates/gdaemon/src/front_door/hook_execution/lanes/session_end/tests/ends/cut.rs` — no-edit-reason: its port uses the default step.

**Consumer sweep:** `git grep` at the pin for `stop_recorded(`, `fenced_stop(`, `stop_if_present(`, `impl .*RunTerminal for`, `RunTerminals::new(`, `StopFailure::`, `SelfEnd` and `self_end`.

**Acceptance:**

- P5.2.1 - Killing one of two seats on one daemon interrupts its turn, then closes its pane, in that order; the daemon and the other seat's running turn go on. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::kill_stops_one_seat_only`.
- P5.2.2 - A turn that Codex starts after the interrupt, a working sub-agent thread and a background terminal of the seat are stopped too; no thread outside the seat's tree gets a request. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::kill_stops_the_whole_thread_tree`.
- P5.2.3 - Unknown state, a refusal or the time limit leaves the pane open, the run active and the intent stored, and a later stop succeeds. test: `crates/gagents/tests/termination.rs::unstopped_thread_keeps_the_pane`.
- P5.2.4 - The step holds no run row: a write to the run during it succeeds. test: `crates/gagents/tests/termination.rs::quiesce_runs_outside_the_run_lock`.
- P5.2.5 - A wake or continuation during the kill is refused. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::kill_refuses_new_sends`.
- P5.2.6 - A proven dead Codex daemon and a seat with its own CLI process close as before. test: `crates/gdaemon/src/run_terminal/tests.rs::stop_without_a_live_shared_thread_is_unchanged`.
- P5.2.7 - Recovery of a dead run's live pane takes the same step first. test: `crates/gagents/tests/run_recovery.rs::recovery_quiesces_before_the_stop`.
- P5.2.8 - The production assembly without P6 sends no interrupt. test: `crates/gdaemon/src/run_terminal/tests.rs::production_stop_is_dormant`.
- P5.2.9 - A turn that asked for its own seat's end is interrupted and its call is cancelled; the run still ends, its handoff is kept, and the pane closes. test: `crates/gagents/tests/termination/self_end.rs::a_cancelled_call_still_ends_the_run`.
- P5.2.10 - A binding or connection that changes between two requests of the kill, or a descendant that is no longer the seat's, gets no further request and the pane stays open. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::every_interrupt_rechecks_its_authority`.
- P5.2.11 - Unreadable binding evidence fails the stop; a proven terminal without a thread closes. test: `crates/gdaemon/src/codex_thread_actions/tests.rs::unreadable_binding_is_not_unbound`.

## V1: Verification

`kind: verification`

So far only source was read. Nothing was built, started or run for this plan. No manifest or expansion is requested; the two deliverables are the two RED/GREEN pairs of #27205, in order.

1. Each RED reaches its named assertion and fails there. The stand-in Codex server answers with the upstream shapes, including `add` dispatching before it answers.
2. On the coordinator's word, through the build gate: the focused rows, the test binaries of the changed crates, format check, and Clippy with all targets and warnings denied. Rows that start a daemon or worker use the shared launcher with its barrier on. Every production file stays under 1,000 lines.
3. Owed at P6, with a private Codex daemon of the pinned version and two real TUIs, before activation: a wake with a draft in the pane; the forced race with no input left behind; the started turn showing the recorded message id; a crash between add and delete, then the cleanup; the prompt hook delivering the mailbox on a queued turn; a kill during a turn, with a sub-agent and a background terminal, while the other seat works; a seat ending its own run. A missing witness holds activation. Automatic compact continuation has its separate P4 witness. The operator ruled that a compact continuation needs zero human action, so P6 switches no seat to the shared daemon before that witness has passed.
