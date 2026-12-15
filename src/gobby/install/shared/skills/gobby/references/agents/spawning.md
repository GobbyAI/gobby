# Start assigned worker runs

## Per-launch network profile

Single managed launches accept MCP `spawn_agent.network` or HTTP
`POST /api/agents/spawn`'s `network` as `none`, `trusted`, or null. The CLI uses
`gobby agents spawn "Work" --session <ref> --network none|trusted` and sends the
field only when supplied. Omission/null inherits the final definition after
fallback; an explicit value applies to a copy for that launch. Stored definitions
and later launches retain their original profile; resume keeps the saved
effective sandbox configuration. `trusted` remains an SRT allowlist.

The operator's own terminal may override. Other callers need
`override_spawn_network` in their enabled definition; spawned callers resolve
that definition through their verified run. Other callers inherit. Pipeline
MCP steps enforce the same boundary. Daemon-internal callers cannot override.
Spawn scope and seat-spawn policy remain in force. Direct HTTP spawn accepts
operator credentials only and refuses explicit network for `web_chat`.

Operator-only `POST /api/agents/spawn/batch` accepts `network` per item with
the same inheritance, one-launch lifetime, validation, and `web_chat` refusal
as single HTTP spawns.

Load when authorized work calls for a Gobby-managed worker or batch. Inspect the
installed spawn-capable definition, assigned task, parent session, and workspace
before launching. `gobby-agents:can_spawn_agent` checks capacity/depth eligibility;
`evaluate_spawn` offers a dry run of supported launch fields, including `model`.
Neither reserves capacity nor proves a later launch will succeed. Supplying
`model` requires an explicit `provider`; an incompatible pair is rejected
before any terminal or worktree is created.

Fetch `spawn_agent`'s schema. Supply a bounded prompt with deliverable, paths,
constraints, and validation; use the existing task and explicit parent/workspace
when needed. Retain `run_id`, child session, task, and isolation metadata from the
result. Task claim, preflight, and launch are separate failure points. A returned
run is not proof the worker finished. Inspect the result before retrying an
indeterminate response; avoid duplicate workers for the same task.

Use `wait_for_agent` once for a live run and yield; read final evidence on wake.
The lifecycle reference covers output and cancellation.

Runbooks are fire and forget and enforce no agent slots. A runbook launches the
seats its caller requests and derives every later reference from its own step
outputs. Seats are told apart by `project#session_ref`, so placement never
refuses a pane title already in use.

A task runbook reads the task's registered tree with
`gobby-worktrees:get_worktree_by_task` and creates one with
`gobby-worktrees:create_worktree` when none is linked; its seat spawns pass that
tree's path. Read a task's progress with `gobby-tasks:get_task`, `gobby-tasks:list_tasks(parent_task_id=<task>)` and `gobby-agents:list_running_agents(task_id=<task>)`.

Runtime isolation accepts `none`, `worktree`, or `clone`; `inherit` belongs to
agent definitions. Existing isolation IDs request reuse. Boot-failure cleanup is
opt-in for freshly created isolation; preserve work when inspecting a failed run.
Closed-task spawning is an explicit read-only review exception using
`allow_closed_task`; it does not auto-claim the closed task. Spawning is not
permission to exceed the user's delegation scope or the configured depth limit.

CLI `gobby agents spawn` and HTTP spawn/batch/prompt-preview are operator/client
surfaces with their own request fields. Launch defaults are read through HTTP;
use configuration management for changes. Never launch provider binaries as an
unmanaged replacement for a denied managed spawn.

Guide: [Runtime tools](../../../../../../../../docs/guides/agents.md#runtime-tools).

_Version: 2.0.0_

_Last verified: 2026-10-23_
