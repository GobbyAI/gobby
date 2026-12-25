# Node sessions: the agent workspace folder is made on the node

Plan artifact: `.gobby/plans/node-session-agent-workspace.md`

**Plan ID:** node-session-agent-workspace

Task: #26950 (under #26058). Written by gobby#23392 on COORD 23332's order of 2026-12-21. Reviewers: lead 23322, security 23402. Revision 2 applies the lead's conditions C1–C6 (efadb940) and security's S1–S5 (135d7be9), which the lead adopted (7188b460).

## 0 Context
`kind: framing`

When native session activation binds a session on a node (`EpochScope::Remote`), the binding creates the agent workspace folder on the hub's disk. It then stores the hub's path in `_agent_workspace_dir`. The node has no such folder. Coordinator ruling COORD-26898-N2 accepted this for #26898 as a known limitation that matches Python (`src/gobby/agents/workspace_bindings.py:73-96`, `bind_session_workspace`, which binds on the daemon's own host). docs/port/record.md carries it as the last sentence of the bullet "Activation refusal (session activation off the hub or off session start; coordinator ruling b831e744)": "Remote activation also needs a machine-appropriate `AgentWorkspaceBinding` from the caller."

**This plan is not a prerequisite of the hooks switch.** Until §1.4 lands, native activation binds node sessions on the hub, as Python does (COORD-26898-N2), and the switch may go ahead on that behaviour.

Observed at 0.9.0 `1556cc58`:

- `AgentWorkspaceBinding::bind` (crates/gdaemon/src/agent_workspaces.rs) runs inside the caller's activation transaction. It reads the project name under the advisory lock `workspace-project:{project_id}` (`project_name`) and checks the project marker (`prepare_project`). For a persistent definition it takes `pg_advisory_xact_lock(hashtext('persistent-workspace:{project}:{definition}'))`. It refuses when another live session of the project holds the definition or the folder (`lock_persistent`), and then rotates `current` into `history` with an ownership file (`bind_persistent`). Otherwise it creates `<root>/<project name>/<definition>/session-<seq>`. Its `Receipt` is `()` and its `rollback` is a no-op, so the folder effects are not undone when the transaction fails later.
- `DefinitionBindingRequest` (crates/gagents/src/workspaces/definition_binding.rs) carries the session, project, sequence number, definition and persistence, but no machine. Its constructors are `rebind_workspace` (crates/gagents/src/activation.rs), `bind_default_workspace_only` (crates/gagents/src/session_start_activation.rs) and the `bind_unchanged` helper of crates/gagents/src/apply_definition.rs. Each one has the locked `ActivationSession` in hand, and that row carries `machine_id`.
- The binding runs only on an `ActivationTransition::Apply` or on an explicit apply. `write_activation` returns early on `Unchanged`, so an unchanged session never reaches the binding again.
- Production binds for node sessions come from two places, and both use the hub home. The first is the hook reconcile, `hub_session_activation` (crates/gdaemon/src/hook_activation_reconcile/hub.rs, wired in `hook_extensions_with_watchdog`). It hands `DefinitionAgentActivation` an `AgentWorkspaceBinding` and awaits it outside every lock the body holds, with a deadline. The second is the MCP tool `apply_definition_tool` (crates/gdaemon/src/agent_tools.rs). A node session's MCP calls are served by the hub, because the node front door constructs no Sessions service (docs/contracts/sessions-native.md).
- The SessionStart lane does not activate a node's hook. `a_payload_machine_does_not_select_the_reconciled_scope` (crates/gdaemon/tests/hook_execution/lanes/session_start/admission.rs) asserts that `_agent_workspace_dir` stays null for both scopes, because its session has no default agent. **It does not pin a hub folder.** Task criterion 6 is reworded by COORD to "the door test stays unchanged; node-bind witnesses are 1.4.1/1.4.2" (C5), so this plan leaves the test unchanged.
- The hub already reaches a node: `internal_api::dispatch` (crates/gdaemon/src/nodes/internal_api.rs) sends a `CommandFrame` through `Registry::command_sender` with a timeout. It answers `node_offline`, `channel_closed` or `node_timeout` itself. The contract is docs/contracts/node-commands.md, version 5, with Rust types (crates/gdaemon/src/node_commands.rs) and Python models (src/gobby/hub/node_commands.py) that both parse one golden corpus (crates/gdaemon/tests/fixtures/node_commands/corpus.json). A node's `commands::admit` answers `unknown_command` for a command it does not know.
- A node's sandbox already grants its agents `<node home>/agents_workspaces/<project name>/<definition>/session-<seq>`, or `current` for a persistent definition, plus `<anchor>/epics/epic-<seq>` for a non-default definition with an epic (`WorkspaceScope::resolve`, crates/gdaemon/src/nodes/agents/sandbox/workspace_scope.rs). Nothing on the node creates the session folder.

## 0.1 Hub readers of the stored path
`kind: framing`

Consumer sweep of `_agent_workspace_dir` and `_agent_workspace_epic_dir` at `1556cc58` (`grep -rln` over `crates/`, then each hit read). The question for each: does it resolve the stored path on the hub's disk for a node session?

| Reader | Resolves on the hub disk for a node session? | Outcome |
| --- | --- | --- |
| `crates/gcomms/src/attachment_send/roots.rs::admit_attachment_path` (send_attachment roots) | **Yes.** `within_from` resolves the stored folder strictly on the hub and admits a file under it. | Scoped in §1.4: the variables are read only when the caller's session row has the hub's `machine_id`; a node session gets no workspace root. |
| `crates/gworkflows/src/condition/helpers/paths.rs::write_paths_within` over `agent_workspace_write_dirs` (bundled write-scope rules) | No. For a node-origin event `CheckoutReads::resolve_tool_path` goes to `node_resolve`, on the node. | Unchanged. Storing the node path makes these rules correct for node sessions; today they compare node tool paths with a hub folder. |
| `crates/gworkflows/src/condition/helpers/paths/workspace.rs::violation`, `paths/workspace_reads.rs::agent_workspace_read_violation` | No. Same node resolution. Their root is `PathHost::workspaces_root`, the hub's `<gobby home>/agents_workspaces` string, as Python's is (record.md, `PathHost` binder requirement). | Fixed in §1.5 (lead ruling 830fd596): for a node-origin event the root is the node's, so a node whose home differs from the hub's is no longer outside the root check. Security (23402) rules the gap not a security hole, because `WorkspaceScope` is the node's write boundary; §1.5 is a correctness fix. |
| `crates/gworkflows/src/condition/helpers.rs::assigned_task_worktree` | No; a string prefix test against the hub root. | Unchanged. |
| `crates/gagents/src/workspaces/spawn_grants.rs::local_spawn_workspace` | No; its SQL already requires `s.machine_id = $3`, the local machine. | Unchanged. |
| `crates/gdaemon/src/nodes/agents/sandbox/workspace_scope.rs::WorkspaceScope::resolve` | Runs on the node and derives its grants from the node home and the session sequence, never from the stored path. | Unchanged; S4 adds a test (§1.2). |
| `crates/gworkflows/src/engine/agent_tools.rs` (`WORKSPACE_VARIABLES`), `crates/gsessions/src/variables.rs` | Reserved-name lists; no disk access. | Unchanged. |
| `crates/gsessions/src/handoff_stage.rs::authored` | Quotes the path as text ("Agent workspace: <path>"). | Unchanged; Decision 6 bounds the text. |
| `crates/gdaemon/src/front_door/hook_execution/lanes/session_end/services.rs` | Removes the epic variable only; no folder access. | Unchanged. |
| `crates/gdaemon/src/agent_workspaces.rs::lock_persistent` | SQL string comparison. | Unchanged. |
| Bundled rule YAML (default and role workspace injection, the write-scope rules) | Instruction text, or the helpers above. | Unchanged. |

Python readers (`src/gobby/agents/agent_workspaces.py:80`, `src/gobby/mcp_proxy/tools/communications.py:365`, `src/gobby/workflows/condition_helpers_paths.py:110` and `:266`, `src/gobby/workflows/condition_helpers_sessions.py:493`) are not edited (C1). Native stores a node path only after the flip. If Python still serves `send_attachment` for a node session after that, `communications.py:365` resolves the node path on the hub disk; the lead ruled (64aa7c2d) that Python is not patched and instead §1.4 carries an activation gate: the production wiring that stores node paths does not freeze, or does not activate, while Python still serves `send_attachment` for node sessions. The native owner of `send_attachment` is gcomms `attachment_send`.

## 0.2 Decisions
`kind: framing`

1. **Transport: a new node command, `workspace.bind`, at contract version 5.** The version does not change (C1). The hub sends it over the existing channel with `internal_api::dispatch`. The node builds the folder from typed components under its own root and returns the path. An older node answers `unknown_command`, which is a refused answer under Decision 3. Rejected alternatives:
   - Run activation on the node: the node has no hub pool.
   - Have the hub compute the node path: the hub does not know the node's home.
   - Reuse `agent.spawn`: that command launches a run, and a session that was not spawned has no run.
   - Bump to version 6: Python would have to move in the same commit, and the operator ruled Python is left alone unless a concrete reader breaks.
2. **No lock is held while the hub waits for the node.** Node binds go through a routed binding and a two-attempt helper (§1.3):
   - Attempt one runs the activation transaction as today. Inside it, the routed binding does every hub database check: the project name and marker lock, and for a persistent definition the advisory lock and the liveness check. Then, having no node answer yet, it records the request it needs and refuses with `WorkspaceUnavailable`, so the transaction rolls back.
   - With no transaction open, the helper sends `workspace.bind`.
   - Attempt two reruns the activation with the node's answer. The binding returns the node's path only when the request it receives equals the answered request field for field, machine and fence included. Otherwise it refuses. There is never a third node call in one activation.
   - The hub database checks always run inside the committing transaction. A node answer never skips them.
3. **Node offline, refusing or slow: activation stores nothing and stays retryable.** The node call runs until the caller's deadline:
   - the hook reconcile uses the activation deadline it already passes to `DefaultAgentActivation::activate`;
   - `apply_definition_tool` uses 10 s.

   `node_offline`, `channel_closed`, `node_timeout`, an error reply (`unknown_command` from an older node, `unsupported_version`, `workspace_stale`, or any other code), or a reply the hub refuses (Decision 6) all end in `ActivationError::Workspace`. The transaction has already rolled back, so no hub path and no other change is written. The reconcile logs its payload-free warning and the next hook retries. `apply_definition_tool` answers through its existing `definition_error` mapping. Every refusal the hub logs or returns carries a fixed code only (`invalid_machine_id`, `node_offline`, `channel_closed`, `node_timeout`, an allowlisted node code, or `reply_refused`), never the returned path or any reply text (S5). The node's folder work is idempotent: the same session and sequence give the same folder, and a persistent owner rebinding its own `current` does not rotate. So a non-persistent reply that arrives after the hub gave up does no harm, and the retry reuses the folder. A late persistent frame is stopped by the fence (Decision 4).
4. **Persistent workspaces on a node.**
   - **Layout.** The node keeps the folder and its ownership record in the hub's layout under its own root: `<root>/<name>/<definition>/current` and `history/`, `<root>/<name>.git/workspace-owners/<definition>.json`, and the `<root>/<name>.git/workspace-project.json` marker. It runs the same rotation code, which moves out of `agent_workspaces.rs` (§1.2).
   - **Liveness.** The hub's liveness check (`lock_persistent`) stays the authority and runs under its existing advisory lock. For routed node requests, it only considers live owners whose session row is on the requested machine. Preflight checks for a matching definition. The final transaction checks for either a matching definition or the returned current path. The existing hub binding still considers live owners across machines. Its idempotent project provisioning precedes the liveness check, so a refusal can leave the project root and metadata in place while leaving the persistent current folder untouched.
   - **Order.** The node must not rotate a folder that a live session owns. So the helper holds an in-process single-flight guard keyed by `(project_id, definition)` around the persistent node call. When attempt one records a persistent node need, the helper takes the guard and runs attempt one again under it, so the liveness check is fresh. Then it sends `workspace.bind`, runs attempt two, and releases the guard.
   - **Fence (S3).** The guard alone does not stop a reordered frame: A's call times out, the guard is released, B binds, and then the node processes A's delayed frame and rotates B's live `current`. So every persistent request carries a hub-issued fence. The routed binding issues it in the guarded attempt one from a hub-wide clock: `fence = max(last_issued + 1, unix time in microseconds)`, which rises across hub restarts without storage. The node records the fence in the ownership file and refuses with `workspace_stale`, touching nothing, any persistent request whose fence is below the recorded one, or equal to it from a different session. The owner's own repeat with its own fence is the idempotent case. A recorded file without a fence (hub-written, or older) counts as fence 0. If the hub clock steps backwards across a restart, the node refuses the new requests as stale; that is a retryable refusal, never a wrong rotation, and it clears once the clock passes the recorded fence.
   - **Per machine.** A persistent workspace is per machine. A persistent definition activated on another node starts from that node's own `current`, and nothing is copied between machines.
5. **Folders and paths already stored: no migration, no backfill and no deletion.** Native activation is dormant. Until the flip, Python binds node sessions on the hub, as it does today. After the flip:
   - a node session gets the node's path on its next Apply transition;
   - a session activated before the flip keeps its stored hub path until it ends, because an Unchanged transition never rebinds. That is today's behaviour, so nothing regresses.

   Hub folders made for node sessions stay where they are. The node agent never wrote to them: its sandbox grants only node paths. Deleting them would need an ownership proof that is not worth building, and an operator can prune them by hand. This follows rule 10 (fix forward, no compatibility shims).
6. **Trust boundary: the hub validates the node's answer before storing it, and grants nothing on its own disk from it.** The node is an authenticated machine, but its answer becomes a session variable that agent instructions and handoff references quote. The hub accepts the reply's `path` only when all of these hold:
   - it is an absolute UTF-8 path of at most 4096 bytes, with no NUL or control character and no `.` or `..` component;
   - it ends in the components `agents_workspaces/<project name>/<definition>/session-<seq>`, or `.../<definition>/current` for a persistent request, matching the request exactly.

   The hub accepts POSIX absolute paths, Windows drive-letter absolute paths and plain UNC paths with a server and share. It rejects Windows drive-relative paths, raw verbatim and device prefixes, and standalone dot components even when either separator occurs in the path.

   On Windows the node keeps its canonical containment and held-folder checks. Before returning the verified path, it converts the canonical verbatim disk or verbatim UNC prefix to the corresponding plain drive or UNC prefix. It refuses any other canonical prefix. It re-canonicalizes the converted path and requires the same canonical path under the same canonical root before serializing.

   Anything else is a refused answer under Decision 3. The prefix before `agents_workspaces` is the node's and is free, so prefix plus suffix can name any hub folder whose last four components match. The suffix rule therefore bounds only the quoted text. What keeps the path from becoming a hub-disk grant is §0.1: every hub reader that resolves it on the hub disk is scoped to sessions on the hub's machine (§1.4). The node, for its part, builds the path only from validated components (`valid_component`, the project-name rule of `project_name`). It refuses any component that already exists as a symlink or a non-directory (`directory_exists` uses `symlink_metadata`), and it checks that the final path lies under its canonical root. Security review (23402) reads this decision and §1.2, §1.3 and §1.4.
7. **Python is not edited (C1).** The Python hub never sends `workspace.bind`, and nothing it parses changes: the shared corpus `corpus.json` and the Python parity and corpus tests stay byte-unchanged. The `workspace.bind` messages live in a new Rust-only corpus file. Python's binding behaviour does not change.
8. **Execution order (C3, C4).** Each of §1.1 to §1.5 is its own RED/GREEN pair: 1.1 = 5427/5428, 1.2 = 5429/5430, 1.3 = 5431/5432, 1.4 = 5433/5434, 1.5 = 5435/5436 (COORD's numbering). §1.5 is independent of §1.1 to §1.4 and needs no node command, so it may run in any order. Each RED commits only that section's tests, and every RED row fails on its base. §1.2.4 is a regression guard that passes before and after; it rides with §1.2's GREEN, as do the guards 1.2.6 to 1.2.9. §1.4 touches `crates/gdaemon/src/serve/hook_door.rs` and `crates/gdaemon/src/front_door/hook_runtime/hook_extensions.rs`, which the 5393 diff (#26175) owns until it lands. §1.4's pair freezes only after 5393 lands, with an overlap re-check of its targets at the freeze. Because §1.4 changes the pub structs `HookExtensionInputs` and `HubActivationInputs`, its run order includes the workspace check (`cargo +1.98.0 check --locked --offline --workspace --tests`).

## P1: Node-made agent workspaces
`kind: framing`

### 1.1 Node-command contract v5 gains `workspace.bind` [category: code]
`kind: deliverable`

Targets:
- `crates/gdaemon/src/node_commands.rs::*` — scope-reason: adds the `WorkspaceBind` variant to `CommandFrame` and the reply-result parse arm, and declares the new submodule; `CONTRACT_VERSION` stays 5
- `crates/gdaemon/src/node_commands/workspace_bind.rs`
- `crates/gdaemon/src/node_commands/frame_dispatch.rs::*` — scope-reason: the untagged command and reply dispatch learns the `workspace.bind` tag
- `crates/gdaemon/tests/fixtures/node_commands/workspace_bind.json`
- `crates/gdaemon/tests/node_command_parity.rs::*` — scope-reason: adds the `workspace.bind` round-trip test over the new corpus file
- `docs/contracts/node-commands.md`

Split: `crates/gdaemon/src/node_commands.rs` has 859 lines, so the new types move into the new file `crates/gdaemon/src/node_commands/workspace_bind.rs`, and `crates/gdaemon/src/node_commands.rs` keeps only one `CommandFrame` variant, one reply arm and a `mod` line.

The command, hub to node:

```json
{"type":"command","v":5,"request_id":"<uuid>","command":"workspace.bind","payload":{"project_id":"<uuid>","project_name":"<name>","definition":"<name>","session_id":"<uuid>","session_seq":12,"persistent":false,"fence":null}}
```

Payload fields, in order, all required:
- `project_id`: a UUID string.
- `project_name`: the registered name, one safe component (the rule `project_name` applies on the hub).
- `definition`: a component that passes `valid_component(_, false)`; `default` for the default agent.
- `session_id`: a UUID string.
- `session_seq`: a positive integer.
- `persistent`: a boolean, true only with a definition other than `default`.
- `fence`: a positive integer when `persistent` is true, `null` when it is false (Decision 4).

The reply result is `{"path":"<absolute path>"}`. Errors reuse the contract's error frame with the new codes:
- `invalid_payload`: a component fails validation, or `fence` does not match `persistent`;
- `workspace_conflict`: the project marker names another project, or a persistent `current` has entries but no owner;
- `workspace_stale`: a persistent request's fence is older than the recorded owner's;
- `workspace_unavailable`: any filesystem refusal, symlinked components included.

The contract document gains a `workspace.bind` subsection under the version 5 commands, the command's entry in "Node duties", and a note that an older node answers `unknown_command`, which the hub treats as a refusal. No shared fixture changes: `corpus.json` stays byte-unchanged.

**Research context:**
- The v4 precedent (`.gobby/plans/hook-envelope-file-facts.md` §1.1) added `checkout.read`: types in `crates/gdaemon/src/node_commands/checkout_read.rs`, an untagged-dispatch arm in `frame_dispatch.rs::command_frame` and `reply_frame`.
- Models accept any `v` of 1 or more, so a refusal can name its request. Handlers refuse a `v` other than `CONTRACT_VERSION` with `unsupported_version`.
- Planned check: `cargo +1.98.0 test --locked --offline -p gobby-daemon --test suite node_command`.

Consumers unchanged:
- `src/gobby/hub/node_commands.py` — no-edit-reason: the Python hub never sends or receives `workspace.bind`, and the version stays 5 (Decision 7).
- `crates/gdaemon/tests/fixtures/node_commands/corpus.json` — no-edit-reason: the new messages live in `workspace_bind.json`, so the corpus Python parses is unchanged.

**Acceptance:**
- 1.1.1 - Every message in `workspace_bind.json`, the `workspace.bind` command (persistent and not), its reply and its error frames among them, parses into its Rust type and re-encodes to the same bytes, at `v` 5. test: `crates/gdaemon/tests/node_command_parity.rs::workspace_bind_round_trips`.
- 1.1.2 - The Rust types refuse the file's invalid `workspace.bind` entries: missing field, unknown field, non-positive `session_seq`, string `persistent`, a fence with `persistent` false, and a null fence with `persistent` true. test: `crates/gdaemon/tests/node_command_parity.rs::workspace_bind_refuses_invalid_payloads`.
- 1.1.3 - The contract specifies `workspace.bind`'s payload, result, error codes, node duties and the older-node `unknown_command` answer. file: `docs/contracts/node-commands.md`.

### 1.2 The node answers `workspace.bind` under its own root [category: code] (depends: 1.1)
`kind: deliverable`

Targets:
- `crates/gdaemon/src/agent_workspaces.rs::*` — scope-reason: moves the folder code (`prepare_project`, `bind_persistent` and its helpers, the per-session create) out into the new `folders` submodule and calls it from `AgentWorkspaceBinding::bind`
- `crates/gdaemon/src/agent_workspaces/folders.rs`
- `crates/gdaemon/src/nodes/agents/commands.rs::admit`
- `crates/gdaemon/src/nodes/agents/workspace_bind.rs`
- `crates/gdaemon/src/nodes/agents/mod.rs::*` — scope-reason: declares the new handler module
- `crates/gdaemon/src/nodes/agents/sandbox/workspace_scope/tests.rs::*` — scope-reason: adds the S4 grant test
- `crates/gdaemon/tests/node_workspace_bind.rs`
- `crates/gdaemon/tests/suite.rs::*` — scope-reason: registers the new test module
- `crates/gcore/src/files_home/held_folder.rs::*` — scope-reason: adds held-directory move, atomic replace, and sync operations
- `crates/gcore/src/files_home/unix/held.rs::*` — scope-reason: implements held-directory operations with existing dirfd primitives
- `crates/gcore/src/files_home/windows/held.rs::*` — scope-reason: implements held-directory operations with existing handle-relative primitives
- `crates/gcore/src/files_home/held_folder/tests.rs::*` — scope-reason: covers the new operations and their refusal behavior

Move the filesystem half of `AgentWorkspaceBinding::bind` into the new file `crates/gdaemon/src/agent_workspaces/folders.rs` as one function: `bind_folder(root, project_id, project_name, definition, session_id, seq, persistent, fence: Option<u64>) -> Result<PathBuf, FolderRefusal>`. It covers `prepare_project`, the per-session `create_dir_all` with its ancestor `directory_exists` walk, and `bind_persistent` with `read_ownership`, `finish_rotation`, `migrate_legacy` and `preserve_previous_archive`. With `fence: Some(f)`, `bind_persistent` first reads the ownership file and refuses `Stale` per Decision 4 before any rename, then writes `fence` into the ownership file it records. With `None` it neither checks nor writes a fence, so the hub's ownership files are byte-identical. `AgentWorkspaceBinding::bind` keeps its database steps (`project_name`, `lock_persistent`) and calls `bind_folder(..., None)` where it ran those steps inline. Hub behaviour is unchanged: the existing `agent_workspaces` and `agent_workspaces_persistent` suites pass with no test change.

The node handler `crates/gdaemon/src/nodes/agents/workspace_bind.rs::bind` runs `bind_folder` on the blocking pool with the request's fence. The root is `<node gobby home>/agents_workspaces`, the same root `WorkspaceScope::resolve` grants, so the sandbox and the folder agree. Before replying, the handler checks two things:
- the returned path, canonicalized, lies under the canonicalized root;
- no component between the root and the folder is a symlink.

Otherwise it answers `workspace_unavailable`; a `Stale` refusal answers `workspace_stale`. `commands::admit` gains a `"workspace.bind"` arm that answers through `Admitted::Answered`, like `agent.spawn`'s parse-error path. The handler takes no run lock, because the command names no run.

The node adapter performs descendant operations through `HeldFolder` handles. Add `HeldFolder::rename_folder_new_into`, `HeldFolder::replace_file`, and `HeldFolder::sync` in gcore with no dependency or capture-storage change. Directory moves use validated single-component names, refuse reparse points and symlinks, and never replace a destination. Atomic replace checks the target relative to the held folder, refuses a symlink or directory target, creates a sibling temporary file exclusively, syncs its complete contents, then publishes with one handle-relative rename and syncs the held directory under the platform's existing durability policy. Unix rename-over cannot assert the previously checked destination identity in the same syscall. A directory swapped in after the check causes rename to fail. A symlink swapped in after the final check may be replaced as a directory entry, but its target is never opened or written. The hub adapter retains the original filesystem primitives and ownership serialization. Prove that with the existing hub bind rows, whose source and assertions stay unchanged.

Before the first node write, check ownership and history directories and refuse an overlong filesystem component with `workspace_unavailable` at stage `none` without creating a project marker or folder. Compare persistent fences against the effective pending owner before repairing any journal. A filesystem refusal after a mutation may have occurred uses `workspace_unavailable` at stage `partial`. Node refusal messages use fixed text without local paths or OS diagnostics.

**Granularity:** The node binding, held-folder operations, and regression guards ship together because the handler cannot meet its containment and durable-rotation contract without those operations. The existing hub rows verify the shared logic through its original entry point. The independent run covers the gdaemon scope, all gcore test binaries for the changed files, and the workspace check. The run order adds `cargo +1.98.0 check --locked --offline -p gobby-core --target x86_64-pc-windows-msvc`. Exit 0 is evidence. A failure before any gobby crate compiles, such as ring's C build without an MSVC sysroot, is recorded as ENV LIMIT, and CI is the fallback under ruling 31. A failure inside gobby-core is a MISMATCH.

S4: `WorkspaceScope::resolve`'s write grants are exactly `<anchor>/<definition>/session-<seq>` or `<anchor>/<definition>/current`, plus `<anchor>/epics/epic-<seq>` for a non-default definition with an epic. No write grant is or contains `<root>`, `<root>/<name>`, `<root>/<name>/<definition>`, `<root>/<name>.git` or `<root>/<name>/<definition>/history`. This plan adds the test and changes no grant.

**Research context:**
- `commands::admit` (crates/gdaemon/src/nodes/agents/commands.rs, 808 lines) matches on the command name and answers `unknown_command` for anything else. One new arm keeps it under 850.
- `directory_exists` refuses a symlink or a non-directory through `fs::symlink_metadata`. `within` and `canonical_path` in agent_workspaces.rs are the existing containment helpers, and they move with the folder code.
- The node home comes from `LaunchContext`, as for spawn.
- Planned check: `cargo +1.98.0 test --locked --offline -p gobby-daemon --test suite agent_workspaces node_workspace_bind` and `-p gobby-daemon --lib nodes::agents::sandbox::workspace_scope`.

Consumers unchanged:
- `crates/gdaemon/src/nodes/channel.rs` — no-edit-reason: `serve_channel_inner` already passes every non-Skills command frame to `commands::admit` and sends its answer, so the new arm needs no channel change.

**Acceptance:**
- 1.2.1 - A `workspace.bind` for a non-persistent request creates `<root>/<name>/<definition>/session-<seq>` under the node's root and answers its absolute path. A repeat answers the same path and changes nothing. test: `crates/gdaemon/tests/node_workspace_bind.rs::binds_a_session_folder_under_the_node_root`.
- 1.2.2 - A persistent request creates `current` with an ownership file that records its fence. A second session's request with a higher fence rotates the first owner's `current` into `history/session-<seq>`, and the owner's own repeat with its own fence does not rotate. test: `crates/gdaemon/tests/node_workspace_bind.rs::rotates_a_persistent_current_like_the_hub`.
- 1.2.3 - A project or definition component that is a symlink leaving the root is refused with `workspace_unavailable`. A name such as `../outside` fails `valid_component` and is refused with `invalid_payload` (§1.1). In both cases nothing is created outside the root. test: `crates/gdaemon/tests/node_workspace_bind.rs::refuses_a_folder_outside_the_node_root`.
- 1.2.4 - The hub binding's behaviour is unchanged after the move: the `agent_workspaces` and `agent_workspaces_persistent` suites pass with no test change, and a hub-written ownership file carries no fence. Regression guard; it rides with this section's GREEN. behavior: "AgentWorkspaceBinding::bind keeps its database steps and calls bind_folder with no fence" in `crates/gdaemon/src/agent_workspaces.rs`.
- 1.2.5 - A persistent request from another session whose fence is below the recorded fence, or equal to it, answers `workspace_stale`, and `current`, `history/` and the ownership file are byte-unchanged. test: `crates/gdaemon/tests/node_workspace_bind.rs::refuses_an_older_fence_without_rotating`.
- 1.2.6 - For persistent and non-persistent inputs, with and without an epic, no write grant of `WorkspaceScope::resolve` equals or contains `<root>`, `<root>/<name>`, `<root>/<name>/<definition>`, `<root>/<name>.git` or `<root>/<name>/<definition>/history`. test: `crates/gdaemon/src/nodes/agents/sandbox/workspace_scope/tests.rs::write_grants_never_cover_shared_workspace_folders`.
- 1.2.7 - A held directory moves without following a source or destination link and refuses an occupied destination. The same move runs on native Windows in its separately gated test. test: `crates/gcore/src/files_home/held_folder/tests.rs::held_directory_move_never_overwrites_or_follows_links`. test: `crates/gcore/src/files_home/held_folder/tests.rs::windows_held_directory_move`. Guard; rides with this section's GREEN.
- 1.2.8 - A held-folder replace publishes complete bytes atomically, rejects a linked or directory target, and leaves a previously opened file with its old contents. Directory sync uses the held handle. test: `crates/gcore/src/files_home/held_folder/tests.rs::held_file_replace_publishes_complete_bytes`. test: `crates/gcore/src/files_home/held_folder/tests.rs::held_file_replace_refuses_link_and_directory`. test: `crates/gcore/src/files_home/held_folder/tests.rs::held_directory_sync_survives_rename`. Guard; rides with this section's GREEN.
- 1.2.9 - An overlong component refuses before any write. A fence below the effective pending owner's fence refuses without changing the rotation journal, current, or history. test: `crates/gdaemon/tests/node_workspace_bind.rs::refuses_an_overlong_workspace_component_before_writing`. test: `crates/gdaemon/tests/node_workspace_bind.rs::refuses_a_stale_fence_during_pending_rotation`. Guard; rides with this section's GREEN.

### 1.3 Routed binding: hub checks in the transaction, node call outside it [category: code] (depends: 1.2)
`kind: deliverable`

Targets:
- `crates/gagents/src/workspaces/definition_binding.rs::DefinitionBindingRequest`
- `crates/gagents/src/activation.rs::rebind_workspace`
- `crates/gagents/src/session_start_activation.rs::bind_default_workspace_only`
- `crates/gagents/src/apply_definition.rs::bind_unchanged`
- `crates/gagents/tests/activation.rs::*` — scope-reason: request literals gain `machine_id`
- `crates/gagents/tests/support/definition_binding.rs::*` — scope-reason: the recording double records `machine_id`
- `crates/gdaemon/tests/agent_workspaces.rs::*` — scope-reason: request literals gain `machine_id`
- `crates/gdaemon/tests/agent_workspaces_persistent.rs::*` — scope-reason: request literals gain `machine_id`
- `crates/gdaemon/src/agent_workspaces/routed.rs`
- `crates/gdaemon/src/agent_workspaces.rs::*` — scope-reason: declares the `routed` submodule beside `folders`
- `crates/gdaemon/src/agent_workspaces/folders.rs::*` — scope-reason: the GREEN node binding preserves canonical checks and normalizes only the returned Windows wire path, with native prefix mapping coverage in the same module
- `crates/gdaemon/tests/agent_workspaces_routed.rs`
- `crates/gdaemon/tests/suite.rs::*` — scope-reason: registers the new test module

`DefinitionBindingRequest` gains `machine_id: String`. Its three production constructors fill it from the locked `ActivationSession.machine_id` they already hold.

The new `RoutedWorkspaceBinding` (crates/gdaemon/src/agent_workspaces/routed.rs) implements `DefinitionWorkspaceBinding`. It holds the hub machine id, the hub `AgentWorkspaceBinding`, the hub-wide fence clock, and a per-call `NodeBindSlot` that holds one recorded need and one node answer:
- **Request on the hub machine:** it delegates to the hub binding unchanged.
- **Request on another machine:** it runs the hub database steps (`project_name` and, for a persistent request, `lock_persistent`, both made `pub(super)`). The liveness check reads each owner's machine from its session row and scopes the query to the requesting machine. Then it returns the answered path when the slot's answer was made for an equal request. Otherwise it records the request as the need, issuing a fence for a persistent request (Decision 4) or reusing the need's fence on the final attempt, and returns `WorkspaceUnavailable`. Invalid machine IDs refuse before either binding route.

The helper `bind_through_node(nodes, deadline, attempt)` drives the attempts:
1. It runs `attempt(&binding)`, the caller's activation, which opens and ends its own transaction.
2. When the result is `Workspace` and the slot holds a need, it handles the persistent case first: for a persistent need it takes the single-flight guard for `(project_id, definition)` (a `tokio::sync::Mutex` per key in a hub-wide map, removed when idle), clears the need, and runs `attempt` once more under it, which issues the fence under the guard.
3. It sends `workspace.bind` through `internal_api::dispatch` with the time left to `deadline`.
4. It checks the reply under Decision 6, stores it as the slot's answer, and runs `attempt` a final time.

Any node failure returns the first attempt's `Workspace` error with a fixed refusal code (Decision 3, S5). No transaction is open while the helper awaits the node or the guard.

**Research context:**
- The trait comment on `rebind` says it runs inside the caller's step lock (875) and before its variable lock (950). The routed binding keeps that: its node branch does only database work inside the transaction, then refuses.
- `ActivationError::Workspace` already rolls the transaction back and leaves activation retryable ("A held or failed activation writes only the baseline and stays retryable", record.md, HOOK-3 activation override bullet).
- `internal_api::dispatch` answers `node_offline` when no channel is registered for the machine, and `node_timeout` or `channel_closed` from the timeout and the channel. The tests stand in for a node through `Registry::register` and its `CommandReceiver`; the terminal-effects tests under `state_services/terminal_effects` show how a test builds `HubNodes`. The reordered case answers frames with the §1.2 handler over a temp node root and delivers A's frame late by hand.
- Consumer sweep, done at `1556cc58` with `gcode grep -F "DefinitionBindingRequest {" crates`. Constructors: crates/gagents/src/activation.rs, apply_definition.rs, session_start_activation.rs, crates/gagents/tests/activation.rs, crates/gdaemon/tests/agent_workspaces.rs and agent_workspaces_persistent.rs. Borrowers: the spawn-grant view (listed under Consumers unchanged), the recording double in the gagents test support (a Target, since its recorded calls compare requests) and the hub binding itself.
- At `fe6c9a715202ac1a355978102eb339a2c7540c12`, `folders.rs:409–415` returns the checked canonical path (gcode excerpt `5794f9072ef179f4f0bde592b00a269d1309a02a4844f1e4be25107af379be30`). The node command converts it directly to UTF-8 (gcode excerpt `a218ec906d5bbca18afa472d4dc948f269c3419ae30f74d6e232e270a822fec4`). Windows canonicalization produces extended-length paths, so the node publishes the plain spelling under Decision 6. [Rust standard library](https://doc.rust-lang.org/std/fs/fn.canonicalize.html#platform-specific-behavior)
- Planned checks use `cargo +1.98.0 nextest` with locked offline inputs, the isolated hub, and serial execution for migrated fixtures. GREEN runs the gagents activation binary, the relevant gdaemon suite rows and the whole gdaemon lib test binary for the node-handler change. The native Windows prefix row requires a cited MSVC CI job.

Consumers unchanged:
- `crates/gagents/src/workspaces/spawn_grants.rs` — no-edit-reason: it only borrows a `DefinitionBindingRequest` and never constructs one.

**Acceptance:**
- 1.3.1 - A request whose `machine_id` is the hub's binds exactly as `AgentWorkspaceBinding` does, with the same path and folder. Hub liveness still checks across machines. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::a_hub_request_binds_on_the_hub`. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::hub_persistent_liveness_still_checks_across_machines`.
- 1.3.2 - For a node request, attempt one refuses and records the need, and the scripted node receives exactly one `workspace.bind` naming the request's components. Attempt two returns the node's path, and no folder is created under the hub root. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::a_node_request_binds_through_one_node_call`.
- 1.3.3 - While the scripted node withholds its reply, a concurrent `SELECT ... FOR UPDATE NOWAIT` on the session row and on its `session_variables` row succeeds. No session lock is held during the node call. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::no_session_lock_is_held_while_the_node_answers`.
- 1.3.4 - An unregistered machine, a node that never answers until the deadline, an `unknown_command` reply (an older node), an `unsupported_version` reply, and replies whose path fails Decision 6 each end in `WorkspaceUnavailable` within the deadline, and nothing is committed. The structured reason holds the fixed code. Display stays generic. Display and Debug contain neither the reply path nor the reply's text. The portable grammar accepts the three absolute path forms and refuses relative paths, dot components, raw verbatim and device prefixes. A native Windows GREEN guard verifies the node's prefix mapping. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::a_failed_node_call_commits_nothing`. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::routed_reply_paths_accept_windows_and_posix_absolute_paths`. test: `crates/gdaemon/src/agent_workspaces/folders.rs::windows_wire_path_prefix_mapping`.
- 1.3.5 - Two persistent node binds of one `(project, definition)` serialize on the guard. The second's liveness check sees the first's committed owner and refuses before any second `workspace.bind` is sent. A live owner on another machine does not block a routed node bind. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::persistent_node_binds_check_liveness_under_the_guard`. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::a_live_owner_on_another_machine_does_not_block_a_node_bind`. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::a_live_owner_on_the_same_machine_blocks_a_node_bind`.
- 1.3.6 - `DefinitionBindingRequest` carries the session's machine from the locked row in all three gagents constructors. test: `crates/gagents/tests/activation.rs::the_binding_request_names_the_session_machine`.
- 1.3.7 - Reordered persistent frames (S3): A's node call times out and A commits nothing; B then binds and commits as owner; A's delayed frame then reaches the §1.2 handler and is refused `workspace_stale`, and B's `current` and ownership file are unchanged. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::a_late_persistent_frame_does_not_rotate_a_live_current`.
- 1.3.8 - Fences issued by one clock strictly increase across calls, and a clock seeded with a recorded fence above the wall clock still issues a higher one. test: `crates/gdaemon/tests/agent_workspaces_routed.rs::fences_strictly_increase`.

### 1.4 Production callers bind node sessions on the node; hub-disk readers refuse node sessions [category: code] (depends: 1.3)
`kind: deliverable`

Freezes only after 5393 (#26175) lands, with an overlap re-check (Decision 8).

**Activation gate (lead rulings 64aa7c2d and 830fd596).** The production wiring below stores node paths, so it freezes only after MCP-FLIP #26041 (the native agents and comms tool routes) serves `send_attachment` natively, and after 5393 lands. Until then Python serves `send_attachment`, and Python's attachment reader resolves the stored path on the hub disk (§0.1). At the freeze, the plan owner confirms two things: by its route, a node session's `send_attachment` is served natively by gcomms `attachment_send`; and `crates/gdaemon/src/agent_tools/attachments.rs` resolves attachment roots only through the scoped gcomms path. (At `8d9a09c8` its `send_attachment` builds the attachment from the inline `document` argument and resolves no filesystem root.) If #26041 is not on course by the time this section is otherwise ready, the executor brings it to the lead and COORD and does not patch Python. Pairs 1.1 to 1.3 and 1.5 do not wait on this gate.

Targets:
- `crates/gdaemon/src/hook_activation_reconcile/hub.rs::HubActivationInputs`
- `crates/gdaemon/src/hook_activation_reconcile/hub.rs::hub_session_activation`
- `crates/gdaemon/src/hook_activation_reconcile/agent_activation.rs::*` — scope-reason: `DefinitionAgentActivation` holds a `RoutedWorkspaceBinding` and the node handle and runs `activate` through `bind_through_node`
- `crates/gdaemon/src/front_door/hook_runtime/hook_extensions.rs::HookExtensionInputs`
- `crates/gdaemon/src/front_door/hook_runtime/hook_extensions.rs::hook_extensions_with_watchdog`
- `crates/gdaemon/src/serve/hook_door.rs::*` — scope-reason: passes the hub's `HubNodes` into `HookExtensionInputs`
- `crates/gdaemon/src/agent_tools.rs::apply_definition_tool`
- `crates/gdaemon/src/mcp/in_process/tests/memory_scope.rs::*` — scope-reason: the `HookExtensionInputs` literal gains `nodes: None`
- `crates/gdaemon/src/serve/hook_door/tests.rs::*` — scope-reason: the `HookExtensionInputs` literal gains `nodes: None`
- `crates/gdaemon/tests/hook_execution.rs::*` — scope-reason: the `HubActivationInputs` literal gains `nodes: None`
- `crates/gdaemon/tests/hooks_node_workspace.rs`
- `crates/gdaemon/tests/suite.rs::*` — scope-reason: registers the new test module
- `crates/gcomms/src/attachment_send/roots.rs::admit_attachment_path`
- `crates/gcomms/tests/mcp_send_attachment.rs::*` — scope-reason: adds the S1 node-session refusal test
- `docs/port/record.md`

Wiring:
- `HubActivationInputs` and `HookExtensionInputs` each gain `nodes: Option<Arc<HubNodes>>`.
- `hook_door.rs` passes the hub's `HubNodes`, the one `serve/start.rs` builds for `NativeRoutes::Hub`. A standalone daemon passes `None`, and every node request then refuses as `node_offline`.
- `hub_session_activation` builds a `RoutedWorkspaceBinding` over the hub's `AgentWorkspaceBinding`.
- `DefinitionAgentActivation::activate` runs `reconcile_session_start_activation_until` through `bind_through_node` with its existing deadline.
- `apply_definition_tool` builds the same routed binding from the daemon's hub machine id and node handle, and runs `apply_agent_definition` through `bind_through_node` with a 10 s deadline.

Hub-disk reader (S1, §0.1): `admit_attachment_path` reads the caller's workspace variables only when the caller's `sessions` row has `machine_id` equal to `scope.machine_id`. Its variables query joins `sessions` on that machine, so a node session's row yields no variables and its stored path is never resolved on the hub. The checkout and worktree roots are unchanged; they are already keyed by `machine_id`.

The door test `a_payload_machine_does_not_select_the_reconciled_scope` stays as it is (§0, C5). Finally, mark the record.md sentence "Remote activation also needs a machine-appropriate `AgentWorkspaceBinding` from the caller." resolved, with this task, its commit and the new tests. Also add two recorded differences: Python binds a node session on the hub, while native binds it on the node (Decisions 3–5); and native `send_attachment` admits no workspace root for a node session, while Python's attachment roots resolve the stored path on the hub (the Python reader listed in §0.1).

**Research context:**
- `hook_extensions_with_watchdog` builds the one activation that the hook door and the gateway share (result_handling.py:139-149). `apply_definition_tool` builds its `AgentWorkspaceBinding` from `gobby_core::gobby_home()`.
- The hub machine id is the `hub: Uuid` that `HookExtensionInputs` already carries. For `apply_definition_tool`, the executor uses the hub id the daemon state already exposes to `agent_tools` and verifies the source before editing.
- `hooks_policy_activation.rs` already composes the real hub activation over a test hub (`AgentWorkspaceBinding::new(hub.home.join("activation-workspaces"))`). The new end-to-end tests compose the same way with a registered node channel, and they answer its frames with the §1.2 handler over a separate node root.
- `crates/gcomms/tests/mcp_send_attachment.rs` already seeds `_agent_workspace_dir` for a caller (line ~402); the S1 test seeds a node-machine session whose stored folder exists on the test's hub disk.
- Planned checks: `cargo +1.98.0 check --locked --offline --workspace --tests`, then `cargo +1.98.0 test --locked --offline -p gobby-daemon --test suite hooks_node_workspace hooks_policy_activation hook_execution`, `mcp_apply_agent_definition`, and `-p gobby-comms --test mcp_send_attachment`.

Consumers unchanged:
- `crates/gcomms/src/attachment_send/tools.rs` — no-edit-reason: it calls `admit_attachment_path` with the same `AttachmentScope`; the signature and the `PathRefusal` answers are unchanged.

**Acceptance:**
- 1.4.1 - A node session's BeforeTool activation, through the composed hub activation and a node channel answered by the §1.2 handler, creates the folder under the node root, stores that path in `_agent_workspace_dir`, and creates nothing under the hub root. test: `crates/gdaemon/tests/hooks_node_workspace.rs::a_node_session_binds_its_folder_on_the_node`.
- 1.4.2 - A hub session's activation stores the same hub path and folder as before this change. test: `crates/gdaemon/tests/hooks_node_workspace.rs::a_hub_session_binds_its_folder_on_the_hub`.
- 1.4.3 - With the node offline, and then with a node that does not answer, the activation ends within its deadline and stores no workspace path. A later hook, once the node answers, binds the node path. test: `crates/gdaemon/tests/hooks_node_workspace.rs::an_unreachable_node_binds_on_a_later_hook`.
- 1.4.4 - `apply_agent_definition` for a node session binds on the node and stores the node's path. test: `crates/gdaemon/tests/hooks_node_workspace.rs::apply_definition_binds_a_node_session_on_the_node`.
- 1.4.5 - record.md marks the remote-binding requirement resolved and records both native differences from Python. file: `docs/port/record.md`.
- 1.4.6 - A node-machine session whose stored `_agent_workspace_dir` also exists on the hub disk is refused `OutsideWorkspace` for a file under that folder, and a hub session with the same stored folder is still admitted. test: `crates/gcomms/tests/mcp_send_attachment.rs::a_node_sessions_workspace_is_no_hub_attachment_root`.

### 1.5 Node-origin workspace checks use the node's workspaces root [category: code]
`kind: deliverable`

Independent of §1.1 to §1.4 (Decision 8). Static reader 23401 and security reader 23402 review the same plan and draft.

Targets:
- `crates/gworkflows/src/condition/helpers/paths/workspace.rs::*` — scope-reason: `violation` reads the new shared `checked_workspaces_root` helper, added beside it
- `crates/gworkflows/src/condition/helpers/paths/workspace_reads.rs::agent_workspace_read_violation`
- `crates/gworkflows/tests/workspace_node_root.rs`

Today both checks take their root from `PathHost::workspaces_root`, the hub's `<gobby home>/agents_workspaces`, and for a node-origin event they resolve that hub string on the node. A node whose Gobby home differs from the hub's therefore falls outside the root check: a write or read into another session's folder under the node's real root is not seen as a workspace path.

The fix adds one helper, `checked_workspaces_root(reads, host, variables) -> Option<String>`, in `paths/workspace.rs`, and both checks call it where they read `host.workspaces_root`:
- **Hub-origin event** (`!reads.node_origin()`): `host.workspaces_root`, unchanged.
- **Node-origin event:** the root is derived from the session's stored folder. Take `_agent_workspace_dir`, else `_agent_workspace_epic_dir`. Both have the shape `<root>/<name>/<definition>/<live>` or `<root>/<name>/epics/epic-<seq>`, three components below the root. The helper takes the folder's third ancestor when the folder is absolute with no `.` or `..` component and that ancestor's last component is `agents_workspaces`. Otherwise, and when neither variable is set, it falls back to `host.workspaces_root`, which is today's behaviour.

The derived root is resolved on the node through `CheckoutReads::resolve_tool_path`. Its prefix comes from the node (Decision 6), and the hub does not resolve it on its own disk. The node's `checkout.read` `home` is its user home and cannot identify its Gobby home. **Dependency (security W1, 20858056):** the derivation trusts the stored folder because only the daemon binding writes `_agent_workspace_dir` and `_agent_workspace_epic_dir`. Seat write paths refuse them through the gsessions `write_refusal` reserved prefix, the gworkflows `engine/agent_tools.rs` guard, Python's `native_variable_write_error`, and registry and definition validation. Any future writer of `_agent_workspace_*` reopens §1.5.

**Unresolved root (lead b2891fb9, acfa1c55 and d47eec68).** `checked_workspaces_root` returns `Some` with the derived root or the configured fallback. `None` represents an unsupported stored dialect, and both callers return a violation without a checkout RPC. The callers retain `HelperError::Seam` for an absent `PathHost::workspaces_root`. For node-origin checks, inspect both set folder variables before root selection. A value is unsupported when it starts with an ASCII drive letter and `:`, contains a backslash anywhere, or starts with `//`. This deliberately refuses those spellings in either variable even if the other variable would supply a POSIX root. After root selection, node-origin `Ok(None)` from the root lookup is a violation for the derived or fallback root, before tool-path, checkout or session reads. Hub-origin `Ok(None)` still yields `Ok(false)`. Full Windows node path containment is tracked in #27094 and starts after this section lands.

**Granularity:** Seven acceptance items cover one root-selection contract shared by the read and write helpers. The two helpers and their witnesses land together so their refusal behavior stays consistent.

**Research context:**
- At base `8ad6e201`, `violation` uses `host.workspaces_root` at `workspace.rs:294`–`:300` (gcode excerpt `5282824e481cf1bf802ececfb50fe2785d53770959953a31cc8ab0ef2571af7e`). `agent_workspace_read_violation` does the same at `workspace_reads.rs:166`–`:172` (excerpt `3a6ae1b6b5576118191a90f99a1384015cee2c5e89ad44d5717bd0c7b1662160`) and derives its read anchor separately. The write lookup at `workspace.rs:298` propagates `Err` through `?` and `Fault`. The read lookup at `workspace_reads.rs:168`–`:169` converts `Fault` to `HelperError` and propagates it through `?`. The existing rule pass treats either error as a refusal. `node_resolve` at `checkout.rs:454`–`:469` returns `Ok(None)` before RPC for a blank or POSIX-relative fallback with no base (excerpt `bc10f71dfed10c5c13539c1060fbe7f9e456690d14d45cd8048ba07f73a5f8da`). It propagates errors from a remote reply instead of turning them into absence.
- `crates/gworkflows/tests/rule_1h_support/checkout_native.rs` has `LexicalNode`, a node-origin checkout double, and `machine(input)` for the epoch scope. The new test builds node-origin reads the same way, with a `PathHost` whose `workspaces_root` is a hub path different from the node's.
- Planned independent verification runs every `gobby-workflows` test binary that compiles the changed files. Include `workspace_node_root`, `rule_1h_helpers_v2` and `rule_1h_helpers_5b_paths`. The shared root selector remains visible only to the neighboring workspace helper.

Consumers unchanged:
- `crates/gworkflows/src/condition/helpers.rs` — no-edit-reason: `assigned_task_worktree` tests a task checkout against the hub root as a string, and a node's task checkout lies under `<home>/worktrees` or `<home>/clones`, never under either root.
- `crates/gdaemon/src/front_door/hook_runtime/path_host.rs` — no-edit-reason: `path_host` keeps filling `workspaces_root` from hub facts; the node root is derived per event inside the helpers.
- `crates/gworkflows/src/seams/checkout.rs::node_resolve` — no-edit-reason: the generic resolver's absence result is unchanged. A workspace caller interprets an absent node root as a refusal. Remote-dialect parsing belongs to #27094.

**Acceptance:**
- 1.5.1 - For a node-origin write, with the session bound under a node root that differs from the hub's `workspaces_root`, a write into another session's folder under the node root is a violation, and a write into its own folder is not. Rows cover a root derived from `_agent_workspace_dir` and one derived from `_agent_workspace_epic_dir` alone. These rows fail on base only because the node root differs from the hub's. tests: `crates/gworkflows/tests/workspace_node_root.rs::a_node_write_outside_its_folder_is_checked_against_the_node_root` and `crates/gworkflows/tests/workspace_node_root.rs::a_node_write_outside_its_epic_folder_is_checked_against_the_node_root` (lead 4ad59d67: independent cases).
- 1.5.2 - For a node-origin read in the same setup, a read of another session's folder under the node root is a read violation, and a read of its own folder is not. Rows cover both variables, as in 1.5.1. tests: `crates/gworkflows/tests/workspace_node_root.rs::a_node_read_outside_its_folder_is_checked_against_the_node_root` and `crates/gworkflows/tests/workspace_node_root.rs::a_node_read_outside_its_epic_folder_is_checked_against_the_node_root` (lead 4ad59d67: independent cases).
- 1.5.3 - A node-origin event uses a resolving `host.workspaces_root` in four fallback cases: both variables unset, a POSIX-relative folder such as `a/b/c/d`, a stored folder with a `..` component, and a stored folder whose third ancestor is not named `agents_workspaces`. This regression guard rides with GREEN. test: `crates/gworkflows/tests/workspace_node_root.rs::an_unbound_or_misshapen_node_folder_keeps_the_host_root`.
- 1.5.4 - Hub-origin events use `host.workspaces_root` even when a stored folder is under another root. Hub-origin `Ok(None)` keeps the existing no-violation result. This regression guard rides with GREEN. test: `crates/gworkflows/tests/workspace_node_root.rs::hub_events_keep_the_host_root`.
- 1.5.5 - On a POSIX hub, true write and read events both return a violation because the stored variable uses an unsupported drive dialect. Cover `C:\`, `C:/` and `C:relative` folder forms, and a valid POSIX session folder paired with a drive-form epic folder. Check zero checkout requests and zero tool dispatch or writes. test: `crates/gworkflows/tests/workspace_node_root.rs::unresolved_drive_root_refuses_node_workspace_checks`.
- 1.5.6 - On a POSIX hub, true write and read events both return a violation because the stored variable uses an unsupported network or device dialect. Cover `\\server\share`, `//server/share` and `\\?\C:\` folder forms. Check zero checkout requests and zero tool dispatch or writes. test: `crates/gworkflows/tests/workspace_node_root.rs::unresolved_unc_root_refuses_node_workspace_checks`.
- 1.5.7 - A node-origin event without a stored folder falls back to a POSIX-relative `host.workspaces_root`. Both helpers return a violation because `resolve_tool_path` gives `Ok(None)` for that fallback. Check zero checkout requests, session reads and tool dispatch or writes. test: `crates/gworkflows/tests/workspace_node_root.rs::unresolved_fallback_root_refuses_node_workspace_checks`.

## 2 Security review
`kind: framing`

The change crosses the hub–node boundary in both directions. The hub sends typed components, and the node writes folders on its own disk and returns a path the hub stores and later quotes to the agent. Lead 23322 assigns the pairs. Security reader 23402 reviews §1.2 (node containment, the fence check and the S4 grants), §1.3 (reply validation, fixed refusal codes, no lock across the call, guard and fence ordering), §1.4 (production wiring and attachment-root scoping), and §1.5 (refusal contract, W1 trust dependency and ordering before any checkout RPC on unsupported input). Task criterion 7 is met by the recorded reviews. §0.1 lists the hub readers, and §1.4.6 scopes the only reader that resolves against the hub disk to hub-machine sessions.

## 3 Verification
`kind: verification`

- §1.1: the Rust parity suite over the new corpus file; the shared corpus and every Python test unchanged.
- §1.2: the hub binding suites unchanged, the node handler suite, and the sandbox scope unit tests.
- §1.3: the gagents activation tests and the routed-binding suite.
- §1.4: the workspace check, the end-to-end suite, `hooks_policy_activation`, `hook_execution` (the door test included, unchanged), `mcp_apply_agent_definition` and `mcp_send_attachment`.
- §1.5: the new `workspace_node_root` suite and the existing rule helper suites `rule_1h_helpers_v2` and `rule_1h_helpers_5b_paths`, unchanged.
- Every cargo run takes a slot granted by COORD: `nice -n 15`, `CARGO_BUILD_JOBS=4`, `cargo +1.98.0 --locked --offline`.
